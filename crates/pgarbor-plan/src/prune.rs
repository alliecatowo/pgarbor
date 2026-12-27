//! Partitions that cannot have a row a query asks for (PG `partprune.c`): the conditions on a partitioned table become
//! [`PruneStep`]s, which [`PartitionBounds`] answers.
//!
//! * [`matching`] does it while planning, with constants.
//! * [`run_time`] makes the steps for the values that are known only when the plan runs.
use std::collections::BTreeSet;

use pgarbor_catalog::model::{AmOpEntry, AmProcEntry};
use pgarbor_catalog::index_am;
use pgarbor_catalog::model::common::StoredExpr;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{self, KeyItem};
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoolOp, BoolTestKind, BooleanTest, BoundExpr, ExprKind, FuncCallExpr, NullTest, OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

use crate::bitmap::key_expr;
use crate::context::{PlanContext, PlannerState};
use crate::plan::{NodeKind, PlanNode};
use pgarbor_catalog::CatalogEnv;
use crate::partprune::{self, PartitionBounds, PruneCalls, PruneStep, PruneValue};
use crate::proof;
use crate::pushdown::is_volatile;
use crate::simplify::{fold_call, simplify_expr, simplify_node, split_conjuncts};

/// `pg_collation` row `default`.
const DEFAULT_COLLATION: Oid = 100;
/// Operator families of boolean, btree and hash.
/// The most pruning steps made for one comparison of a multicolumn key.
const MAX_STEPS_PER_COMPARISON: usize = 4096;
const BOOL_FAMILIES: [Oid; 2] = [424, 2222];

/// When the steps are run, which decides what they may read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    /// While planning: constants.
    Planning,
    /// When the plan starts: also parameters of the statement and stable functions.
    Start,
    /// Whenever the scan starts: also values of other parts of the plan.
    Scan,
}

struct KeyColumn {
    /// The key as conditions have it; `None` if its text no longer binds.
    expr: Option<BoundExpr>,
    item: KeyItem,
    /// The rows were placed in byte order, not in the order of the key's collation (a table of an older build).
    byte_placed: bool,
    /// `opcintype`.
    input: Oid,
    family: Oid,
    operators: Vec<AmOpEntry>,
    procs: Vec<AmProcEntry>,
}

struct Key {
    strategy: u8,
    columns: Vec<KeyColumn>,
}

impl Key {
    /// The key of `rel`, which is range entry `rt`.
    fn of(st: &mut PlannerState, rel: &Relation, rt: u32) -> Result<Option<Key>> {
        let Some(key) = &rel.partition_key else { return Ok(None) };
        let env = st.ctx.env;
        let mut exprs = key.exprs.iter();
        let mut columns = Vec::with_capacity(key.columns.len());
        for (attnum, mut item) in key.columns.iter().zip(partition::key_items(env, rel)) {
            // Only a comparison in the order the rows were placed in can rule a partition out.
            let placed = partition::placement_collation(env, rel, item.collation);
            let byte_placed = placed != item.collation;
            item.collation = placed;
            let expr = match *attnum {
                a if a > 0 => Some(BoundExpr::column(0, rt, a, item.ty)),
                _ => match exprs.next() {
                    Some(stored) => key_expr(st, stored, rel.oid, rt)?,
                    None => None,
                },
            };
            let family = index_am::opclass_family(env, item.opclass).unwrap_or(0);
            columns.push(KeyColumn {
                expr,
                item,
                byte_placed,
                input: index_am::opclass_input_type(env, item.opclass).unwrap_or(0),
                family,
                operators: env.family_operators(family),
                procs: env.family_procs(family),
            });
        }
        Ok(Some(Key { strategy: key.strategy, columns }))
    }
}

/// The partitions of `rel`, range entry `rt`, that can have rows passing `quals`: places in `bounds.parts`.
pub(crate) fn matching(st: &mut PlannerState, rel: &Relation, rt: u32, bounds: &PartitionBounds, quals: &[BoundExpr]) -> Result<BTreeSet<usize>> {
    let all = || (0..bounds.parts.len()).collect();
    if quals.is_empty() || bounds.parts.is_empty() || !st.ctx.options.enable_partition_pruning || bounds.has_custom_cmp() {
        return Ok(all());
    }
    let Some(steps) = generate(st, rel, rt, bounds, quals, When::Planning)? else { return Ok(BTreeSet::new()) };
    let mut calls = Constants { ctx: st.ctx, unknown: false };
    let found = bounds.matching(st.ctx.env, &steps.steps, &mut calls);
    // A support function that cannot be called here leaves the choice to the executor.
    if calls.unknown {
        return Ok(all());
    }
    found
}

/// Steps for the executor.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RunTimeSteps {
    pub start: Vec<PruneStep>,
    pub scan: Vec<PruneStep>,
}

/// The steps by which the executor can leave out partitions of `rel` that [`matching`] had to keep, if there are any.
pub(crate) fn run_time(st: &mut PlannerState, rel: &Relation, rt: u32, bounds: &PartitionBounds, quals: &[BoundExpr]) -> Result<Option<RunTimeSteps>> {
    if quals.is_empty() || bounds.parts.is_empty() || !st.ctx.options.enable_partition_pruning || bounds.has_custom_cmp() {
        return Ok(Some(RunTimeSteps::default()));
    }
    let Some(at_start) = generate(st, rel, rt, bounds, quals, When::Start)? else { return Ok(None) };
    let mut out = RunTimeSteps::default();
    if at_start.mutable {
        out.start = at_start.steps;
    }
    if at_start.reads_plan {
        let Some(in_scan) = generate(st, rel, rt, bounds, quals, When::Scan)? else { return Ok(None) };
        if in_scan.steps.iter().flat_map(PruneStep::exprs).any(reads_plan) {
            out.scan = in_scan.steps;
        }
    }
    Ok(Some(out))
}

struct Generated {
    steps: Vec<PruneStep>,
    mutable: bool,
    reads_plan: bool,
}

/// `None` if the conditions contradict each other.
fn generate(st: &mut PlannerState, rel: &Relation, rt: u32, bounds: &PartitionBounds, quals: &[BoundExpr], when: When) -> Result<Option<Generated>> {
    let none = Generated { steps: Vec::new(), mutable: false, reads_plan: false };
    let Some(key) = Key::of(st, rel, rt)? else { return Ok(Some(none)) };
    let mut quals: Vec<BoundExpr> = quals.iter().cloned().flat_map(split_conjuncts).collect();
    // What is true of all rows of the table tells more about its default partition.
    let own = match rel.partition_of {
        Some(_) if bounds.default.is_some() => partition_qual(st, rel, rt)?,
        _ => Vec::new(),
    };
    quals.extend(own.iter().cloned());
    let mut b = Builder { rel, rt, st, key: &key, own, when, steps: Vec::new(), mutable: false, reads_plan: false };
    if b.conjunction(&quals)?.is_none() {
        return Ok(None);
    }
    Ok(Some(Generated { steps: b.steps, mutable: b.mutable, reads_plan: b.reads_plan }))
}

/// The conditions that all rows of partition `rel` pass by its bound and those of the tables above it.
pub(crate) fn partition_qual(st: &mut PlannerState, rel: &Relation, rt: u32) -> Result<Vec<BoundExpr>> {
    let Some(text) = partition::constraint_def(st.ctx.env, rel.oid)? else { return Ok(Vec::new()) };
    Ok(key_expr(st, &StoredExpr::new(text), rel.oid, rt)?.map(split_conjuncts).unwrap_or_default())
}

/// A comparison of a key column with a value.
#[derive(Clone)]
struct Comparison {
    column: usize,
    strategy: i16,
    /// The operator is `<>`, the negation of equality.
    not_equal: bool,
    value: PruneValue,
}

/// What a condition says about one key column.
enum Match {
    Compare(Comparison),
    /// It is NULL (`true`) or not.
    Null(bool),
    /// These steps, added already.
    Steps(Vec<usize>),
    Contradiction,
    /// Nothing, but maybe about another column.
    No,
    /// Nothing, and no other column needs to be tried.
    Never,
}

struct Builder<'a, 'c> {
    st: &'a mut PlannerState<'c>,
    /// The table, and its range entry.
    rel: &'a Relation,
    rt: u32,
    key: &'a Key,
    /// The conditions of the bounds of the table itself, if it has a default partition.
    own: Vec<BoundExpr>,
    when: When,
    steps: Vec<PruneStep>,
    /// A condition reads a value that is known when the plan starts, but not before.
    mutable: bool,
    /// A condition reads a value of another part of the plan.
    reads_plan: bool,
}

impl Builder<'_, '_> {
    fn add(&mut self, step: PruneStep) -> usize {
        self.steps.push(step);
        self.steps.len() - 1
    }

    /// Steps for all of `clauses` together: the last one has the result (PG `gen_partprune_steps_internal`). `None` if
    /// no row passes them.
    fn conjunction(&mut self, clauses: &[BoundExpr]) -> Result<Option<Vec<usize>>> {
        pgarbor_common::stack::check()?;
        let columns = self.key.columns.len();
        if !self.own.is_empty() && proof::refuted(self.st.ctx.env, &self.own, clauses, false) {
            return Ok(None);
        }
        let mut result: Vec<usize> = Vec::new();
        let mut compared: Vec<Vec<Comparison>> = vec![Vec::new(); columns];
        let (mut nulls, mut not_nulls) = (BTreeSet::new(), BTreeSet::new());
        for clause in clauses {
            if clause.is_false_const() || clause.is_null_const() {
                return Ok(None);
            }
            match &clause.kind {
                ExprKind::Bool(b) if b.op == BoolOp::Or => {
                    let mut arms = Vec::new();
                    let mut possible = false;
                    for arm in &b.args {
                        let Some(steps) = self.conjunction(std::slice::from_ref(arm))? else { continue };
                        possible = true;
                        // An arm that says nothing about the key leaves every partition.
                        let last = steps.last().copied();
                        arms.push(last.unwrap_or_else(|| self.add(PruneStep::Combine { any: true, of: Vec::new() })));
                    }
                    if !possible {
                        return Ok(None);
                    }
                    result.push(self.add(PruneStep::Combine { any: true, of: arms }));
                    continue;
                }
                ExprKind::Bool(b) if b.op == BoolOp::And => {
                    let Some(steps) = self.conjunction(&b.args)? else { return Ok(None) };
                    result.extend(steps.last());
                    continue;
                }
                _ => {}
            }
            for i in 0..columns {
                match self.match_clause(clause, i)? {
                    Match::Compare(c) => {
                        if nulls.contains(&i) {
                            return Ok(None);
                        }
                        compared[i].push(c);
                    }
                    Match::Null(true) => {
                        if not_nulls.contains(&i) || !compared[i].is_empty() {
                            return Ok(None);
                        }
                        nulls.insert(i);
                    }
                    Match::Null(false) => {
                        if nulls.contains(&i) {
                            return Ok(None);
                        }
                        not_nulls.insert(i);
                    }
                    Match::Steps(steps) => result.extend(steps),
                    Match::Contradiction => return Ok(None),
                    Match::No => continue,
                    Match::Never => {}
                }
                break;
            }
        }
        let hash = self.key.strategy == b'h';
        if !nulls.is_empty() && (!hash || nulls.len() == columns) {
            result.push(self.add(PruneStep::Compare { strategy: None, values: Vec::new(), nulls: nulls.into_iter().collect() }));
        } else if compared.iter().any(|c| !c.is_empty()) {
            let steps = if hash { self.hash_steps(&compared, &nulls) } else { self.ordered_steps(&compared) };
            result.extend(steps);
        } else if not_nulls.len() == columns {
            result.push(self.add(PruneStep::Compare { strategy: None, values: Vec::new(), nulls: Vec::new() }));
        }
        if result.len() > 1 {
            let of = result.clone();
            result.push(self.add(PruneStep::Combine { any: false, of }));
        }
        Ok(Some(result))
    }

    /// Steps from comparisons by order (PG `gen_prune_steps_from_opexps`): one for each comparison, with the comparisons
    /// of the columns before it that go with it.
    fn ordered_steps(&mut self, compared: &[Vec<Comparison>]) -> Vec<usize> {
        let mut usable: Vec<&Comparison> = Vec::new();
        for column in compared {
            if column.is_empty() && self.key.strategy == b'r' {
                break;
            }
            usable.extend(column);
            // Columns after one that is only known not to be equal say nothing.
            if column.iter().any(|c| matches!(c.strategy, partprune::LESS | partprune::GREATER)) {
                break;
            }
        }
        let mut out = Vec::new();
        for strategy in partprune::LESS..=partprune::GREATER {
            for last in usable.iter().filter(|c| c.strategy == strategy) {
                let mut before: Vec<Vec<&Comparison>> = Vec::new();
                for column in 0..last.column {
                    let goes_with = |c: &&&Comparison| {
                        c.column == column
                            && match c.strategy {
                                partprune::EQUAL => true,
                                partprune::LESS_EQUAL => strategy <= partprune::LESS_EQUAL,
                                partprune::GREATER_EQUAL => strategy >= partprune::GREATER_EQUAL,
                                _ => false,
                            }
                    };
                    before.push(usable.iter().filter(goes_with).copied().collect());
                }
                if before.iter().any(Vec::is_empty) {
                    break;
                }
                out.extend(self.combinations(before, last, Vec::new()));
            }
        }
        out
    }

    /// Steps from equality with hashed keys: a value or NULL is needed for every column.
    fn hash_steps(&mut self, compared: &[Vec<Comparison>], nulls: &BTreeSet<usize>) -> Vec<usize> {
        if compared.iter().enumerate().any(|(i, c)| c.is_empty() && !nulls.contains(&i)) {
            return Vec::new();
        }
        let mut given: Vec<Vec<&Comparison>> = compared.iter().filter(|c| !c.is_empty()).map(|c| c.iter().collect()).collect();
        let Some(last) = given.pop() else { return Vec::new() };
        last.into_iter().flat_map(|last| self.combinations(given.clone(), last, nulls.iter().copied().collect())).collect()
    }

    /// One step for each way to choose one comparison from every list in `before`, then `last` (PG
    /// `get_steps_using_prefix`).
    fn combinations(&mut self, before: Vec<Vec<&Comparison>>, last: &Comparison, nulls: Vec<usize>) -> Vec<usize> {
        let mut before = before;
        // The choices multiply with every key column. Past the budget, one comparison stands for each
        // column: fewer steps only keep partitions that the others might have excluded.
        if before.iter().fold(1usize, |n, column| n.saturating_mul(column.len())) > MAX_STEPS_PER_COMPARISON {
            before.iter_mut().for_each(|column| column.truncate(1));
        }
        let mut rows: Vec<Vec<PruneValue>> = vec![Vec::new()];
        for column in before {
            let longer = |row: &Vec<PruneValue>| {
                let row = row.clone();
                column.iter().map(move |c| row.iter().cloned().chain([c.value.clone()]).collect::<Vec<_>>()).collect::<Vec<_>>()
            };
            rows = rows.iter().flat_map(longer).collect();
        }
        let strategy = Some(last.strategy).filter(|_| !last.not_equal);
        let step = |mut values: Vec<PruneValue>| {
            values.push(last.value.clone());
            PruneStep::Compare { strategy, values, nulls: nulls.clone() }
        };
        rows.into_iter().map(|values| self.add(step(values))).collect()
    }

    /// PG `match_clause_to_partition_key`.
    fn match_clause(&mut self, clause: &BoundExpr, i: usize) -> Result<Match> {
        let key = self.key;
        let column = &key.columns[i];
        let Some(expr) = &column.expr else { return Ok(Match::No) };
        let boolean = self.match_boolean(clause, i, expr)?;
        if !matches!(boolean, Match::No | Match::Never) {
            return Ok(boolean);
        }
        match &clause.kind {
            ExprKind::Op(o) => {
                let [left, right] = o.args.as_slice() else { return Ok(boolean) };
                let (value, op) = if strip(left) == strip(expr) {
                    (right, o.op.op)
                } else if strip(right) == strip(expr) {
                    let commutator = self.st.ctx.env.operator_info(o.op.op).map_or(0, |op| op.commutator);
                    if commutator == 0 {
                        return Ok(Match::Never);
                    }
                    (left, commutator)
                } else {
                    return Ok(Match::No);
                };
                let Some((member, not_equal)) = self.member(column, op) else { return Ok(Match::No) };
                if !collation_fits(column, self.collation(&o.op, &o.args), member.strategy == partprune::EQUAL && !not_equal, self.st.ctx.env) {
                    return Ok(Match::No);
                }
                if !o.op.strict {
                    return Ok(Match::Never);
                }
                if !self.usable(value, &o.op) {
                    return Ok(Match::Never);
                }
                let right = self.st.ctx.env.operator_info(op).map_or(member.righttype, |op| op.right);
                let hash = key.strategy == b'h';
                let proc = if right == column.input && !hash {
                    0
                } else {
                    let (left, number) = if hash { (right, partition::HASH_EXTENDED_PROC) } else { (column.input, 1) };
                    match column.procs.iter().find(|p| p.lefttype == left && p.righttype == right && p.procnum == number) {
                        Some(p) => p.proc,
                        None => return Ok(Match::No),
                    }
                };
                let value = PruneValue { expr: strip(value).clone(), proc };
                Ok(Match::Compare(Comparison { column: i, strategy: if hash { partprune::EQUAL } else { member.strategy }, not_equal, value }))
            }
            ExprKind::ScalarArrayOp(s) => {
                if strip(&s.left) != strip(expr) {
                    return Ok(Match::No);
                }
                let Some((member, not_equal)) = self.member(column, s.op.op) else { return Ok(Match::No) };
                if !collation_fits(column, self.collation(&s.op, [&s.left, &s.right]), member.strategy == partprune::EQUAL && !not_equal, self.st.ctx.env) {
                    return Ok(Match::No);
                }
                if !s.op.strict || !self.usable(&s.right, &s.op) {
                    return Ok(Match::Never);
                }
                let values: Vec<BoundExpr> = match &strip(&s.right).kind {
                    ExprKind::Const(Datum::Null) => return Ok(Match::Contradiction),
                    ExprKind::Const(Datum::Array(a)) => {
                        // No value passes ANY of no values. (ALL of none says nothing.)
                        if s.use_or && a.items.is_empty() {
                            return Ok(Match::Contradiction);
                        }
                        // The operator is strict: a NULL adds nothing to ANY, and no value passes ALL with one.
                        if !s.use_or && a.items.iter().any(Datum::is_null) {
                            return Ok(Match::Contradiction);
                        }
                        let given = a.items.iter().filter(|d| !d.is_null());
                        given.map(|d| BoundExpr::constant(d.clone(), TypeId::of(a.elem))).collect()
                    }
                    // An array that is converted as a whole is not looked into (PG `ArrayCoerceExpr`).
                    ExprKind::Array(a) if !a.multidims && strip(&s.right).ty == s.right.ty => a.elements.clone(),
                    _ => return Ok(Match::Never),
                };
                let op = |v| BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: s.op.clone(), args: vec![s.left.clone(), v] })), TypeId::BOOL);
                let mut each: Vec<BoundExpr> = values.into_iter().map(op).collect();
                if s.use_or && each.len() > 1 {
                    each = vec![BoundExpr::or_all(each)];
                }
                self.steps_of(&each)
            }
            // PG `match_clause_to_partition_key` does not look at `argisrow`: a test of the fields of a row
            // key prunes as a test of the key itself.
            ExprKind::NullTest(t) => {
                Ok(if strip(&t.arg) == strip(expr) { Match::Null(t.is_null) } else { Match::No })
            }
            _ => Ok(boolean),
        }
    }

    /// The steps of conditions that stand for one.
    fn steps_of(&mut self, clauses: &[BoundExpr]) -> Result<Match> {
        Ok(match self.conjunction(clauses)? {
            None => Match::Contradiction,
            Some(steps) if steps.is_empty() => Match::Never,
            Some(steps) => Match::Steps(steps),
        })
    }

    /// Conditions that a boolean key is by itself (PG `match_boolean_partition_clause`).
    fn match_boolean(&mut self, clause: &BoundExpr, i: usize, expr: &BoundExpr) -> Result<Match> {
        if !BOOL_FAMILIES.contains(&self.key.columns[i].family) {
            return Ok(Match::Never);
        }
        let is = |value: bool, key: &Key| {
            let hash = key.strategy == b'h';
            let own = key.columns[i].procs.iter().find(|p| p.procnum == partition::HASH_EXTENDED_PROC);
            let proc = if hash { own.map_or(0, |p| p.proc) } else { 0 };
            let value = PruneValue { expr: BoundExpr::bool_const(value), proc };
            Match::Compare(Comparison { column: i, strategy: partprune::EQUAL, not_equal: false, value })
        };
        if let ExprKind::BooleanTest(t) = &clause.kind {
            if strip(&t.arg) != strip(expr) {
                return Ok(Match::No);
            }
            let or_null = |test: BoolTestKind| {
                let test = BoundExpr::new(ExprKind::BooleanTest(Box::new(BooleanTest { arg: t.arg.clone(), test })), TypeId::BOOL);
                let null = NullTest { arg: t.arg.clone(), is_null: true, row_semantics: false };
                BoundExpr::or_all(vec![test, BoundExpr::new(ExprKind::NullTest(Box::new(null)), TypeId::BOOL)])
            };
            return Ok(match t.test {
                BoolTestKind::IsTrue => is(true, self.key),
                BoolTestKind::IsFalse => is(false, self.key),
                BoolTestKind::IsUnknown => Match::Null(true),
                BoolTestKind::IsNotUnknown => Match::Null(false),
                BoolTestKind::IsNotTrue => self.steps_of(&[or_null(BoolTestKind::IsFalse)])?,
                BoolTestKind::IsNotFalse => self.steps_of(&[or_null(BoolTestKind::IsTrue)])?,
            });
        }
        let (part, not) = match &clause.kind {
            ExprKind::Bool(b) if b.op == BoolOp::Not => (b.args.first().unwrap_or(clause), true),
            _ => (clause, false),
        };
        if strip(part) == strip(expr) {
            return Ok(is(!not, self.key));
        }
        let opposite = simplify_expr(self.st, BoundExpr::not(strip(part).clone()))?;
        Ok(if strip(&opposite) == strip(expr) { is(not, self.key) } else { Match::No })
    }

    /// The member of the operator family of `column` that `op` is, or for lists that `op` is the negation of if that is
    /// equality.
    fn member<'k>(&self, column: &'k KeyColumn, op: Oid) -> Option<(&'k AmOpEntry, bool)> {
        let find = |op: Oid| column.operators.iter().find(|o| o.operator == op && o.purpose == b's');
        if let Some(member) = find(op) {
            return Some((member, false));
        }
        let negator = self.st.ctx.env.operator_info(op).map(|o| o.negator).filter(|n| *n != 0 && self.key.strategy == b'l')?;
        find(negator).filter(|o| o.strategy == partprune::EQUAL).map(|o| (o, true))
    }

    /// The collation `op` uses: that of a `COLLATE` in its operands `args`, or else that of their columns.
    fn collation<'e>(&self, op: &OpRef, args: impl IntoIterator<Item = &'e BoundExpr> + Clone) -> Oid {
        if op.collation != 0 {
            return op.collation;
        }
        if let Some(written) = args.clone().into_iter().find_map(|a| a.explicit_result_collation()) {
            return written;
        }
        let mut found = 0;
        for arg in args {
            arg.walk(&mut |e| {
                if let ExprKind::Column(c) = &e.kind {
                    let own = usize::try_from(c.attnum).ok().and_then(|n| self.rel.columns.get(n.checked_sub(1)?));
                    if let Some(own) = own.filter(|_| found == 0 && c.levels_up == 0 && c.rt_index == self.rt) {
                        found = own.collation;
                    }
                }
                true
            });
        }
        found
    }

    /// Whether `value` can be compared by `op` at the time the steps are for. Notes what an earlier or later time would
    /// make possible.
    fn usable(&mut self, value: &BoundExpr, op: &OpRef) -> bool {
        if !strip(value).is_const() {
            if self.when == When::Planning {
                return false;
            }
            let row = value.any(&mut |e| match &e.kind {
                ExprKind::Column(c) => c.levels_up == 0,
                ExprKind::SubPlan(s) => !s.args.is_empty() || s.test.is_some(),
                ExprKind::InputRef(_) | ExprKind::SubLink(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::Grouping(_) => true,
                _ => false,
            });
            // What an init plan returns is a parameter here, however it was computed.
            if row || value.is_volatile_around_sublinks() {
                return false;
            }
            if reads_plan(value) {
                self.reads_plan = true;
                if self.when != When::Scan {
                    return false;
                }
            } else {
                self.mutable = true;
            }
        }
        if op.volatility != Volatility::Immutable {
            self.mutable = true;
            return self.when != When::Planning;
        }
        true
    }
}

/// Whether `e` reads a value of another part of the plan (PG: a `PARAM_EXEC` parameter).
fn reads_plan(e: &BoundExpr) -> bool {
    e.any(&mut |e| matches!(&e.kind, ExprKind::OuterRef(_) | ExprKind::SubPlan(_)) || matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0))
}

/// `e` without what only gives it another type or collation.
fn strip(e: &BoundExpr) -> &BoundExpr {
    let mut e = e;
    loop {
        e = match &e.kind {
            ExprKind::Cast(c) if c.plan.is_noop() => &c.arg,
            ExprKind::Collate(c) => &c.arg,
            _ => return e,
        };
    }
}

/// Whether an operator compares under the collation of the key item. An operator without a collation of its own uses
/// the default one.
pub(crate) fn same_collation(item: &KeyItem, collation: Oid) -> bool {
    let collation = if collation == 0 { DEFAULT_COLLATION } else { collation };
    item.collation == 0 || item.collation == collation
}

/// Whether a comparison under `collation` can rule partitions of `column` out. PG asks for the key's own collation.
/// Rows of an older build sit in byte order, and equal values under a deterministic collation are equal bytes, so an
/// equality under any deterministic collation finds the partition of the bytes as well.
fn collation_fits(column: &KeyColumn, collation: Oid, equality: bool, env: &CatalogEnv) -> bool {
    if same_collation(&column.item, collation) {
        return true;
    }
    let collation = if collation == 0 { DEFAULT_COLLATION } else { collation };
    column.byte_placed && equality && env.collation_info(collation).is_some_and(|c| c.deterministic)
}

/// Values and support functions while planning.
struct Constants<'a, 'c> {
    ctx: &'a PlanContext<'c>,
    /// A function could not be called.
    unknown: bool,
}

/// Leave out of every `Append` below `node` the children that its start steps rule out.
pub fn prune_at_start(env: &CatalogEnv, node: &mut PlanNode, calls: &mut dyn PruneCalls) -> Result<()> {
    if let NodeKind::Append(a) = &mut node.kind {
        if let Some(tree) = a.prune.as_mut().filter(|p| p.any_steps(true)) {
            let mut kept = BTreeSet::new();
            tree.matching(env, true, calls, &mut kept)?;
            if calls.left_unknown() {
                tree.keep_undecided(&kept);
            } else {
                tree.keep(&kept);
            }
            a.removed += a.children.len() - kept.len();
            let mut i = 0;
            a.children.retain(|_| {
                i += 1;
                kept.contains(&(i - 1))
            });
        }
    }
    for child in node.children_mut() {
        prune_at_start(env, child, calls)?;
    }
    Ok(())
}

/// Values for EXPLAIN of a generic plan: the parameters are known, functions are not called.
pub(crate) struct Parameters<'a, 'c> {
    pub ctx: &'a PlanContext<'c>,
    pub values: &'a [Datum],
    /// A value was not known: a stable function is not called while planning.
    pub unknown: bool,
}

impl PruneCalls for Parameters<'_, '_> {
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>> {
        let known = e.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Param(n) = x.kind {
                if let Some(v) = (n as usize).checked_sub(1).and_then(|i| self.values.get(i)) {
                    return Ok(BoundExpr::constant(v.clone(), x.ty).collated(x.collation));
                }
            }
            simplify_node(self.ctx, x)
        })?;
        // Not constant when a function that is not folded (a stable one) takes it: left to the executor.
        let value = strip(&known).as_const().cloned();
        self.unknown |= value.is_none();
        Ok(value)
    }

    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>> {
        let mut constants = Constants { ctx: self.ctx, unknown: false };
        let value = constants.call(proc, collation, args, result)?;
        self.unknown |= constants.unknown;
        Ok(value)
    }

    fn left_unknown(&self) -> bool {
        self.unknown
    }
}

/// The call of support function `proc` with these values.
pub fn support_call(env: &CatalogEnv, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> BoundExpr {
    let args = args.into_iter().map(|(d, ty)| BoundExpr::constant(d, ty)).collect();
    let function = env.snapshot().function(proc);
    let call = FuncCallExpr {
        func: proc,
        name: function.map(|f| f.name.clone()).unwrap_or_default(),
        args,
        variadic: false,
        retset: false,
        volatility: function.map_or(Volatility::Immutable, |f| f.volatility.to_types()),
        strict: function.is_none_or(|f| f.strict),
        is_cast_call: false,
        sql_extract: false,
        sql_normalize: false,
        input_collation: collation,
        packed_arg: false,
        identity_next: false,
        sql_at_time_zone: false,
        sql_at_local: false, written_args: None,
    };
    BoundExpr::new(ExprKind::FuncCall(Box::new(call)), result)
}

impl PruneCalls for Constants<'_, '_> {
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>> {
        strip(e).as_const().cloned().map(Some).ok_or_else(|| PgError::internal("a value to prune partitions with is not constant"))
    }

    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>> {
        let value = if proc < FIRST_NORMAL_OID {
            let args: Vec<BoundExpr> = args.into_iter().map(|(d, ty)| BoundExpr::constant(d, ty)).collect();
            fold_call(self.ctx, proc, collation, &args, result)?
        } else {
            simplify_node(self.ctx, support_call(self.ctx.env, proc, collation, args, result))?.as_const().cloned()
        };
        if value.is_none() {
            self.unknown = true;
        }
        Ok(value)
    }
}
