//! Ported from PostgreSQL's `src/backend/optimizer/prep/prepjointree.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! From a logical plan to the join problem.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{
    BoolExpr, BoolOp, BoundExpr, BoundMerge, BoundValues, ColumnRef, ExprKind, FromItem, JoinKind, MergeActionKind,
    MergeMatchKind, NullTest, RangeEntry, RangeKind,
};
use pgarbor_types::TypeId;

use super::allpaths::conjuncts;
use super::equivclass::{Classes, Operators};
use super::initsplan::{above, forced_null, kind_of, Entry, Kind, Problem, Tree, Visible};
use super::relids::{NullSets, Relids, LIMIT};
use crate::context::PlannerState;
use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Goal;
use crate::plan::{PlanNode, TableRef};
use crate::pushdown::{is_strict_for_rels, is_volatile};
use crate::relstats::clamp_rows;
use crate::subplan;

/// Most members of a FROM clause that are planned here.
pub(crate) const MOST: usize = 100;

/// The join problem of `lp`, its tree, and what may have made the columns NULL above it. `None` if there are too many
/// members.
pub(crate) fn problem(st: &mut PlannerState, lp: &LogicalPlan) -> Result<Option<(Problem, Tree, Visible)>> {
    let mut p = Problem {
        level: lp.level,
        entries: Vec::new(),
        nulls: NullSets::new(),
        base: Relids::EMPTY,
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Classes::default(),
        ops: Operators::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Visible::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: Default::default(),
        shares: None,
        view: None,
        limits: (st.ctx.options.from_collapse_limit, st.ctx.options.join_collapse_limit),
    };
    let mut ids = Vec::new();
    entries_of(lp, &mut ids);
    // The entries of merged sub-queries have no rows, but the numbers of joins are none of theirs.
    let most = ids.iter().chain(&lp.rels).copied().max().unwrap_or(0);
    if most + ids.len() as u32 + 1 >= LIMIT {
        return Ok(None);
    }
    p.entries.resize_with(most as usize + 1, || None);
    p.base = ids.iter().copied().collect();
    let mut next = most + 1;
    let (mut tree, visible) = p.convert(st, lp, &mut next, &Visible::default())?;
    let seen = std::mem::take(&mut p.seen);
    p.settle_computed(&seen)?;
    p.reduce_to_anti(&mut tree, &mut Vec::new())?;
    Ok(Some((p, tree, visible)))
}

fn entries_of(lp: &LogicalPlan, out: &mut Vec<u32>) {
    match &lp.node {
        LogicalNode::Join(j) => {
            entries_of(&j.left, out);
            entries_of(&j.right, out);
        }
        LogicalNode::Filter(f) => entries_of(&f.input, out),
        LogicalNode::Scan(s) => out.push(s.rt_index),
        LogicalNode::Project(_) => out.extend(crate::build::marked_scan(lp).map(|s| s.rt_index)),
        _ => {}
    }
}

impl Problem {
    /// `outer` is how the entries to the left of this part read, which a LATERAL item inside it may name.
    fn convert(&mut self, st: &mut PlannerState, lp: &LogicalPlan, next: &mut u32, outer: &Visible) -> Result<(Tree, Visible)> {
        let (tree, mut visible) = self.convert_node(st, lp, next, outer)?;
        self.meet_computed(st, lp, outer, &mut visible);
        self.seen.extend(visible.iter().map(|(k, v)| (*k, *v)));
        Ok((tree, visible))
    }

    fn convert_node(&mut self, st: &mut PlannerState, lp: &LogicalPlan, next: &mut u32, outer: &Visible) -> Result<(Tree, Visible)> {
        pgarbor_common::stack::check()?;
        match &lp.node {
            LogicalNode::Join(j) => {
                let (kind, reversed) = kind_of(j.join_type);
                let (left, right) = if reversed { (&j.right, &j.left) } else { (&j.left, &j.right) };
                let (left, mut visible) = self.convert(st, left, next, outer)?;
                let mut beside = outer.clone();
                beside.extend(visible.iter().map(|(k, v)| (*k, *v)));
                let (right, others) = self.convert(st, right, next, &beside)?;
                let mut both = beside;
                both.extend(others.iter().map(|(k, v)| (*k, *v)));
                let quals = subplan::process_sublinks_in(st, j.quals.clone())?;
                let quals = self.place_all(quals, &both)?;
                let mut id = 0;
                if matches!(kind, Kind::Left | Kind::Full) {
                    id = *next;
                    *next += 1;
                    self.join_scopes.push((lp.rels.iter().copied().collect::<Relids>().and(self.base), id));
                    visible.extend(others.iter().map(|(k, v)| (*k, v.with(id))));
                    if kind == Kind::Full {
                        visible.values_mut().for_each(|v| *v = v.with(id));
                    }
                } else if kind == Kind::Inner {
                    visible.extend(others);
                }
                Ok((Tree::Join { kind, left: Box::new(left), right: Box::new(right), quals, id, list: j.from_list }, visible))
            }
            LogicalNode::Filter(f) => {
                let LogicalFilter { input, quals } = f.as_ref();
                let (input, visible) = self.convert(st, input, next, outer)?;
                let quals = subplan::process_sublinks_in(st, quals.clone())?;
                let mut named = outer.clone();
                named.extend(visible.iter().map(|(k, v)| (*k, *v)));
                let quals = self.place_all(quals, &named)?;
                Ok((Tree::Where { input: Box::new(input), quals }, visible))
            }
            LogicalNode::Scan(scan) => {
                let id = scan.rt_index;
                let mut plan = lp.clone();
                let mut quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
                if let LogicalNode::Scan(own) = &mut plan.node {
                    own.quals.clear();
                    for p in &mut own.policies {
                        p.qual = subplan::process_sublinks(st, p.qual.clone())?;
                        self.security = self.security.max(p.level as u32 + 1);
                        if p.merged {
                            if let Some(pos) = quals.iter().position(|q| *q == p.qual) {
                                quals.remove(pos);
                            }
                            p.merged = false;
                        }
                    }
                    if let ScanSource::Table { table, .. } = &own.source {
                        let snap = st.ctx.env.snapshot();
                        // The members of an inheritance tree need not have the constraints of their parent; partitions
                        // have them.
                        let rel = snap.relation(table.oid);
                        if let Some(rel) = rel.filter(|r| r.partition_key.is_some() || !st.is_inherit_scan(lp.level, scan.rt_index)) {
                            self.classes.not_null.extend(crate::planner::not_null_columns(snap, rel).map(|attnum| (id, attnum)));
                        }
                    }
                }
                let entry = Entry {
                    plan,
                    quals: Vec::new(),
                    joins: Vec::new(),
                    nulled_by: Relids::EMPTY,
                    reads: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    read_by: Relids::EMPTY,
                    rows: 1.0,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    inherits: false,
                };
                if let Some(place) = self.entries.get_mut(id as usize) {
                    *place = Some(entry);
                }
                let mut tree = Tree::Entry(id);
                if !quals.is_empty() {
                    let mut named = outer.clone();
                    named.insert(id, Relids::EMPTY);
                    let quals = self.place_all(quals, &named)?;
                    tree = Tree::Where { input: Box::new(tree), quals };
                }
                Ok((tree, Visible::from([(id, Relids::EMPTY)])))
            }
            LogicalNode::Project(project) if let Some(scan) = crate::build::marked_scan(lp) => {
                let (tree, visible) = self.convert_node(st, &project.input, next, outer)?;
                if let Some(entry) = self.entry_mut(scan.rt_index) {
                    let mut plan = lp.clone();
                    if let LogicalNode::Project(p) = &mut plan.node {
                        p.input = entry.plan.clone();
                    }
                    entry.plan = plan;
                }
                Ok((tree, visible))
            }
            _ => Err(pgarbor_common::PgError::internal("a FROM clause with an unknown part")),
        }
    }

    fn place_all(&mut self, quals: Vec<BoundExpr>, visible: &Visible) -> Result<Vec<BoundExpr>> {
        quals.into_iter().map(|q| self.place(q, visible)).collect()
    }

    /// A left join of which only the rows without a partner pass the conditions above is an antijoin (the last part of PG
    /// `reduce_outer_joins`). `null` holds the columns that are NULL in all rows that pass.
    fn reduce_to_anti(&self, tree: &mut Tree, null: &mut Vec<(u32, i16)>) -> Result<()> {
        let nulls_in = |quals: &[BoundExpr], null: &mut Vec<(u32, i16)>| {
            for q in quals {
                if let (Some(rt), Some(c)) = (forced_null(q), null_column(q)) {
                    null.push((NullSets::entry(rt), c.attnum));
                }
            }
        };
        match tree {
            Tree::Entry(_) => Ok(()),
            Tree::Where { input, quals } => {
                nulls_in(quals, null);
                self.reduce_to_anti(input, null)
            }
            Tree::Join { kind, left, right, quals, .. } => {
                if *kind == Kind::Left && !null.is_empty() {
                    let inside = members(right);
                    for (entry, attnum) in null.iter().filter(|(e, _)| inside.has(*e)) {
                        if self.never_null_in(quals, *entry, *attnum)? {
                            *kind = Kind::Anti;
                            break;
                        }
                    }
                }
                match kind {
                    Kind::Inner | Kind::Semi => {
                        nulls_in(quals, null);
                        self.reduce_to_anti(left, &mut null.clone())?;
                        self.reduce_to_anti(right, null)
                    }
                    Kind::Left | Kind::Anti => {
                        self.reduce_to_anti(left, null)?;
                        let mut own = Vec::new();
                        nulls_in(quals, &mut own);
                        self.reduce_to_anti(right, &mut own)
                    }
                    Kind::Full => {
                        self.reduce_to_anti(left, &mut Vec::new())?;
                        self.reduce_to_anti(right, &mut Vec::new())
                    }
                }
            }
        }
    }

    /// Whether one of `quals` fails when the column is NULL, whatever the others are.
    fn never_null_in(&self, quals: &[BoundExpr], entry: u32, attnum: i16) -> Result<bool> {
        const ONLY: u32 = u32::MAX;
        for q in quals {
            let q = q.clone().transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind {
                    if c.levels_up == 0 && NullSets::entry(c.rt_index) == entry && c.attnum == attnum {
                        c.rt_index = ONLY;
                    }
                }
                Ok(e)
            })?;
            if is_strict_for_rels(&q, &[ONLY])? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Bytes of a joined row, of the columns that are read above.
    pub fn width(&self, st: &PlannerState, relids: Relids) -> f64 {
        let read = self.needed_order.iter().filter(|(e, a)| {
            let at = self.needed.get(&(*e, *a)).copied().unwrap_or_default();
            relids.has(*e) && !at.minus(relids).is_empty()
        });
        let columns: f64 = read.map(|(e, a)| self.entry(*e).map_or(0.0, |entry| entry.column_width(*a))).sum();
        columns + self.computed_width(st, relids)
    }

    /// The columns of `relids` that are read above, the first one named first.
    pub fn columns_of(&self, relids: Relids) -> impl Iterator<Item = (u32, i16)> + '_ {
        self.needed_order.iter().copied().filter(move |(e, _)| relids.has(*e))
    }

    /// Whether the rows of the members have a volatile column.
    pub fn returns_volatile(&self, relids: Relids) -> bool {
        relids.iter().filter_map(|id| self.entry(id)).any(|e| e.node.as_ref().is_some_and(crate::join::reads_volatile))
    }

    /// The conditions go to the scans, and what is not a table is planned.
    /// Conditions on entry `id` alone that follow from an `OR` condition joining it with others, when every arm of the
    /// `OR` has some (PG `extract_restriction_or_clauses`). With each, the condition it came from.
    fn restrictions_from_ors(&self, st: &PlannerState, id: u32) -> Result<Vec<(usize, BoundExpr)>> {
        let own = Relids::one(id);
        let Some(entry) = self.entry(id) else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        for c in &entry.joins {
            let clause = &self.clauses[*c];
            if clause.outer.has(id) || clause.has_clone || clause.is_clone || clause.relids.meets(entry.nulled_by) {
                continue;
            }
            let ExprKind::Bool(or) = &clause.expr.kind else { continue };
            if or.op != BoolOp::Or {
                continue;
            }
            let mut arms = Vec::with_capacity(or.args.len());
            for arm in &or.args {
                let mut parts = Vec::new();
                for part in conjuncts(arm) {
                    let plain = self.plain(part)?;
                    let mut read = Vec::new();
                    plain.collect_columns(0, &mut read);
                    let only_own = !read.is_empty() && read.iter().all(|r| own.has(r.rt_index));
                    if only_own && !is_volatile(&plain) && !plain.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))) {
                        parts.push(plain);
                    }
                }
                match parts.len() {
                    0 => break,
                    1 => arms.extend(parts),
                    _ => arms.push(bool_of(BoolOp::And, parts)),
                }
            }
            if arms.len() < or.args.len() {
                continue;
            }
            let restriction = bool_of(BoolOp::Or, arms);
            // One that keeps nearly every row is not worth its evaluation.
            if self.share_of_entry(st, id, std::slice::from_ref(&restriction))? <= 0.9 {
                out.push((*c, restriction));
            }
        }
        Ok(out)
    }

    pub fn settle_entries(&mut self, st: &mut PlannerState) -> Result<()> {
        for id in self.base.iter() {
            let Some(entry) = self.entry(id) else { continue };
            let mut quals = Vec::with_capacity(entry.quals.len());
            for c in &entry.quals {
                let q = self.spread(&self.clauses[*c].expr, &|_| false)?;
                quals.push(q);
            }
            let derived = self.restrictions_from_ors(st, id)?;
            let Some(entry) = self.entry(id) else { continue };
            let mut plan = entry.plan.clone();
            // Its values are computed over the paths made here.
            plan.rels.retain(|rt| *rt == id);
            let (mut table, mut inherits) = (false, false);
            if let LogicalNode::Scan(scan) = &mut plan.node {
                table = match &scan.source {
                    ScanSource::Table { is_virtual: false, .. } => true,
                    // A catalog with indexes is searched as a table is, by the values of outer rows too.
                    ScanSource::Table { table, .. } => crate::system_index::scans_by_index(scan, table),
                    _ => false,
                };
                if table {
                    scan.quals = quals.clone();
                    for (clause, restriction) in derived {
                        if !scan.quals.contains(&restriction) {
                            // The join condition now filters less than it would alone (PG `consider_new_or_clause`).
                            let whole = self.share(st, &[clause], None)?;
                            let part = self.share_of_entry(st, id, std::slice::from_ref(&restriction))?;
                            if part > 0.0 {
                                self.clauses[clause].selectivity = Some((whole / part).min(1.0));
                            }
                            scan.quals.push(restriction);
                        }
                    }
                    // Those of a table with members are looked at with the members.
                    inherits = matches!(scan.source, ScanSource::Table { is_virtual: false, .. }) && st.is_inherit_scan(plan.level, id);
                    if !inherits {
                        let (policies, all) = crate::planner::scan_conditions(st, plan.level, scan)?;
                        (scan.policies, scan.quals) = (policies, all);
                    }
                }
            }
            let rows;
            let mut node = None;
            let mut others = Vec::new();
            let mut partial = Vec::new();
            if inherits {
                rows = 1.0;
            } else if table {
                rows = match &plan.node {
                    LogicalNode::Scan(scan) => match scan.source {
                        ScanSource::Table { ref table, is_virtual: true } => {
                            crate::system_index::estimate(st, table.oid).map_or(1.0, |rel| rel.rows(&scan.quals))
                        }
                        _ => crate::cost::estimate_scan_rows(st, scan)?,
                    },
                    _ => 1.0,
                };
            } else {
                // The members of an inheritance tree test what a value read from other rows is compared with, too.
                let members = matches!(plan.node, LogicalNode::Scan(_)) && st.is_inherit_scan(plan.level, id);
                let (of_others, quals): (Vec<_>, Vec<_>) = quals.into_iter().partition(|q| members && crate::pushdown::expr_relids(q).iter().any(|r| *r != id));
                plan = crate::pushdown::push_down_quals(st, plan, quals)?;
                match &mut plan.node {
                    LogicalNode::Scan(scan) => scan.quals.extend(of_others),
                    _ => plan = crate::pushdown::push_down_quals(st, plan, of_others)?,
                }
                let goal = Goal { every_order: true, ..Goal::default() };
                let rel = crate::planner::at_level(st, plan.level, |st| crate::upper::paths(st, &plan, goal))?;
                let best = Rc::clone(rel.cheapest()?);
                let planned = best.build(st)?;
                rows = planned.est.rows;
                node = Some(planned);
                partial = rel.partial.clone();
                others = rel.paths.into_iter().filter(|p| !Rc::ptr_eq(p, &best) && !p.order.is_empty()).collect();
            }
            let mut reads = Vec::new();
            if let Some(node) = &node {
                outer_columns(st, node, self.level, &|rt| rt != id && (self.base.has(rt) || self.computed.iter().any(|c| c.entry == rt)), &mut reads);
            }
            if let Some(entry) = self.entry_mut(id) {
                (entry.plan, entry.rows, entry.node, entry.reads) = (plan, clamp_rows(rows), node, reads);
                (entry.others, entry.partial, entry.inherits) = (others, partial, inherits);
            }
        }
        for id in self.base.iter() {
            for read in self.entry(id).map(|e| e.reads.clone()).unwrap_or_default() {
                self.note_needed(&read, Relids::one(id));
            }
        }
        self.note_sources();
        self.note_lateral();
        Ok(())
    }

    /// The columns of the target list and what else is above the joins.
    pub fn note_above(&mut self, lp: &LogicalPlan) {
        let mut node = lp;
        while let LogicalNode::Filter(f) = &node.node {
            node = &f.input;
        }
        let listed = match &node.node {
            LogicalNode::Join(j) => j.above.clone(),
            _ => None,
        };
        let columns = listed.unwrap_or_else(|| {
            let of = |e: &Entry| e.scan().map(|s| (s.rt_index, s.reads.as_ref().map(|r| r.columns.clone())));
            let all = self.entries.iter().flatten().filter_map(of);
            let named = self.computed.iter().map(|c| (c.entry, c.attnum));
            all.flat_map(|(id, columns)| columns.unwrap_or_default().into_iter().map(move |a| (id, a))).chain(named).collect()
        });
        for (id, attnum) in columns {
            if self.base.has(id) || self.computed(id, attnum).is_some() {
                self.note_needed(&BoundExpr::column(0, id, attnum, TypeId::of(0)), above());
            }
        }
    }
}

fn null_column(e: &BoundExpr) -> Option<ColumnRef> {
    let mut columns = Vec::new();
    e.collect_columns(0, &mut columns);
    columns.first().copied()
}

fn members(tree: &Tree) -> Relids {
    match tree {
        Tree::Entry(id) => Relids::one(*id),
        Tree::Where { input, .. } => members(input),
        Tree::Join { left, right, .. } => members(left).or(members(right)),
    }
}

/// The columns of `of` at query level `owner` that the nodes of the plan of another range entry read.
fn outer_columns(st: &PlannerState, node: &PlanNode, owner: u32, of: &dyn Fn(u32) -> bool, out: &mut Vec<BoundExpr>) {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    for e in exprs {
        e.any(&mut |x| {
            if let ExprKind::Column(c) = &x.kind {
                if st.level_above(node.level, c.levels_up) == Some(owner) && c.rt_index < LIMIT && of(c.rt_index) {
                    let column = BoundExpr { kind: ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), ..x.clone() };
                    if !out.contains(&column) {
                        out.push(column);
                    }
                }
            }
            false
        });
    }
    for child in node.children() {
        outer_columns(st, child, owner, of, out);
    }
}

impl Entry {
    fn column_width(&self, attnum: i16) -> f64 {
        let Ok(slot) = usize::try_from(i32::from(attnum) - 1) else { return 8.0 };
        let Some(column) = self.plan.out.get(slot) else { return 8.0 };
        f64::from(crate::cost::output_width(std::slice::from_ref(column)))
    }

    pub fn table(&self) -> Option<&TableRef> {
        match self.scan().map(|s| &s.source) {
            Some(ScanSource::Table { table, .. }) if self.node.is_none() => Some(table),
            _ => None,
        }
    }
}

fn bool_of(op: BoolOp, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL)
}

/// Result of PG `transform_MERGE_to_join` describing the join shape and recheck condition.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MergeJoinPlan {
    pub join_type: crate::plan::JoinType,
    pub source_nullable: bool,
    pub target_nullable: bool,
    pub needs_recheck: bool,
    /// Recheck condition above the join (ANDed with `src IS NOT NULL` when `NOT MATCHED BY SOURCE` is present).
    pub recheck_condition: Option<BoundExpr>,
}

/// PG `transform_MERGE_to_join` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// Determines the join type required for a `MERGE` statement (ignoring `DO NOTHING` actions) and
/// constructs the post-join recheck condition with the `src IS NOT NULL` guard needed for non-strict
/// join conditions when `WHEN NOT MATCHED BY SOURCE` actions exist.
#[allow(dead_code)]
pub(crate) fn transform_merge_to_join(m: &BoundMerge) -> MergeJoinPlan {
    let mut have_by_source = false;
    let mut have_by_target = false;
    for w in &m.whens {
        if matches!(w.action, MergeActionKind::DoNothing) {
            continue;
        }
        match w.match_kind {
            MergeMatchKind::Matched => {}
            MergeMatchKind::NotMatchedBySource => have_by_source = true,
            MergeMatchKind::NotMatchedByTarget => have_by_target = true,
        }
    }
    let join_type = match (have_by_source, have_by_target) {
        (true, true) => crate::plan::JoinType::Full,
        (true, false) => crate::plan::JoinType::Left,
        (false, true) => crate::plan::JoinType::Right,
        (false, false) => crate::plan::JoinType::Inner,
    };
    let recheck_condition = if have_by_source {
        let source_rt = match &m.source {
            FromItem::Range(rt) => Some(*rt),
            FromItem::Join(_) => None,
        };
        if let Some(rt) = source_rt {
            let whole = BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD));
            let not_null = BoundExpr::new(
                ExprKind::NullTest(Box::new(NullTest { arg: whole, is_null: false, row_semantics: false })),
                TypeId::BOOL,
            );
            Some(bool_of(BoolOp::And, vec![not_null, m.join_condition.clone()]))
        } else {
            Some(m.join_condition.clone())
        }
    } else {
        None
    };
    MergeJoinPlan {
        join_type,
        source_nullable: have_by_source,
        target_nullable: have_by_target,
        needs_recheck: have_by_source,
        recheck_condition,
    }
}

/// PG `is_simple_values` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// A `VALUES` RTE is simple enough for PG's `pull_up_simple_values` when it has exactly one row,
/// contains no set-returning or volatile functions, and is the sole RTE in its query.
#[allow(dead_code)]
pub(crate) fn is_simple_values(rtable: &[RangeEntry], values: &BoundValues) -> bool {
    rtable.len() == 1 && is_simple_values_row(values)
}

/// Single-row `VALUES` eligibility check used for multi-table and `MERGE` pull-up.
#[allow(dead_code)]
pub(crate) fn is_simple_values_row(values: &BoundValues) -> bool {
    let [row] = values.rows.as_slice() else { return false };
    row.iter().all(|e| !e.contains_srf() && !crate::cte::calls_volatile(e))
}

/// PG `jointree_contains_lateral_outer_refs` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// Returns `true` if any qual under an outer join (or inside an already-restricted subtree)
/// references a relation at `levels_up > 0` outside `safe_upper_varnos`.
#[allow(dead_code)]
pub(crate) fn jointree_contains_lateral_outer_refs(
    item: &FromItem,
    restricted: bool,
    safe_upper_varnos: Relids,
) -> bool {
    match item {
        FromItem::Range(_) => false,
        FromItem::Join(j) => {
            let (restricted, safe) = if j.kind != pgarbor_sql::ir::JoinKind::Inner {
                (true, Relids::EMPTY)
            } else {
                (restricted, safe_upper_varnos)
            };
            if jointree_contains_lateral_outer_refs(&j.left, restricted, safe)
                || jointree_contains_lateral_outer_refs(&j.right, restricted, safe)
            {
                return true;
            }
            if restricted {
                if let Some(quals) = &j.quals {
                    let mut bad = false;
                    quals.any(&mut |e| {
                        if let ExprKind::Column(c) = &e.kind {
                            if c.levels_up == 1 && !safe.has(c.rt_index) {
                                bad = true;
                            }
                        }
                        bad
                    });
                    return bad;
                }
            }
            false
        }
    }
}

/// PG `get_relids_in_jointree` (`src/backend/optimizer/prep/prepjointree.c`).
#[allow(dead_code)]
pub(crate) fn get_relids_in_jointree(tree: &Tree, include_outer_joins: bool, include_inner_joins: bool) -> Relids {
    match tree {
        Tree::Entry(id) => Relids::one(*id),
        Tree::Where { input, .. } => get_relids_in_jointree(input, include_outer_joins, include_inner_joins),
        Tree::Join { kind, left, right, id, .. } => {
            let mut out = get_relids_in_jointree(left, include_outer_joins, include_inner_joins)
                .or(get_relids_in_jointree(right, include_outer_joins, include_inner_joins));
            if *id != 0 {
                if *kind == Kind::Inner {
                    if include_inner_joins {
                        out = out.with(*id);
                    }
                } else if include_outer_joins {
                    out = out.with(*id);
                }
            }
            out
        }
    }
}

/// PG `get_nullingrels` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// For each leaf range-table index in `from`, collects the synthetic outer-join IDs (assigned sequentially
/// from 1 in preorder) that potentially null that RTE.
#[allow(dead_code)]
pub(crate) fn get_nullingrels(from: &[FromItem]) -> std::collections::HashMap<u32, Relids> {
    let mut out = std::collections::HashMap::new();
    let mut next_oj = 1u32;
    for item in from {
        get_nullingrels_recurse(item, Relids::EMPTY, &mut next_oj, &mut out);
    }
    out
}

/// PG `get_nullingrels_recurse`.
fn get_nullingrels_recurse(
    item: &FromItem,
    upper_nullingrels: Relids,
    next_oj: &mut u32,
    out: &mut std::collections::HashMap<u32, Relids>,
) {
    match item {
        FromItem::Range(rt) => {
            out.insert(*rt, upper_nullingrels);
        }
        FromItem::Join(j) => {
            let oj_id = *next_oj;
            *next_oj += 1;
            let local = upper_nullingrels.with(oj_id);
            match j.kind {
                pgarbor_sql::ir::JoinKind::Inner => {
                    get_nullingrels_recurse(&j.left, upper_nullingrels, next_oj, out);
                    get_nullingrels_recurse(&j.right, upper_nullingrels, next_oj, out);
                }
                pgarbor_sql::ir::JoinKind::Left
                | pgarbor_sql::ir::JoinKind::Semi
                | pgarbor_sql::ir::JoinKind::Anti => {
                    get_nullingrels_recurse(&j.left, upper_nullingrels, next_oj, out);
                    get_nullingrels_recurse(&j.right, local, next_oj, out);
                }
                pgarbor_sql::ir::JoinKind::Full => {
                    get_nullingrels_recurse(&j.left, local, next_oj, out);
                    get_nullingrels_recurse(&j.right, local, next_oj, out);
                }
                pgarbor_sql::ir::JoinKind::Right => {
                    get_nullingrels_recurse(&j.left, local, next_oj, out);
                    get_nullingrels_recurse(&j.right, upper_nullingrels, next_oj, out);
                }
            }
        }
    }
}

/// PG `find_dependent_phvs` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// Returns `true` if any `PlaceHolderVar` (`Computed`) in `p` evaluates solely at base relid `varno`.
#[allow(dead_code)]
pub(crate) fn find_dependent_phvs(p: &Problem, varno: u32, baserels: Relids) -> bool {
    let target = Relids::one(varno);
    p.computed.iter().any(|c| c.within.and(baserels) == target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_sql::ir::{AccessNeeded, BoundMergeWhen, JoinItem, JoinKind, RangeEntry, TargetTable};
    use pgarbor_types::Datum;

    fn dummy_table() -> TargetTable {
        TargetTable {
            oid: 16384,
            namespace: 2200,
            schema: "public".into(),
            name: "t".into(),
            kind: RelKind::Table,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        }
    }

    fn base_merge(whens: Vec<BoundMergeWhen>) -> BoundMerge {
        BoundMerge {
            target: dummy_table(),
            target_rt: 1,
            range_table: vec![
                RangeEntry {
                    alias: "t".into(),
                    written_alias: false,
                    visible: true,
                    kind: RangeKind::Relation {
                        oid: 16384,
                        schema: "public".into(),
                        name: "t".into(),
                        rel_kind: RelKind::Table,
                        only: false,
                        pseudo: None,
                        sample: None,
                    },
                    columns: Vec::new(),
                    lateral: false,
                    access: AccessNeeded::default(),
                },
                RangeEntry {
                    alias: "s".into(),
                    written_alias: false,
                    visible: true,
                    kind: RangeKind::Values {
                        values: BoundValues {
                            rows: vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]],
                            types: vec![TypeId::INT4],
                        },
                    },
                    columns: Vec::new(),
                    lateral: false,
                    access: AccessNeeded::default(),
                },
            ],
            ctes: Vec::new(),
            source: FromItem::Range(2),
            join_condition: BoundExpr::bool_const(true),
            target_quals: Vec::new(),
            whens,
            returning: Vec::new(),
            action_rt: 3,
            old_rt: 4,
            new_rt: 5,
        }
    }

    #[test]
    fn transform_merge_to_join_ignores_do_nothing_and_adds_recheck_guard() {
        let do_nothing = BoundMergeWhen {
            match_kind: MergeMatchKind::NotMatchedBySource,
            condition: None,
            action: MergeActionKind::DoNothing,
        };
        let plan = transform_merge_to_join(&base_merge(vec![do_nothing]));
        assert_eq!(plan.join_type, crate::plan::JoinType::Inner);
        assert!(!plan.needs_recheck);
        assert!(plan.recheck_condition.is_none());

        let del = BoundMergeWhen {
            match_kind: MergeMatchKind::NotMatchedBySource,
            condition: None,
            action: MergeActionKind::Delete,
        };
        let plan = transform_merge_to_join(&base_merge(vec![del]));
        assert_eq!(plan.join_type, crate::plan::JoinType::Left);
        assert!(plan.source_nullable);
        assert!(!plan.target_nullable);
        assert!(plan.needs_recheck);
        assert!(matches!(plan.recheck_condition.as_ref().map(|e| &e.kind), Some(ExprKind::Bool(b)) if b.op == BoolOp::And));
    }

    #[test]
    fn get_nullingrels_and_lateral_outer_refs() {
        let join = FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Left,
            left: FromItem::Range(1),
            right: FromItem::Range(2),
            quals: Some(BoundExpr::column(1, 9, 1, TypeId::BOOL)),
            using: Vec::new(),
            using_alias: None,
            alias: None,
        }));
        let nulls = get_nullingrels(&[join.clone()]);
        assert_eq!(nulls.get(&1).copied(), Some(Relids::EMPTY));
        assert_eq!(nulls.get(&2).copied(), Some(Relids::one(1)));
        assert!(jointree_contains_lateral_outer_refs(&join, false, Relids::one(9)));
    }

    #[test]
    fn is_simple_values_requires_single_row_and_sole_rte() {
        let one = BoundValues {
            rows: vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]],
            types: vec![TypeId::INT4],
        };
        let two = BoundValues {
            rows: vec![
                vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)],
                vec![BoundExpr::constant(Datum::Int4(2), TypeId::INT4)],
            ],
            types: vec![TypeId::INT4],
        };
        let entry = RangeEntry {
            alias: "*VALUES*".into(),
            written_alias: false,
            visible: true,
            kind: RangeKind::Values { values: one.clone() },
            columns: Vec::new(),
            lateral: false,
            access: AccessNeeded::default(),
        };
        assert!(is_simple_values(&[entry.clone()], &one));
        assert!(!is_simple_values(&[entry.clone(), entry], &one));
        assert!(!is_simple_values_row(&two));
    }
}
