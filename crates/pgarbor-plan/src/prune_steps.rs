//! Partition-pruning step generation from query clauses (PG `partprune.c`).
use std::collections::BTreeSet;

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::{AmOpEntry, AmProcEntry, Relation};
use pgarbor_catalog::partition::{self, KeyItem};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolOp, BoolTestKind, BooleanTest, BoundExpr, ExprKind, NullTest, OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

use super::{collation_fits, partition_qual, reads_plan, strip};
use crate::bitmap::key_expr;
use crate::context::PlannerState;
use crate::partprune::{self, PartitionBounds, PruneStep, PruneValue};
use crate::proof;
use crate::simplify::{simplify_expr, split_conjuncts};

/// The most pruning steps made for one comparison of a multicolumn key.
const MAX_STEPS_PER_COMPARISON: usize = 4096;
/// Operator families of boolean, btree and hash.
const BOOL_FAMILIES: [Oid; 2] = [424, 2222];

/// When the steps are run, which decides what they may read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum When {
    /// While planning: constants.
    Planning,
    /// When the plan starts: also parameters of the statement and stable functions.
    Start,
    /// Whenever the scan starts: also values of other parts of the plan.
    Scan,
}

pub(super) struct KeyColumn {
    /// The key as conditions have it; `None` if its text no longer binds.
    expr: Option<BoundExpr>,
    pub(super) item: KeyItem,
    /// The rows were placed in byte order, not in the order of the key's collation (a table of an older build).
    pub(super) byte_placed: bool,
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

pub(super) struct Generated {
    pub(super) steps: Vec<PruneStep>,
    pub(super) mutable: bool,
    pub(super) reads_plan: bool,
}

/// `None` if the conditions contradict each other.
pub(super) fn generate(st: &mut PlannerState, rel: &Relation, rt: u32, bounds: &PartitionBounds, quals: &[BoundExpr], when: When) -> Result<Option<Generated>> {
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
            for (i, compared_col) in compared.iter_mut().enumerate().take(columns) {
                match self.match_clause(clause, i)? {
                    Match::Compare(c) => {
                        if nulls.contains(&i) {
                            return Ok(None);
                        }
                        compared_col.push(c);
                    }
                    Match::Null(true) => {
                        if not_nulls.contains(&i) || !compared_col.is_empty() {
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
        let strategy = (!last.not_equal).then_some(last.strategy);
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
