//! `enable_partitionwise_join`: a join of tables that are partitioned alike, on their partition keys, is done for each
//! set of matching partitions by itself and the results are appended (PG `try_partitionwise_join`).
//!
//! Every table of the FROM clause takes part: joins of some partitioned tables with other ones are planned as usual, and
//! so are joins of tables where a partition of one can have the keys of two partitions of another.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

thread_local! {
    /// Stack of `(level, member_rt_index) -> topmost parent filtered row count` frames active while
    /// `partitionwise::paths` plans each split child join, so `optimizer::indxpath::get_loop_count`
    /// costs parameterized inner scans with parent loop counts (matching PG 18.7).
    static PARENT_OUTER_ROWS: RefCell<Vec<HashMap<(u32, u32), f64>>> = const { RefCell::new(Vec::new()) };
}

struct ParentRowsGuard;

impl ParentRowsGuard {
    fn push(frame: HashMap<(u32, u32), f64>) -> Self {
        PARENT_OUTER_ROWS.with(|stack| stack.borrow_mut().push(frame));
        Self
    }
}

impl Drop for ParentRowsGuard {
    fn drop(&mut self) {
        PARENT_OUTER_ROWS.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Topmost parent filtered row count for child range entry `rt` at `level`, if currently planning
/// inside `partitionwise::paths`.
pub(crate) fn parent_outer_rows(level: u32, rt: u32) -> Option<f64> {
    PARENT_OUTER_ROWS.with(|stack| stack.borrow().last().and_then(|frame| frame.get(&(level, rt)).copied()))
}

#[cfg(test)]
pub(crate) fn push_parent_rows_for_test(frame: HashMap<(u32, u32), f64>) -> impl Drop {
    ParentRowsGuard::push(frame)
}

/// Sum of estimated rows over all live leaf partitions in `members`, matching PG's parent base rel
/// row count (`optimizer/allpaths.rs::add_member_rels`).
fn parent_member_rows(
    st: &PlannerState,
    base_scan: &LogicalScan,
    table: &TableRef,
    members: &[Member],
    fquals: &[&BoundExpr],
) -> Result<f64> {
    let snap = st.ctx.env.snapshot();
    let mut total = 0.0;
    for m in members {
        if snap.is_partitioned(m.table) {
            total += parent_member_rows(st, base_scan, table, &m.parts, fquals)?;
            continue;
        }
        let mut leaf_scan = inherit::member_scan(st, base_scan, table, m)?;
        for q in fquals {
            if let Some(moved) = translate(q, &[(base_scan.rt_index, &m.columns)])? {
                leaf_scan.quals.push(moved);
            }
        }
        if crate::planner::is_const_false(&leaf_scan.quals) && !leaf_scan.with_rowid {
            continue;
        }
        total += crate::relstats::clamp_rows(crate::cost::estimate_scan_rows(st, &leaf_scan)?);
    }
    Ok(total)
}

fn split_and_conjuncts<'a>(quals: &'a [BoundExpr], out: &mut Vec<&'a BoundExpr>) {
    for q in quals {
        if let ExprKind::Bool(b) = &q.kind {
            if b.op == BoolOp::And {
                split_and_conjuncts(&b.args, out);
                continue;
            }
        }
        out.push(q);
    }
}

fn collect_non_outer_conjuncts<'a>(lp: &'a LogicalPlan, under_outer: bool, out: &mut Vec<&'a BoundExpr>) {
    match &lp.node {
        LogicalNode::Filter(f) => {
            if !under_outer {
                split_and_conjuncts(&f.quals, out);
            }
            collect_non_outer_conjuncts(&f.input, under_outer, out);
        }
        LogicalNode::Join(j) => match j.join_type {
            JoinType::Inner | JoinType::Semi | JoinType::RightSemi => {
                if !under_outer {
                    split_and_conjuncts(&j.quals, out);
                }
                collect_non_outer_conjuncts(&j.left, under_outer, out);
                collect_non_outer_conjuncts(&j.right, under_outer, out);
            }
            JoinType::Left | JoinType::Anti => {
                collect_non_outer_conjuncts(&j.left, under_outer, out);
                collect_non_outer_conjuncts(&j.right, true, out);
            }
            JoinType::Right | JoinType::RightAnti => {
                collect_non_outer_conjuncts(&j.left, true, out);
                collect_non_outer_conjuncts(&j.right, under_outer, out);
            }
            JoinType::Full => {
                collect_non_outer_conjuncts(&j.left, true, out);
                collect_non_outer_conjuncts(&j.right, true, out);
            }
        },
        _ => {}
    }
}

fn same_eq_operands(lhs: &BoundExpr, rhs: &BoundExpr, q: &BoundExpr) -> bool {
    let ExprKind::Op(o) = &q.kind else { return false };
    let [a, b] = o.args.as_slice() else { return false };
    (same(bare(a), bare(lhs)) && same(bare(b), bare(rhs)))
        || (same(bare(a), bare(rhs)) && same(bare(b), bare(lhs)))
}

/// Derive equivalence-class implied single-table equality quals (e.g. `t2.a = t2.b` from
/// `t1.a = t2.a AND t1.a = t2.b`) for non-nullable parent tables so `parent_member_rows`
/// matches PG 18.7's parent base-rel row estimates.
fn implied_single_table_quals(st: &PlannerState, lp: &LogicalPlan, found: &[Table]) -> Vec<Vec<BoundExpr>> {
    let mut out = vec![Vec::new(); found.len()];
    let mut conjuncts = Vec::new();
    collect_non_outer_conjuncts(lp, false, &mut conjuncts);
    let mut classes: Vec<(Oid, Oid, Vec<BoundExpr>)> = Vec::new();
    let add_member = |members: &mut Vec<BoundExpr>, e: &BoundExpr| {
        if !members.iter().any(|m| same(bare(m), bare(e))) {
            members.push(e.clone());
        }
    };
    for q in conjuncts {
        if q.is_volatile_around_sublinks() || has_subquery(q) {
            continue;
        }
        let ExprKind::Op(o) = &q.kind else { continue };
        let [a, b] = o.args.as_slice() else { continue };
        if !crate::optimizer::equivclass::may_test_null(st.ctx.env, o) {
            continue;
        }
        let families = st.ctx.env.families_of(o.op.op, 403, 3);
        if families.is_empty() {
            continue;
        }
        let collation = clause_collation(st, found, o.op.collation, &o.args);
        for family in families {
            let hit_a = classes.iter().position(|(f, c, ms)| *f == family && *c == collation && ms.iter().any(|m| same(bare(m), bare(a))));
            let hit_b = classes.iter().position(|(f, c, ms)| *f == family && *c == collation && ms.iter().any(|m| same(bare(m), bare(b))));
            match (hit_a, hit_b) {
                (Some(ia), Some(ib)) if ia == ib => {}
                (Some(ia), Some(ib)) => {
                    let (keep, drop_idx) = if ia < ib { (ia, ib) } else { (ib, ia) };
                    let moved = classes.swap_remove(drop_idx).2;
                    let members = &mut classes[keep].2;
                    for m in &moved {
                        add_member(members, m);
                    }
                }
                (Some(ia), None) => add_member(&mut classes[ia].2, b),
                (None, Some(ib)) => add_member(&mut classes[ib].2, a),
                (None, None) => {
                    let mut members = Vec::with_capacity(2);
                    add_member(&mut members, a);
                    add_member(&mut members, b);
                    classes.push((family, collation, members));
                }
            }
        }
    }
    let eq_op = |family: Oid, left: Oid, right: Oid| -> Option<Oid> {
        st.ctx
            .env
            .family_operators(family)
            .into_iter()
            .find(|e| e.purpose == b's' && e.strategy == 3 && (e.lefttype, e.righttype) == (left, right))
            .map(|e| e.operator)
    };
    for (family, collation, members) in classes {
        if members.len() < 2 {
            continue;
        }
        let constant = members
            .iter()
            .find(|m| crate::pushdown::expr_relids(m).is_empty() && !m.is_volatile_around_sublinks());
        for (ti, t) in found.iter().enumerate() {
            if t.nullable {
                continue;
            }
            let rt = t.scan.rt_index;
            let single: Vec<&BoundExpr> = members
                .iter()
                .filter(|m| crate::pushdown::expr_relids(m).as_slice() == [rt])
                .collect();
            let push_pair = |out_t: &mut Vec<BoundExpr>, lhs: &BoundExpr, rhs: &BoundExpr| {
                let Some(op_oid) = eq_op(family, lhs.ty.oid, rhs.ty.oid) else { return };
                let Some(expr) = crate::optimizer::equivclass::operation(st.ctx.env, op_oid, collation, lhs.clone(), rhs.clone()) else {
                    return;
                };
                if !out_t.iter().any(|existing| same_eq_operands(lhs, rhs, existing)) {
                    out_t.push(expr);
                }
            };
            if let Some(c) = constant {
                for m in single {
                    push_pair(&mut out[ti], m, c);
                }
            } else if single.len() >= 2 {
                let first = single[0];
                for other in &single[1..] {
                    push_pair(&mut out[ti], first, other);
                }
            }
        }
    }
    out
}

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::Relation;
use pgarbor_types::{oids::DEFAULT_COLLATION, TypeEnv};
use pgarbor_catalog::partition::{keeps_byte_order, key_items, key_orders};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ColumnRef, ExprKind};
use pgarbor_types::TypeId;

use crate::append::{Input, Shape};
use crate::context::PlannerState;
use crate::wanted::Equal as Equivalence;
use crate::inherit::{self, Member, Translation};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::partition_agg::PartNode;
use crate::partprune::{PartitionBounds, Side};
use crate::paths::{Goal, Path, Rel};
use crate::placeholder::Computed;
use crate::plan::{JoinType, NodeKind, OutCol, ProjectNode, SortKeySpec, TableRef};

/// The access methods (btree, hash) whose operators say two keys are equal, with the strategy that does.
const EQUALITIES: [(u32, i16); 2] = [(403, 3), (405, 1)];

/// A partitioned table of the FROM clause.
struct Table<'p> {
    scan: &'p LogicalScan,
    table: &'p TableRef,
    /// The partition key, in terms of the table's range entry.
    keys: Vec<BoundExpr>,
    bounds: Rc<PartitionBounds>,
    /// `partcollation` of each key.
    collations: Vec<Oid>,
    /// An outer join or antijoin can lack a row of this table.
    nullable: bool,
}

/// The scans of a join tree, or `false` if it has other parts.
fn tables<'p>(
    lp: &'p LogicalPlan,
    level: u32,
    nullable: bool,
    pending: &[&'p BoundExpr],
    out: &mut Vec<(&'p LogicalScan, &'p TableRef, bool, Vec<&'p BoundExpr>)>,
) -> bool {
    if lp.level != level {
        return false;
    }
    match &lp.node {
        LogicalNode::Join(j) => {
            let (left, right) = match j.join_type {
                JoinType::Inner | JoinType::Semi | JoinType::RightSemi => (false, false),
                JoinType::Left | JoinType::Anti => (false, true),
                JoinType::Right | JoinType::RightAnti => (true, false),
                JoinType::Full => (true, true),
            };
            if j.quals.iter().any(has_subquery) {
                return false;
            }
            let start = out.len();
            if !tables(&j.left, level, nullable || left, &[], out) {
                return false;
            }
            let mid = out.len();
            if !tables(&j.right, level, nullable || right, &[], out) {
                return false;
            }
            let (left_restricts, right_restricts) = match j.join_type {
                JoinType::Inner | JoinType::Semi | JoinType::RightSemi => (true, true),
                JoinType::Left | JoinType::Anti => (false, true),
                JoinType::Right | JoinType::RightAnti => (true, false),
                JoinType::Full => (false, false),
            };
            // Single-relation join quals on an inner join or the nullable side of an outer join
            // constrain that side before joining (e.g. detecting a dummy side before splitting).
            for q in &j.quals {
                let relids = crate::pushdown::expr_relids(q);
                if let [only] = relids.as_slice() {
                    if left_restricts
                        && let Some(entry) = out[start..mid].iter_mut().find(|(s, _, _, _)| s.rt_index == *only)
                    {
                        entry.3.push(q);
                    } else if right_restricts
                        && let Some(entry) = out[mid..].iter_mut().find(|(s, _, _, _)| s.rt_index == *only)
                    {
                        entry.3.push(q);
                    }
                }
            }
            true
        }
        LogicalNode::Filter(f) => {
            if f.quals.iter().any(has_subquery) || crate::planner::is_const_false(&f.quals) {
                return false;
            }
            let mut next = pending.to_vec();
            next.extend(&f.quals);
            tables(&f.input, level, nullable, &next, out)
        }
        LogicalNode::Scan(scan) => match &scan.source {
            ScanSource::Table { table, is_virtual: false }
                if !scan.with_rowid && scan.system.is_empty() && scan.policies.is_empty() && !scan.quals.iter().any(has_subquery) =>
            {
                let quals = pending
                    .iter()
                    .copied()
                    .filter(|q| crate::pushdown::expr_relids(q).iter().all(|r| *r == scan.rt_index))
                    .collect();
                out.push((scan, table, nullable, quals));
                true
            }
            ScanSource::Sample { table, sample }
                if !scan.with_rowid
                    && scan.system.is_empty()
                    && scan.policies.is_empty()
                    && !scan.quals.iter().any(has_subquery)
                    && !sample.exprs().any(has_subquery) =>
            {
                let quals = pending
                    .iter()
                    .copied()
                    .filter(|q| crate::pushdown::expr_relids(q).iter().all(|r| *r == scan.rt_index))
                    .collect();
                out.push((scan, table, nullable, quals));
                true
            }
            _ => false,
        },
        _ => false,
    }
}

fn has_subquery(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
}

/// `e` without casts that leave the value as it is.
fn bare(mut e: &BoundExpr) -> &BoundExpr {
    loop {
        e = match &e.kind {
            ExprKind::Cast(cast) if cast.plan.is_noop() => &cast.arg,
            // The comparison's collation is checked against the key's apart.
            ExprKind::Collate(c) => &c.arg,
            _ => return e,
        };
    }
}

/// Which keys of which tables are known to be equal: for each key position, a set number by table.
#[derive(Clone)]
struct Equal(Vec<Vec<usize>>);

impl Equal {
    fn join(&mut self, key: usize, a: usize, b: usize) {
        if let Some(sets) = self.0.get_mut(key) {
            let (from, to) = (sets[a], sets[b]);
            sets.iter_mut().filter(|s| **s == from).for_each(|s| *s = to);
        }
    }

    fn all(&self, of: &[usize]) -> bool {
        self.0.iter().all(|sets| of.windows(2).all(|w| sets[w[0]] == sets[w[1]]))
    }
}

/// The collation a comparison of `args` uses, `own` being that of its operator: else that of a `COLLATE` written in
/// them, or else that of their columns. 0 is the default one.
fn clause_collation(st: &PlannerState, tables: &[Table], own: Oid, args: &[BoundExpr]) -> Oid {
    if own != 0 {
        return own;
    }
    if let Some(written) = args.iter().find_map(|a| a.explicit_result_collation()) {
        return written;
    }
    let mut found = 0;
    for arg in args {
        arg.walk(&mut |e| {
            if let ExprKind::Column(c) = &e.kind {
                let rel = tables.iter().find(|t| c.levels_up == 0 && t.scan.rt_index == c.rt_index);
                let rel = rel.and_then(|t| st.ctx.env.snapshot().relation(t.table.oid));
                if let Some(column) = rel.and_then(|rel| rel.column(c.attnum)).filter(|_| found == 0) {
                    found = column.collation;
                }
            }
            true
        });
    }
    found
}

/// The key position and table of which `e` is the value. The column that `FULL JOIN ... USING` makes of the keys of its
/// sides is a key as well, also when a side is such a column itself.
fn key_of(tables: &[Table], e: &BoundExpr) -> Option<(usize, usize)> {
    let e = bare(e);
    match &e.kind {
        ExprKind::Coalesce(args) => {
            let mut found = args.iter().map(|a| key_of(tables, a));
            let first = found.next().flatten()?;
            found.all(|other| other.is_some_and(|(i, _)| i == first.0)).then_some(first)
        }
        _ => tables.iter().enumerate().find_map(|(t, table)| Some((table.keys.iter().position(|k| same(bare(k), e))?, t))),
    }
}

/// The pairs of (key position, table, table) that the conjuncts of `quals` say are equal.
fn equalities(st: &PlannerState, tables: &[Table], quals: &[BoundExpr], out: &mut Vec<(usize, usize, usize)>) {
    for q in quals {
        if let ExprKind::Bool(b) = &q.kind {
            if b.op == pgarbor_sql::ir::BoolOp::And {
                equalities(st, tables, &b.args, out);
            }
            continue;
        }
        let ExprKind::Op(o) = &q.kind else { continue };
        let [a, b] = o.args.as_slice() else { continue };
        if !EQUALITIES.iter().any(|(am, strategy)| !st.ctx.env.families_of(o.op.op, *am, *strategy).is_empty()) {
            continue;
        }
        if let (Some((i, a)), Some((j, b))) = (key_of(tables, a), key_of(tables, b)) {
            // PG `have_partkey_equi_join`: the clause's collation is the key's `partcollation`, and its operator
            // belongs to the key's operator family. Rows the clause calls equal then share a partition.
            let families: Vec<Oid> = EQUALITIES.iter().flat_map(|(am, s)| st.ctx.env.families_of(o.op.op, *am, *s)).collect();
            let collation = clause_collation(st, tables, o.op.collation, &o.args);
            let agrees = |t: usize| {
                let Some(rel) = tables.get(t).and_then(|table| st.ctx.env.snapshot().relation(table.table.oid)) else {
                    return false;
                };
                // A table of an older build, placed in byte order under an ICU collation (`placed_by_collation`),
                // does not keep a row where the bounds of another table with its key would.
                let placed = key_orders(st.ctx.env, rel);
                key_items(st.ctx.env, rel).get(i).zip(placed.get(i)).is_some_and(|(item, placed)| {
                    let placed = placed.collation;
                    item.collation == placed
                        && crate::prune::same_collation(item, collation)
                        && index_am::opclass_family(st.ctx.env, item.opclass).is_some_and(|f| families.contains(&f))
                })
            };
            if i == j && a != b && agrees(a) && agrees(b) {
                out.push((i, a, b));
            }
        }
    }
}

pub(crate) fn same(a: &BoundExpr, b: &BoundExpr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Column(a), ExprKind::Column(b)) => a.levels_up == b.levels_up && a.rt_index == b.rt_index && a.attnum == b.attnum,
        _ => a == b,
    }
}

/// Whether the conditions of the tree keep every row with the rows of its own partition. Gives the tables of the
/// subtree; `equal` collects what is known about their keys. The sides of an outer join must each be tied together by
/// their own conditions, and its condition ties one side to the other.
fn tied(st: &PlannerState, lp: &LogicalPlan, tables: &[Table], equal: &mut Equal) -> Option<Vec<usize>> {
    let mut pairs = Vec::new();
    match &lp.node {
        LogicalNode::Join(j) => {
            let left = tied(st, &j.left, tables, equal)?;
            let right = tied(st, &j.right, tables, equal)?;
            equalities(st, tables, &j.quals, &mut pairs);
            let inner = j.join_type == JoinType::Inner;
            if !inner {
                if !equal.all(&left) || !equal.all(&right) {
                    return None;
                }
                pairs.retain(|(_, a, b)| (left.contains(a) && right.contains(b)) || (left.contains(b) && right.contains(a)));
            }
            pairs.into_iter().for_each(|(k, a, b)| equal.join(k, a, b));
            let all: Vec<usize> = left.into_iter().chain(right).collect();
            (inner || equal.all(&all)).then_some(all)
        }
        LogicalNode::Filter(f) => {
            let all = tied(st, &f.input, tables, equal)?;
            equalities(st, tables, &f.quals, &mut pairs);
            pairs.into_iter().for_each(|(k, a, b)| equal.join(k, a, b));
            Some(all)
        }
        LogicalNode::Scan(scan) => Some(vec![tables.iter().position(|t| t.scan.rt_index == scan.rt_index)?]),
        _ => None,
    }
}

/// The partitions that are joined, or `None` if the tables do not divide the keys in a way that lets their partitions be
/// joined by pairs: the place of each table's partition in each pair.
fn groups(st: &PlannerState, lp: &LogicalPlan, tables: &[Table], members: &[Vec<Member>]) -> Result<Option<Vec<Vec<Option<usize>>>>> {
    let Some(first) = tables.first().map(|t| &*t.bounds) else { return Ok(None) };
    if tables.iter().all(|t| first.same_as(&t.bounds)) {
        return Ok(Some((0..first.parts.len()).map(|place| vec![Some(place); tables.len()]).collect()));
    }
    if !tables.iter().all(|t| first.mergeable(&t.bounds)) {
        return Ok(None);
    }
    match side(st, lp, tables, members)? {
        Some(side) => Ok(Some(side.groups(st.ctx.env, first)?)),
        None => Ok(None),
    }
}

/// The join tree `lp` as a side of a join, divided into partitions.
fn side(st: &PlannerState, lp: &LogicalPlan, tables: &[Table], members: &[Vec<Member>]) -> Result<Option<Side>> {
    pgarbor_common::stack::check()?;
    Ok(match &lp.node {
        LogicalNode::Join(j) => {
            let (keep_left, keep_right) = match j.join_type {
                JoinType::Inner | JoinType::Semi | JoinType::RightSemi => (false, false),
                JoinType::Left | JoinType::Anti => (true, false),
                JoinType::Right | JoinType::RightAnti => (false, true),
                JoinType::Full => (true, true),
            };
            let (Some(left), Some(right)) = (side(st, &j.left, tables, members)?, side(st, &j.right, tables, members)?) else {
                return Ok(None);
            };
            match tables.first() {
                Some(t) => t.bounds.merge_sides(st.ctx.env, left, right, keep_left, keep_right)?,
                None => None,
            }
        }
        LogicalNode::Filter(f) => side(st, &f.input, tables, members)?,
        LogicalNode::Scan(scan) => {
            let Some(at) = tables.iter().position(|t| t.scan.rt_index == scan.rt_index) else { return Ok(None) };
            let (Some(t), Some(of)) = (tables.get(at), members.get(at)) else { return Ok(None) };
            let live: Vec<usize> = of.iter().map(|m| m.place).collect();
            Some(t.bounds.side(at, tables.len(), &live))
        }
        _ => None,
    })
}

/// `e` in terms of the members. `None` if it needs more of a table than its columns.
fn translate(e: &BoundExpr, to: &[(u32, &Translation)]) -> Result<Option<BoundExpr>> {
    let whole = e.any(&mut |x| {
        matches!(&x.kind, ExprKind::Column(ColumnRef { levels_up: 0, rt_index, attnum, .. }) if *attnum <= 0 && to.iter().any(|(rt, _)| rt == rt_index))
    });
    if whole {
        return Ok(None);
    }
    let mut e = e.clone();
    for (_, columns) in to {
        e = columns.apply(e)?;
    }
    Ok(Some(e))
}

fn translate_all(exprs: &mut [BoundExpr], to: &[(u32, &Translation)]) -> Result<bool> {
    for e in exprs {
        match translate(e, to)? {
            Some(new) => *e = new,
            None => return Ok(false),
        }
    }
    Ok(true)
}

/// Make `lp` a join of the members, one for each table. `false` if it cannot be done.
fn restate(st: &PlannerState, lp: &mut LogicalPlan, parts: &[(&Table, &Member)], to: &[(u32, &Translation)]) -> Result<bool> {
    if !translate_all(&mut lp.vars, to)? {
        return Ok(false);
    }
    for rt in &mut lp.rels {
        if let Some((_, m)) = parts.iter().find(|(t, _)| t.scan.rt_index == *rt) {
            *rt = m.rt;
        } else if let Some((_, columns)) = to.iter().find(|(from, _)| from == rt) {
            *rt = columns.entry();
        }
    }
    lp.rels.sort_unstable();
    Ok(match &mut lp.node {
        LogicalNode::Join(j) => {
            for column in j.above.iter_mut().flatten() {
                let Some(moved) = translate(&BoundExpr::column(0, column.0, column.1, TypeId::of(0)), to)? else {
                    return Ok(false);
                };
                if let ExprKind::Column(c) = moved.kind {
                    *column = (c.rt_index, c.attnum);
                }
            }
            translate_all(&mut j.quals, to)? && restate(st, &mut j.left, parts, to)? && restate(st, &mut j.right, parts, to)?
        }
        LogicalNode::Filter(f) => translate_all(&mut f.quals, to)? && restate(st, &mut f.input, parts, to)?,
        LogicalNode::Scan(scan) => {
            let Some((t, m)) = parts.iter().find(|(t, _)| t.scan.rt_index == scan.rt_index) else {
                return Err(PgError::internal("a partitioned table without a partition"));
            };
            **scan = inherit::member_scan(st, scan, t.table, m)?;
            if let ScanSource::Sample { sample, .. } = &mut scan.source {
                for e in sample.exprs_mut() {
                    match translate(e, to)? {
                        Some(new) => *e = new,
                        None => return Ok(false),
                    }
                }
            }
            // A condition can read a value of a merged sub-query that is computed there.
            translate_all(&mut scan.quals, to)?
        }
        _ => false,
    })
}

/// A range entry of its own for each of the values `named` in one part of the join.
fn named_in_part(st: &mut PlannerState, level: u32, named: &[(u32, Rc<Computed>)]) -> Result<Vec<(u32, u32, Translation)>> {
    let Some(names) = st.range_names.get_mut(level as usize) else { return Err(PgError::internal("a query level without names")) };
    let mut out = Vec::with_capacity(named.len());
    for (rt, computed) in named {
        let name = (*rt as usize).checked_sub(1).and_then(|i| names.get(i)).cloned().unwrap_or_default();
        names.push(name);
        let last = computed.exprs.iter().map(|(attnum, _)| *attnum).max().unwrap_or(0);
        let own = names.len() as u32;
        out.push((*rt, own, Translation::renamed(*rt, own, last)));
    }
    Ok(out)
}

/// The ways to get the rows of `lp` partition by partition, if that can be done.
pub(crate) fn paths(st: &mut PlannerState, lp: &LogicalPlan, goal: &Goal) -> Result<Option<Rel>> {
    if !st.ctx.options.enable_partitionwise_join || !matches!(lp.node, LogicalNode::Join(_) | LogicalNode::Filter(_)) {
        return Ok(None);
    }
    pgarbor_common::stack::check()?;
    // The values of merged sub-queries that these rows have. A whole row is not told apart by partition.
    let named: Vec<(u32, Rc<Computed>)> = lp.rels.iter().filter_map(|rt| Some((*rt, st.computed.get(&(lp.level, *rt))?.clone()))).collect();
    if named.iter().any(|(_, c)| c.exprs.iter().any(|(attnum, _)| *attnum <= 0)) {
        return Ok(None);
    }
    let (mut vars, mut out) = (lp.vars.clone(), lp.out.clone());
    for (rt, c) in &named {
        for (attnum, e) in &c.exprs {
            vars.push(BoundExpr::column(0, *rt, *attnum, e.ty).collated(e.collation));
            out.push(OutCol { name: "?column?".into(), ty: e.ty });
        }
    }
    let mut scans = Vec::new();
    if !tables(lp, lp.level, false, &[], &mut scans) || scans.len() < 2 {
        return Ok(None);
    }
    let snap = st.ctx.env.snapshot().clone();
    let mut found: Vec<Table> = Vec::with_capacity(scans.len());
    let mut filter_quals: Vec<Vec<&BoundExpr>> = Vec::with_capacity(scans.len());
    for (scan, table, nullable, fquals) in scans {
        if !st.is_inherit_scan(lp.level, scan.rt_index) || !snap.is_partitioned(table.oid) {
            return Ok(None);
        }
        let Some(rel) = snap.relation(table.oid) else { return Ok(None) };
        let Some(key) = &rel.partition_key else { return Ok(None) };
        if keeps_byte_order(st.ctx.env, rel) {
            return Ok(None);
        }
        let bounds = st.partition_bounds(rel)?;
        let mut exprs = key.exprs.iter();
        let mut keys = Vec::with_capacity(key.columns.len());
        for attnum in &key.columns {
            let expr = match *attnum {
                0 => match exprs.next() {
                    Some(stored) => crate::bitmap::key_expr(st, stored, table.oid, scan.rt_index)?,
                    None => None,
                },
                a => {
                    let ty = rel.columns.iter().find(|c| c.attnum == a).map(|c| c.type_id);
                    ty.map(|ty| BoundExpr::column(0, scan.rt_index, a, ty))
                }
            };
            let Some(expr) = expr else { return Ok(None) };
            keys.push(expr);
        }
        let collations = key_items(st.ctx.env, rel).iter().map(|item| item.collation).collect();
        found.push(Table { scan, table, keys, bounds, collations, nullable });
        filter_quals.push(fquals);
    }
    let Some(width) = found.first().map(|t| t.keys.len()) else { return Ok(None) };
    let mut equal = Equal(vec![(0..found.len()).collect(); width]);
    if !tied(st, lp, &found, &mut equal).is_some_and(|all| equal.all(&all)) {
        return Ok(None);
    }
    // The members become range entries of the level of `lp`.
    let level = std::mem::replace(&mut st.cur_level, lp.level);
    let mut members: Vec<Vec<Member>> = Vec::with_capacity(found.len());
    for (t, fquals) in found.iter().zip(&filter_quals) {
        if !fquals.is_empty() {
            let mut probe = t.scan.clone();
            probe.quals.extend(fquals.iter().map(|q| (*q).clone()));
            let pruned = inherit::members(st, &probe, t.table)?;
            if pruned.is_empty() {
                st.cur_level = level;
                return Ok(None);
            }
            if !t.nullable {
                members.push(pruned);
                continue;
            }
        }
        members.push(inherit::members(st, t.scan, t.table)?);
    }
    st.cur_level = level;
    let Some(groups) = groups(st, lp, &found, &members)? else { return Ok(None) };
    let mut joins = Vec::with_capacity(groups.len());
    'groups: for group in groups {
        let mut parts = Vec::with_capacity(found.len());
        let mut lacking = false;
        for ((t, of), place) in found.iter().zip(&members).zip(group) {
            match of.iter().find(|m| Some(m.place) == place) {
                Some(m) => parts.push((t, m)),
                // A table without which there is no row.
                None if !t.nullable => continue 'groups,
                None => lacking = true,
            }
        }
        // An outer join with a side that has no partition here is not split.
        if lacking {
            return Ok(None);
        }
        joins.push(parts);
    }
    if joins.is_empty() {
        return Ok(None);
    }
    let implied = implied_single_table_quals(st, lp, &found);
    let mut parent_rows: Vec<f64> = Vec::with_capacity(found.len());
    for (((t, of), fquals), imp) in found.iter().zip(&members).zip(&filter_quals).zip(&implied) {
        let rows = match parent_outer_rows(lp.level, t.scan.rt_index) {
            Some(existing) => existing,
            None => {
                let mut combined: Vec<&BoundExpr> = fquals.clone();
                for q in imp {
                    let dup = match &q.kind {
                        ExprKind::Op(o) => matches!(o.args.as_slice(), [lhs, rhs] if combined.iter().any(|e| same_eq_operands(lhs, rhs, e))),
                        _ => false,
                    };
                    if !dup {
                        combined.push(q);
                    }
                }
                parent_member_rows(st, t.scan, t.table, of, &combined)?.max(1.0)
            }
        };
        parent_rows.push(rows);
    }
    let mut inputs = Vec::with_capacity(joins.len());
    // Set when a nested join was split again: its parts became children of this one, so the rows of a top-level
    // partition no longer share a child and no grouping by its key is done part by part.
    let mut flattened = false;
    let equal = Rc::new(Equivalence::in_rows_of(lp));
    for parts in joins {
        let mut to: Vec<(u32, &Translation)> = parts.iter().map(|(t, m)| (t.scan.rt_index, &m.columns)).collect();
        let own = named_in_part(st, lp.level, &named)?;
        to.extend(own.iter().map(|(rt, _, columns)| (*rt, columns)));
        for ((_, computed), (_, rt, _)) in named.iter().zip(&own) {
            let mut exprs = computed.exprs.clone();
            for (_, e) in &mut exprs {
                match translate(e, &to)? {
                    Some(new) => *e = new,
                    None => return Ok(None),
                }
            }
            let member = |m: &u32| parts.iter().find(|(t, _)| t.scan.rt_index == *m).map_or(*m, |(_, of)| of.rt);
            let members = computed.members.iter().map(member).collect();
            st.computed.insert((lp.level, *rt), Rc::new(Computed { exprs, members }));
        }
        let mut one = lp.clone();
        one.vars.clone_from(&vars);
        if !restate(st, &mut one, &parts, &to)? {
            return Ok(None);
        }
        for (_, m) in &parts {
            if snap.is_partitioned(m.table) {
                st.note_inherit_scan(lp.level, m.rt);
            }
        }
        // The order that is wanted of all rows, in the terms of this part.
        let mut order = Vec::with_capacity(goal.order.len());
        for key in &goal.order {
            match translate(&key.expr, &to)? {
                Some(expr) => order.push(SortKeySpec { expr, ..key.clone() }),
                None => break,
            }
        }
        let keys = goal.order[..order.len()].to_vec();
        let wanted = Goal { order: order.clone(), any_sequence: goal.any_sequence, fraction: goal.fraction, ..Goal::default() };
        let mut frame: HashMap<(u32, u32), f64> = PARENT_OUTER_ROWS
            .with(|stack| stack.borrow().last().cloned().unwrap_or_default());
        for ((_, m), &rows) in parts.iter().zip(&parent_rows) {
            frame.insert((lp.level, m.rt), rows);
        }
        let rel = {
            let _guard = ParentRowsGuard::push(frame);
            crate::upper::paths(st, &one, wanted)?
        };
        let columns = Rc::new((one.vars.clone(), vars.clone(), out.clone()));
        // Each way to get the rows of this part, with the columns in the order of the whole.
        let mut of_part = Rel::new(goal.first_rows(), Rc::clone(&equal));
        for path in &rel.paths {
            let length = if goal.any_sequence {
                0
            } else {
                rel.equal.leading(&path.order, &order)
            };
            let in_whole = if goal.any_sequence {
                rel.equal.leading_in_any_sequence(&path.order, &order).into_iter().filter_map(|i| keys.get(i).cloned()).collect()
            } else {
                keys.iter().take(length).cloned().collect()
            };
            // A join of partitions that are partitioned in turn was split again: its parts are parts of this one.
            let made = if path.parts.is_empty() {
                of_columns(st, path, &columns)
            } else {
                flattened = true;
                let parts = path.parts.iter().map(|p| Rc::new(of_columns(st, p, &columns))).collect();
                Path { parts, prune: path.prune.clone(), ..of_columns(st, path, &columns) }
            };
            of_part.add(Path { order: in_whole, ..made });
        }
        inputs.push(Input { rel: of_part, keys });
    }
    // Whose key all rows of a part have in its partition: a grouping by it can be done part by part when the
    // grouping collation agrees with the partition key collation (checked by `partition_agg::covers`).
    // PG 18.7 `relnode.c::set_joinrel_partition_key_exprs`: for FULL JOIN both sides are nullable, so all
    // partition key exprs (including COALESCE) go into `nullable_partexprs`, leaving `partexprs` empty.
    // `group_by_has_partkey` only inspects `partexprs`, so FULL JOIN grouping uses partial partitionwise
    // aggregation (`Group -> Merge Append -> [Group -> Sort -> Merge Full Join]`) instead of full.
    for t in &found {
        let relation = snap.relation(t.table.oid);
        let Some(key) = relation.and_then(|r| r.partition_key.as_ref()) else { continue };
        let by_key = !t.nullable
            && !flattened
            && key.columns.iter().all(|a| *a > 0)
            && relation.is_some_and(|rel| !keeps_byte_order(st.ctx.env, rel));
        let keys = by_key.then(|| {
            t.keys.iter().zip(&t.collations).map(|(k, &coll)| k.clone().collated(coll)).collect()
        });
        st.partitioned_scans.insert((lp.level, t.scan.rt_index), PartNode::join(keys));
    }
    let rels: Vec<u32> = found.iter().map(|t| t.scan.rt_index).collect();
    let shape = Shape { vars: vars.clone(), out: out.clone(), rels: rels.clone(), ..Shape::default() };
    let mut rel = crate::append::paths(st, &inputs, goal, shape)?.with_equal(Rc::clone(&equal));
    if goal.first_rows() {
        let frac_shape = Rc::new(Shape { vars, out, rels, ..Shape::default() });
        let frac_inputs: Vec<Rc<Path>> = inputs
            .iter()
            .map(|i| i.rel.cheapest_part(goal.fraction).cloned())
            .collect::<Result<_>>()?;
        rel.add(crate::append::append(st, frac_inputs, Vec::new(), &frac_shape));
        // Fractional Merge Append for each order found in inputs (PG `get_cheapest_fractional_path`).
        let common = inputs.iter().map(|i| i.keys.len()).min().unwrap_or(0).min(goal.order.len());
        let mut orders: Vec<Vec<SortKeySpec>> = Vec::new();
        for input in &inputs {
            for path in &input.rel.paths {
                let keys = &input.keys[..common];
                let mut order = goal.order[..common].to_vec();
                order.truncate(input.rel.equal.leading(&path.order, keys));
                if goal.any_sequence {
                    order = input
                        .rel
                        .equal
                        .leading_in_any_sequence(&path.order, keys)
                        .into_iter()
                        .filter_map(|i| goal.order.get(i).cloned())
                        .collect();
                }
                if !order.is_empty() && !orders.contains(&order) {
                    orders.push(order);
                }
            }
        }
        for order in orders {
            let kept = goal.kept.filter(|_| !goal.any_sequence && order == goal.order);
            let mut sorted = Vec::with_capacity(inputs.len());
            for Input { rel: in_rel, keys } in &inputs {
                let own: Vec<SortKeySpec> = order
                    .iter()
                    .filter_map(|o| goal.order.iter().position(|k| k == o).and_then(|i| keys.get(i)).cloned())
                    .filter(|k| !in_rel.equal.redundant(&k.expr, &[]))
                    .collect();
                let cheapest = in_rel.cheapest()?;
                let eff_frac = if goal.fraction >= 1.0 && cheapest.rows > 0.0 {
                    goal.fraction / cheapest.rows
                } else {
                    goal.fraction
                };
                let mut best: Option<Rc<Path>> = None;
                for path in in_rel.paths.iter().filter(|p| in_rel.equal.presorted(&p.order, &own) == own.len()) {
                    let is_better = best.as_ref().is_none_or(|b| match path.disabled.cmp(&b.disabled) {
                        std::cmp::Ordering::Equal if eff_frac > 0.0 && eff_frac < 1.0 => {
                            path.cost.part(eff_frac).total_cmp(&b.cost.part(eff_frac)).is_lt()
                        }
                        std::cmp::Ordering::Equal => path
                            .cost
                            .total
                            .total_cmp(&b.cost.total)
                            .then_with(|| path.cost.startup.total_cmp(&b.cost.startup))
                            .is_lt(),
                        ord => ord.is_lt(),
                    });
                    if is_better {
                        best = Some(Rc::clone(path));
                    }
                }
                sorted.push(match best {
                    Some(path) => path,
                    None => Rc::new(crate::paths::sort(st, cheapest, own, 0, 1.0, kept)),
                });
            }
            rel.add(crate::append::append(st, sorted, order, &frac_shape));
        }
    }
    Ok(Some(rel))
}

/// The columns of a part and of the whole, which are the same rows.
type Columns = (Vec<BoundExpr>, Vec<BoundExpr>, Vec<OutCol>);

/// `path` with its columns in the order of the whole: a join has them in the order it pleases.
fn of_columns(st: &PlannerState, path: &Path, columns: &Rc<Columns>) -> Path {
    let columns = Rc::clone(columns);
    path.above(st, path.cost, move |st, node| {
        let (of_part, of_whole, out) = &*columns;
        let est = node.est;
        let mut part = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, of_part.clone()))), out.clone());
        part.vars.clone_from(of_whole);
        part.est = est;
        Ok(part)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logical::{LogicalJoin, ScanSource};
    use pgarbor_types::TypeId;

    fn dummy_scan(rt: u32) -> LogicalPlan {
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Table {
                    table: TableRef {
                        oid: rt,
                        schema: "public".into(),
                        name: format!("t{rt}"),
                        alias: format!("t{rt}"),
                        ncols: 1,
                        col_types: vec![TypeId::INT4],
                        check_as: None,
                        select_cols: Vec::new(),
                        select_acl: None,
                    },
                    is_virtual: false,
                },
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![rt],
            level: 0,
        }
    }

    fn eq_const(rt: u32, val: i32) -> BoundExpr {
        use pgarbor_sql::ir::{OpExpr, OpRef};
        use pgarbor_types::catalog_data::Volatility;
        BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 },
                args: vec![BoundExpr::column(0, rt, 1, TypeId::INT4), BoundExpr::constant(pgarbor_types::Datum::Int4(val), TypeId::INT4)],
            })),
            TypeId::BOOL,
        )
    }

    #[test]
    fn tables_collects_single_rel_quals_for_semi_and_right_semi() {
        for join_type in [JoinType::Semi, JoinType::RightSemi, JoinType::Full] {
            let lp = LogicalPlan {
                node: LogicalNode::Join(Box::new(LogicalJoin {
                    join_type,
                    left: dummy_scan(1),
                    right: dummy_scan(2),
                    quals: vec![eq_const(1, 7), eq_const(2, 9)],
                    lateral: false,
                    above: None,
                    from_list: None,
                })),
                vars: Vec::new(),
                out: Vec::new(),
                rels: vec![1, 2],
                level: 0,
            };
            let mut found = Vec::new();
            assert!(tables(&lp, 0, false, &[], &mut found));
            assert_eq!(found.len(), 2);
            let expected = if join_type == JoinType::Full { 0 } else { 1 };
            assert_eq!(found[0].3.len(), expected, "join_type={join_type:?} left");
            assert_eq!(found[1].3.len(), expected, "join_type={join_type:?} right");
        }
    }

    #[test]
    fn tables_accepts_sample_scan_without_subquery() {
        use pgarbor_sql::ir::{SampleMethod, TableSample};
        let sample = TableSample {
            method: SampleMethod::System,
            percent: BoundExpr::column(0, 1, 1, TypeId::INT4),
            repeatable: Some(BoundExpr::column(0, 1, 2, TypeId::INT4)),
        };
        let mut right = dummy_scan(2);
        let table = match &mut right.node {
            LogicalNode::Scan(s) => {
                let ScanSource::Table { table, .. } = s.source.clone() else { unreachable!() };
                s.source = ScanSource::Sample { table: table.clone(), sample: Box::new(sample) };
                table
            }
            _ => unreachable!(),
        };
        let _ = table;
        let lp = LogicalPlan {
            node: LogicalNode::Join(Box::new(LogicalJoin {
                join_type: JoinType::Inner,
                left: dummy_scan(1),
                right,
                quals: vec![eq_const(2, 7)],
                lateral: true,
                above: None,
                from_list: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        };
        let mut found = Vec::new();
        assert!(tables(&lp, 0, false, &[], &mut found));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn full_join_group_by_emits_partial_partitionwise_group() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{
            ColumnSpec, CreateTableExtra, CreateTableSpec, IndexKeySpec, IndexSpec,
            PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec,
        };
        use pgarbor_catalog::model::common::StoredExpr;
        use pgarbor_catalog::model::index::IndexMethod;
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::partition::{BoundPositions, PartitionBound, RangeValue};
        use pgarbor_catalog::testing;

        let (mut kv, env) = testing::bootstrapped()?;
        let make_part = |kv: &mut _, env: &pgarbor_catalog::CatalogEnv, name: &str, key_spec: PartitionKeySpec, cols: Vec<ColumnSpec>, ranges: &[(&str, &str, &str, f32)], idx_col: Option<&str>, idx_expr: Option<&str>| -> Result<pgarbor_catalog::CatalogEnv> {
            let (_, env) = testing::run(kv, env, |t| {
                t.create_table(&CreateTableSpec {
                    namespace: 2200,
                    name: name.into(),
                    owner: 10,
                    kind: RelKind::PartitionedTable,
                    persistence: Persistence::Permanent,
                    columns: cols.clone(),
                    constraints: Vec::new(),
                    options: Vec::new(),
                    if_not_exists: false,
                    inherits: Vec::new(),
                    extra: CreateTableExtra { partition_key: Some(key_spec), ..CreateTableExtra::default() },
                })
                .map(|_| ())
            })?;
            let parent_oid = env.snapshot().user_relations().find(|r| r.name == name).expect("parent").oid;
            let (_, env) = testing::run(kv, &env, |t| {
                for (pname, lo, hi, rows) in ranges {
                    let created = t.create_table(&CreateTableSpec {
                        namespace: 2200,
                        name: (*pname).into(),
                        owner: 10,
                        kind: RelKind::Table,
                        persistence: Persistence::Permanent,
                        columns: cols.clone(),
                        constraints: Vec::new(),
                        options: Vec::new(),
                        if_not_exists: false,
                        inherits: Vec::new(),
                        extra: CreateTableExtra {
                            partition_of: Some(PartitionOfSpec {
                                parent: parent_oid,
                                bound: PartitionBound::Range {
                                    lower: vec![RangeValue::Value((*lo).into())],
                                    upper: vec![RangeValue::Value((*hi).into())],
                                },
                                positions: BoundPositions::default(),
                            }),
                            ..CreateTableExtra::default()
                        },
                    })?;
                    let p_oid = created.expect("part").table;
                    t.update_stats(p_oid, |s| {
                        s.pages = 1;
                        s.tuples = *rows;
                    })?;
                    if let Some(col) = idx_col {
                        let key = if let Some(expr) = idx_expr {
                            IndexKeySpec {
                                column: None,
                                expr: Some(StoredExpr::new(expr)),
                                expr_func_name: None,
                                expr_type: Some(TypeId::INT4),
                                opclass: None,
                                opclass_options: Vec::new(),
                                collation: None,
                                expr_collation: 0,
                                descending: false,
                                sort_written: false,
                                nulls_first: None,
                            }
                        } else {
                            IndexKeySpec {
                                column: Some(col.into()),
                                expr: None,
                                expr_func_name: None,
                                expr_type: None,
                                opclass: None,
                                opclass_options: Vec::new(),
                                collation: None,
                                expr_collation: 0,
                                descending: false,
                                sort_written: false,
                                nulls_first: None,
                            }
                        };
                        let created_idx = t.create_index(&IndexSpec {
                            table: p_oid,
                            name: Some(format!("i{pname}_{col}")),
                            unique: false,
                            nulls_not_distinct: false,
                            method: IndexMethod::Btree,
                            user_am: 0,
                            keys: vec![key],
                            include: Vec::new(),
                            predicate: None,
                            options: Vec::new(),
                            if_not_exists: false,
                            concurrently: false,
                            only: false,
                            tablespace: None,
                        })?;
                        if let Some(io) = created_idx {
                            t.update_stats(io, |s| {
                                s.pages = 2;
                                s.tuples = *rows;
                            })?;
                        }
                    }
                }
                Ok(())
            })?;
            Ok(env)
        };
        let abc = vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4), ColumnSpec::new("c", TypeId::VARCHAR)];
        let abci = vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4), ColumnSpec::new("c", TypeId::INT4)];
        let env = make_part(
            &mut kv,
            &env,
            "prt1",
            PartitionKeySpec { strategy: b'r', items: vec![PartitionKeyItemSpec::column("a".into())] },
            abc.clone(),
            &[("prt1_p1", "0", "250", 125.0), ("prt1_p2", "250", "500", 125.0), ("prt1_p3", "500", "600", 50.0)],
            Some("a"),
            None,
        )?;
        let env = make_part(
            &mut kv,
            &env,
            "prt2",
            PartitionKeySpec { strategy: b'r', items: vec![PartitionKeyItemSpec::column("b".into())] },
            abc,
            &[("prt2_p1", "0", "250", 84.0), ("prt2_p2", "250", "500", 83.0), ("prt2_p3", "500", "600", 33.0)],
            Some("b"),
            None,
        )?;
        let env = make_part(
            &mut kv,
            &env,
            "prt1_e",
            PartitionKeySpec {
                strategy: b'r',
                items: vec![PartitionKeyItemSpec {
                    column: None,
                    expr: Some(StoredExpr::new("((a + b) / 2)")),
                    expr_type: Some(TypeId::INT4),
                    expr_collation: 0,
                    collation: None,
                    opclass: None,
                    self_row: false,
                }],
            },
            abci,
            &[("prt1_e_p1", "0", "250", 125.0), ("prt1_e_p2", "250", "500", 125.0), ("prt1_e_p3", "500", "600", 50.0)],
            Some("ab2"),
            Some("((a + b) / 2)"),
        )?;
        let explain = |sql: &str| -> Result<Vec<String>> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bind_ctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bind_ctx)?;
            let ctx = crate::context::PlanContext {
                env: &env,
                param_types: Vec::new(),
                param_values: None,
                options: crate::context::PlanOptions {
                    enable_partitionwise_join: true,
                    enable_partitionwise_aggregate: true,
                    enable_hashjoin: false,
                    for_explain: true,
                    ..crate::context::PlanOptions::default()
                },
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let plan = crate::planner::plan_statement(&bound.statement, &ctx)?;
            let sess = crate::explain_fmt::ExplainSession { planner: ctx.options.clone(), ..Default::default() };
            crate::explain::explain_plan(
                &plan,
                &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
                &sess,
            )
        };
        let lines = explain(
            "SELECT a, b FROM prt1 FULL JOIN prt2 p2(b,a,c) USING(a,b) WHERE a BETWEEN 490 AND 510 GROUP BY 1, 2 ORDER BY 1, 2",
        )?;
        // Without ANALYZE stats, estimated Merge Full Join output is 1 row/partition (so whole Sort beats
        // Merge Append). Verify that FULL JOIN never runs FULL partitionwise aggregation (which omits the
        // outer Group node) — i.e. if Merge Append is chosen, an outer Group MUST wrap it, and otherwise
        // a single outer Group wraps Sort -> Append.
        assert_eq!(lines.first().map(String::as_str), Some("Group"), "FULL JOIN must keep outer Group, got:\n{}", lines.join("\n"));
        assert!(
            lines.get(1).is_some_and(|l| l.contains("Group Key: (COALESCE(prt1.a, p2.a)), (COALESCE(prt1.b, p2.b))")),
            "lines:\n{}",
            lines.join("\n")
        );
        Ok(())
    }

    #[test]
    fn parent_outer_rows_guard_push_pop_and_unwind() {
        assert_eq!(parent_outer_rows(0, 7), None);
        {
            let mut outer = HashMap::new();
            outer.insert((0, 7), 12.0);
            let _g1 = ParentRowsGuard::push(outer);
            assert_eq!(parent_outer_rows(0, 7), Some(12.0));
            assert_eq!(parent_outer_rows(1, 7), None);
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut inner = HashMap::new();
                inner.insert((0, 7), 3.0);
                inner.insert((0, 8), 5.0);
                let _g2 = ParentRowsGuard::push(inner);
                assert_eq!(parent_outer_rows(0, 7), Some(3.0));
                assert_eq!(parent_outer_rows(0, 8), Some(5.0));
                panic!("unwind guard");
            }));
            assert!(panicked.is_err());
            assert_eq!(parent_outer_rows(0, 7), Some(12.0));
            assert_eq!(parent_outer_rows(0, 8), None);
        }
        assert_eq!(parent_outer_rows(0, 7), None);
    }

    #[test]
    fn parent_member_rows_sums_leaf_partitions() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{
            ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec,
        };
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::partition::{BoundPositions, PartitionBound};
        use pgarbor_catalog::testing;

        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "pmr_parent".into(),
                owner: 10,
                kind: RelKind::PartitionedTable,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra {
                    partition_key: Some(PartitionKeySpec { strategy: b'l', items: vec![PartitionKeyItemSpec::column("a".into())] }),
                    ..CreateTableExtra::default()
                },
            })
            .map(|_| ())
        })?;
        let parent_oid = env.snapshot().user_relations().find(|r| r.name == "pmr_parent").expect("pmr_parent").oid;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let p1 = t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "pmr_p1".into(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra {
                    partition_of: Some(PartitionOfSpec {
                        parent: parent_oid,
                        bound: PartitionBound::List(vec![Some("1".into())]),
                        positions: BoundPositions::default(),
                    }),
                    ..CreateTableExtra::default()
                },
            })?;
            let p2 = t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "pmr_p2".into(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra {
                    partition_of: Some(PartitionOfSpec {
                        parent: parent_oid,
                        bound: PartitionBound::Default,
                        positions: BoundPositions::default(),
                    }),
                    ..CreateTableExtra::default()
                },
            })?;
            let p1_oid = p1.expect("pmr_p1").table;
            let p2_oid = p2.expect("pmr_p2").table;
            t.update_stats(p1_oid, |s| {
                s.pages = 1;
                s.tuples = 30.0;
            })?;
            t.update_stats(p2_oid, |s| {
                s.pages = 1;
                s.tuples = 45.0;
            })?;
            Ok(())
        })?;
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let base_scan = LogicalScan {
            rt_index: 1,
            source: ScanSource::Table {
                table: TableRef {
                    oid: parent_oid,
                    schema: "public".into(),
                    name: "pmr_parent".into(),
                    alias: "pmr_parent".into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                is_virtual: false,
            },
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        let ScanSource::Table { table, .. } = &base_scan.source else { unreachable!() };
        let members = inherit::members(&mut st, &base_scan, table)?;
        assert_eq!(members.len(), 2);
        let total = parent_member_rows(&st, &base_scan, table, &members, &[])?;
        assert_eq!(total, 75.0);
        Ok(())
    }

    #[test]
    fn implied_single_table_quals_derives_inner_eq_and_skips_left_join() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{
            ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec,
        };
        use pgarbor_catalog::model::{Persistence, RelKind};

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "istq_parent".into(),
                owner: 10,
                kind: RelKind::PartitionedTable,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra {
                    partition_key: Some(PartitionKeySpec { strategy: b'l', items: vec![PartitionKeyItemSpec::column("a".into())] }),
                    ..CreateTableExtra::default()
                },
            })
            .map(|_| ())
        })?;
        let parent_rel = env.snapshot().user_relations().find(|r| r.name == "istq_parent").expect("istq_parent");
        let parent_oid = parent_rel.oid;
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let bounds = st.partition_bounds(parent_rel)?;
        let mk_table = |oid: Oid, name: &str| TableRef {
            oid,
            schema: "public".into(),
            name: name.into(),
            alias: name.into(),
            ncols: 2,
            col_types: vec![TypeId::INT4, TypeId::INT4],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let t1_ref = mk_table(parent_oid, "t1");
        let t2_ref = mk_table(parent_oid, "t2");
        let scan1 = LogicalScan {
            rt_index: 1,
            source: ScanSource::Table { table: t1_ref.clone(), is_virtual: false },
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        let scan2 = LogicalScan {
            rt_index: 2,
            source: ScanSource::Table { table: t2_ref.clone(), is_virtual: false },
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        let int4eq = env
            .family_operators(1976)
            .into_iter()
            .find(|e| e.purpose == b's' && e.strategy == 3 && e.lefttype == TypeId::INT4.oid && e.righttype == TypeId::INT4.oid)
            .expect("int4 = operator")
            .operator;
        let t1_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let t2_a = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let t2_b = BoundExpr::column(0, 2, 2, TypeId::INT4);
        let eq1 = crate::optimizer::equivclass::operation(&env, int4eq, 0, t1_a.clone(), t2_a.clone()).expect("t1.a = t2.a");
        let eq2 = crate::optimizer::equivclass::operation(&env, int4eq, 0, t1_a, t2_b.clone()).expect("t1.a = t2.b");
        let lp_for = |join_type: JoinType, nullable_t2: bool| {
            let lp = LogicalPlan {
                node: LogicalNode::Join(Box::new(crate::logical::LogicalJoin {
                    join_type,
                    left: LogicalPlan {
                        node: LogicalNode::Scan(Box::new(scan1.clone())),
                        vars: Vec::new(),
                        out: Vec::new(),
                        rels: vec![1],
                        level: 0,
                    },
                    right: LogicalPlan {
                        node: LogicalNode::Scan(Box::new(scan2.clone())),
                        vars: Vec::new(),
                        out: Vec::new(),
                        rels: vec![2],
                        level: 0,
                    },
                    quals: vec![eq1.clone(), eq2.clone()],
                    lateral: false,
                    above: None,
                    from_list: None,
                })),
                vars: Vec::new(),
                out: Vec::new(),
                rels: vec![1, 2],
                level: 0,
            };
            let found = vec![
                Table { scan: &scan1, table: &t1_ref, keys: Vec::new(), bounds: Rc::clone(&bounds), collations: Vec::new(), nullable: false },
                Table { scan: &scan2, table: &t2_ref, keys: Vec::new(), bounds: Rc::clone(&bounds), collations: Vec::new(), nullable: nullable_t2 },
            ];
            implied_single_table_quals(&st, &lp, &found)
        };
        let inner = lp_for(JoinType::Inner, false);
        assert!(inner[0].is_empty(), "t1 should have no implied single-table quals: {:?}", inner[0]);
        assert_eq!(inner[1].len(), 1, "expected t2.a = t2.b derived for INNER JOIN, got {:?}", inner[1]);
        assert!(same_eq_operands(&t2_a, &t2_b, &inner[1][0]), "unexpected implied qual: {:?}", inner[1][0]);

        let left = lp_for(JoinType::Left, true);
        assert!(left[0].is_empty() && left[1].is_empty(), "LEFT JOIN must not derive implied quals: {:?}", left);
        Ok(())
    }
}
