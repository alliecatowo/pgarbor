//! `enable_partitionwise_join`: a join of tables that are partitioned alike, on their partition keys, is done for each
//! set of matching partitions by itself and the results are appended (PG `try_partitionwise_join`).
//!
//! Every table of the FROM clause takes part: joins of some partitioned tables with other ones are planned as usual, and
//! so are joins of tables where a partition of one can have the keys of two partitions of another.

#[path = "partitionwise_paths.rs"]
mod partitionwise_paths;

pub(crate) use partitionwise_paths::paths;

#[cfg(test)]
#[path = "partitionwise_tests.rs"]
mod tests;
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
        if let ExprKind::Bool(b) = &q.kind
            && b.op == BoolOp::And {
                split_and_conjuncts(&b.args, out);
                continue;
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
use pgarbor_catalog::partition::{key_items, key_orders};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ColumnRef, ExprKind};
use pgarbor_types::TypeId;

use crate::context::PlannerState;
use crate::inherit::{self, Member, Translation};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::partprune::{PartitionBounds, Side};
use crate::placeholder::Computed;
use crate::plan::{JoinType, TableRef};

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

use crate::optimizer::relnode::bare;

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
