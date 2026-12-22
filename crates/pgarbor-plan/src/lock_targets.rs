//! What a locking clause covers (PG `transformLockingClause`, `markQueryForLocking`). A clause on a sub-query
//! or view covers the relations it reads: a sub-query that is only a FROM and WHERE becomes part of the
//! query around it (PG `pull_up_simple_subquery`), so that WHERE decides which rows are locked; any other locks
//! its own rows below its own limit or sort.
//!
//! Only planning tells whether a relation ends up on the nullable side of an outer join, because WHERE can
//! turn that join into an inner one: [`check_nullable_sides`] runs on the reduced join tree (PG
//! `make_outerjoininfo`).
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk;
use pgarbor_sql::binder::select::check_query_lockable;
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, DistinctSpec, ExprKind, FromItem, JoinItem, JoinKind, LockStrength, LockingClause,
    QueryBody, RangeEntry, RangeKind,
};

use crate::context::PlannerState;
use crate::cte::expr_volatile;
use crate::logical::{LogicalNode, LogicalPlan};
use crate::plan::{JoinType, ViewAccess};
use crate::qual_order::leakproof;

/// The range entries of one query level that each of its locking clauses covers, sub-queries included.
pub(crate) type Covered = Vec<(LockStrength, Vec<u32>)>;

/// Work out what the locking clauses of `q` cover. The query comes back changed if one of them covers a
/// sub-query; its clauses then name the relations to lock.
pub(crate) fn resolve(st: &mut PlannerState, q: &BoundQuery) -> Result<(Option<BoundQuery>, Covered)> {
    let QueryBody::Select(sel) = &q.body else { return Ok((None, Vec::new())) };
    let covers = |clause: &LockingClause, rt: u32| clause.of.is_empty() || clause.of.contains(&rt);
    let nested = |sel: &BoundSelect, rt: u32| sel.range_table.get(rt as usize - 1).is_some_and(is_nested);
    let entries = 1..=sel.range_table.len() as u32;
    if !entries.clone().any(|rt| nested(sel, rt) && q.locking.iter().any(|c| covers(c, rt))) {
        let covered = q.locking.iter().map(|c| (c.strength, entries.clone().filter(|rt| covers(c, *rt) && lockable(sel, *rt)).collect()));
        return Ok((None, covered.collect()));
    }
    let mut q = q.clone();
    let mut clauses: Vec<(LockingClause, Vec<u32>)> = q
        .locking
        .iter()
        .map(|c| (c.clone(), entries.clone().filter(|rt| covers(c, *rt)).collect()))
        .collect();
    let mut rt = 0;
    loop {
        rt += 1;
        let QueryBody::Select(sel) = &q.body else { break };
        let Some(entry) = sel.range_table.get(rt as usize - 1) else { break };
        let RangeKind::Subquery { query } = &entry.kind else { continue };
        if !is_nested(entry) || !clauses.iter().any(|(_, of)| of.contains(&rt)) {
            continue;
        }
        for (clause, _) in clauses.iter().filter(|(_, of)| of.contains(&rt)) {
            check_query_lockable(query, clause.strength)?;
        }
        let simple = is_simple(st, entry, query)?;
        if simple && !reads_tables(query)? {
            clauses.iter_mut().for_each(|(_, of)| of.retain(|x| *x != rt));
            continue;
        }
        let entry = entry.clone();
        if simple && !read_whole(&mut q, rt)? && pull_up(&mut q, rt, &entry)? {
            crate::unscanned::require_lock(st, &entry);
            if let Some(view) = entry.access.view {
                let access = ViewAccess { view, select_cols: entry.access.select_cols.clone(), check_as: entry.access.check_as };
                st.view_access.push(access);
            }
            let QueryBody::Select(sel) = &q.body else { break };
            let RangeKind::Subquery { query } = &entry.kind else { break };
            let added = query.as_select().map_or(0, |s| s.range_table.len()) as u32;
            let last = sel.range_table.len() as u32;
            for (_, of) in clauses.iter_mut().filter(|(_, of)| of.contains(&rt)) {
                of.retain(|x| *x != rt);
                of.extend(last - added + 1..=last);
            }
            continue;
        }
        let inner: Vec<LockingClause> = clauses
            .iter()
            .filter(|(_, of)| of.contains(&rt))
            .map(|(clause, _)| LockingClause { of: Vec::new(), ..clause.clone() })
            .collect();
        let QueryBody::Select(sel) = &mut q.body else { break };
        if let Some(RangeKind::Subquery { query }) = sel.range_table.get_mut(rt as usize - 1).map(|e| &mut e.kind) {
            query.locking.extend(inner);
        }
    }
    let QueryBody::Select(sel) = &q.body else { return Ok((None, Vec::new())) };
    let mut covered = Vec::with_capacity(clauses.len());
    let mut locking = Vec::with_capacity(clauses.len());
    for (mut clause, mut of) in clauses {
        of.retain(|rt| lockable(sel, *rt));
        covered.push((clause.strength, of.clone()));
        of.retain(|rt| !nested(sel, *rt));
        if !of.is_empty() {
            clause.of = of;
            locking.push(clause);
        }
    }
    q.locking = locking;
    Ok((Some(q), covered))
}

/// A sub-query or view. The one that stands for a table with row security is that table.
fn is_nested(entry: &RangeEntry) -> bool {
    matches!(entry.kind, RangeKind::Subquery { .. }) && !entry.access.rls_wrapper
}

fn lockable(sel: &BoundSelect, rt: u32) -> bool {
    let entry = sel.range_table.get(rt as usize - 1);
    entry.is_some_and(|e| matches!(e.kind, RangeKind::Relation { .. } | RangeKind::Subquery { .. }))
}

/// Whether locking the rows of `q` locks any row of a table.
fn reads_tables(q: &BoundQuery) -> Result<bool> {
    stack::check()?;
    let QueryBody::Select(sel) = &q.body else { return Ok(false) };
    for entry in &sel.range_table {
        match &entry.kind {
            RangeKind::Relation { .. } => return Ok(true),
            RangeKind::Subquery { query } if !is_simple_shape(query) || reads_tables(query)? => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

/// PG `is_simple_subquery`.
fn is_simple(st: &PlannerState, entry: &RangeEntry, q: &BoundQuery) -> Result<bool> {
    if entry.access.view.is_some_and(|view| is_barrier(st, view)) || !is_simple_shape(q) {
        return Ok(false);
    }
    let Some(sel) = q.as_select() else { return Ok(matches!(q.body, QueryBody::Values(_))) };
    Ok(!sel.target_list.iter().any(|t| expr_volatile(&t.expr)) && !reads_with(&mut q.clone())?)
}

/// Whether `view` was made `WITH (security_barrier)`.
pub(crate) fn is_barrier(st: &PlannerState, view: Oid) -> bool {
    let view = st.ctx.env.snapshot().relation(view);
    view.is_some_and(|v| v.options.iter().any(|o| o == "security_barrier=true"))
}

fn is_simple_shape(q: &BoundQuery) -> bool {
    let plain = q.ctes.is_empty() && q.order_by.is_empty() && q.limit.is_none() && q.offset.is_none() && q.locking.is_empty();
    plain
        && q.as_select().is_none_or(|sel| {
            matches!(sel.distinct, DistinctSpec::None)
                && sel.group_by.exprs.is_empty()
                && sel.group_by.sets.is_none()
                && sel.having.is_none()
                && sel.windows.is_empty()
                && !(sel.has_aggs || sel.has_windows || sel.has_target_srfs)
                && !sel.target_list.iter().any(|t| t.junk)
        })
}

/// Whether a WITH query is read anywhere in `q`: its number counts the levels in between.
fn reads_with(q: &mut BoundQuery) -> Result<bool> {
    stack::check()?;
    let mut found = !q.ctes.is_empty();
    if let QueryBody::SetOp(op) = &mut q.body {
        found |= reads_with(&mut op.left)? || reads_with(&mut op.right)?;
    }
    if let QueryBody::Select(sel) = &mut q.body {
        for entry in &mut sel.range_table {
            found |= match &mut entry.kind {
                RangeKind::Cte { .. } => true,
                RangeKind::Subquery { query } => reads_with(query)?,
                _ => false,
            };
        }
    }
    if found {
        return Ok(true);
    }
    rule_walk::walk_query(q, 0, &mut |e, _| {
        if let ExprKind::SubLink(link) = &e.kind {
            found |= reads_with(&mut link.subquery.as_ref().clone())?;
        }
        Ok(found)
    })?;
    Ok(found)
}

/// Whether `q` uses the row of entry `rt` as a value.
fn read_whole(q: &mut BoundQuery, rt: u32) -> Result<bool> {
    let mut found = false;
    rule_walk::walk_query(q, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &e.kind {
            found |= c.levels_up == depth && c.rt_index == rt && c.attnum <= 0;
        }
        Ok(false)
    })?;
    Ok(found)
}

/// Replace entry `rt` of `q` by the FROM and WHERE of its simple query. False, with nothing changed, when
/// there is no place for that WHERE.
fn pull_up(q: &mut BoundQuery, rt: u32, entry: &RangeEntry) -> Result<bool> {
    let RangeKind::Subquery { query } = &entry.kind else { return Ok(false) };
    let QueryBody::Select(outer) = &mut q.body else { return Ok(false) };
    let base = outer.range_table.len() as u32;
    let mut inner = query.as_ref().clone();
    // One level less between the sub-query's expressions and everything around it.
    rule_walk::walk_query(&mut inner, 0, &mut |e, depth| {
        match &mut e.kind {
            ExprKind::Column(c) if c.levels_up == depth => c.rt_index += base,
            ExprKind::Column(c) if c.levels_up > depth => c.levels_up -= 1,
            ExprKind::Aggref(a) if a.levels_up > depth => a.levels_up -= 1,
            _ => {}
        }
        Ok(false)
    })?;
    let QueryBody::Select(inner) = inner.body else { return Ok(false) };
    let BoundSelect { range_table, from, where_, target_list, has_sublinks, .. } = *inner;
    let Some(mut tree) = from.into_iter().map(|item| shifted(item, base)).reduce(|left, right| {
        FromItem::Join(Box::new(JoinItem { kind: JoinKind::Inner, left, right, quals: None }))
    }) else {
        return Ok(false);
    };
    let mut from = outer.from.clone();
    let mut rest = where_;
    let mut placed = false;
    for item in &mut from {
        match replace(item, rt, &mut tree, &mut rest) {
            Place::Absent => {}
            Place::Done => placed = true,
            Place::Refused => return Ok(false),
        }
    }
    if !placed {
        return Ok(false);
    }
    outer.from = from;
    outer.range_table.extend(range_table);
    outer.has_sublinks |= has_sublinks;
    outer.where_ = and(outer.where_.take(), rest);
    rule_walk::walk_query(q, 0, &mut |e, depth| {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        if c.levels_up != depth || c.rt_index != rt {
            return Ok(false);
        }
        let target = usize::try_from(c.attnum - 1).ok().and_then(|i| target_list.get(i));
        let mut value = target.ok_or_else(|| PgError::internal("sub-query column out of range"))?.expr.clone();
        rule_walk::walk_expr(&mut value, 0, &mut |e, inside| {
            match &mut e.kind {
                ExprKind::Column(c) if c.levels_up >= inside => c.levels_up += depth,
                ExprKind::Aggref(a) if a.levels_up > inside => a.levels_up += depth,
                _ => {}
            }
            Ok(false)
        })?;
        *e = value;
        Ok(true)
    })?;
    Ok(true)
}

fn shifted(item: FromItem, base: u32) -> FromItem {
    match item {
        FromItem::Range(rt) => FromItem::Range(rt + base),
        FromItem::Join(mut join) => {
            join.left = shifted(join.left, base);
            join.right = shifted(join.right, base);
            FromItem::Join(join)
        }
    }
}

enum Place {
    Absent,
    /// The entry was replaced. What is left of its WHERE filters the item as a whole.
    Done,
    Refused,
}

/// Put `tree` in the place of entry `rt` of `item`, and `rest`, the filter of `tree`, into the condition of the
/// nearest join that may take it: one that does not keep the rows it rejects.
fn replace(item: &mut FromItem, rt: u32, tree: &mut FromItem, rest: &mut Option<BoundExpr>) -> Place {
    let join = match item {
        FromItem::Range(here) if *here == rt => {
            std::mem::swap(item, tree);
            return Place::Done;
        }
        FromItem::Range(_) => return Place::Absent,
        FromItem::Join(join) => join,
    };
    let (place, kept) = match replace(&mut join.left, rt, tree, rest) {
        Place::Absent => (replace(&mut join.right, rt, tree, rest), matches!(join.kind, JoinKind::Right | JoinKind::Full)),
        place => (place, matches!(join.kind, JoinKind::Left | JoinKind::Full)),
    };
    match place {
        Place::Done if join.kind == JoinKind::Full => Place::Refused,
        Place::Done if !kept => {
            join.quals = and(join.quals.take(), rest.take());
            Place::Done
        }
        place => place,
    }
}

fn and(a: Option<BoundExpr>, b: Option<BoundExpr>) -> Option<BoundExpr> {
    match (a, b) {
        (Some(a), Some(b)) => Some(BoundExpr::and_all(vec![a, b])),
        (a, b) => a.or(b),
    }
}

/// 0A000 if a relation that a clause covers is on the nullable side of an outer join of `plan`.
pub(crate) fn check_nullable_sides(plan: &LogicalPlan, covered: &Covered) -> Result<()> {
    if covered.iter().all(|(_, of)| of.is_empty()) {
        return Ok(());
    }
    stack::check()?;
    match &plan.node {
        LogicalNode::Join(join) => {
            let nullable: [&[u32]; 2] = match join.join_type {
                JoinType::Left => [&join.right.rels, &[]],
                JoinType::Right => [&join.left.rels, &[]],
                JoinType::Full => [&join.left.rels, &join.right.rels],
                _ => [&[], &[]],
            };
            check_nullable_sides(&join.left, covered)?;
            check_nullable_sides(&join.right, covered)?;
            match covered.iter().find(|(_, of)| nullable.iter().any(|side| side.iter().any(|rt| of.contains(rt)))) {
                None => Ok(()),
                Some((strength, _)) => Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{} cannot be applied to the nullable side of an outer join", strength.clause()),
                )),
            }
        }
        LogicalNode::Filter(f) => check_nullable_sides(&f.input, covered),
        LogicalNode::Project(p) => check_nullable_sides(&p.input, covered),
        LogicalNode::Sort(s) => check_nullable_sides(&s.input, covered),
        LogicalNode::Limit(l) => check_nullable_sides(&l.input, covered),
        LogicalNode::LockRows(l) => check_nullable_sides(&l.input, covered),
        _ => Ok(()),
    }
}

/// The conditions on the scan of a sub-query that locks rows decide which rows it locks (PG
/// `subquery_push_qual`). Move those of `quals` that may move below its `LockRows`: they come back in the plan,
/// the others in the list. `below`: how many levels the sub-query is under the scan. `barrier`: only
/// conditions that tell nothing about the rows they reject may move.
pub(crate) fn push_below_lock(
    env: &CatalogEnv,
    child: &LogicalPlan,
    rt: u32,
    quals: &[BoundExpr],
    below: u32,
    barrier: bool,
) -> Result<Option<(LogicalPlan, Vec<BoundExpr>)>> {
    if quals.is_empty() || !locks_rows(child) {
        return Ok(None);
    }
    let (mut down, mut keep) = (Vec::new(), Vec::new());
    for qual in quals {
        let mut moves = !expr_volatile(qual) && !(barrier && !leakproof(env, qual));
        let mut moved = qual.clone();
        rule_walk::walk_expr(&mut moved, 0, &mut |e, _| {
            match &mut e.kind {
                ExprKind::Column(c) if c.levels_up == 0 => {
                    let var = usize::try_from(c.attnum - 1).ok().filter(|_| c.rt_index == rt).and_then(|i| child.vars.get(i));
                    match var {
                        Some(var) if !expr_volatile(var) && !has_sublink(var) => {
                            *e = var.clone();
                            return Ok(true);
                        }
                        _ => moves = false,
                    }
                }
                ExprKind::Column(c) => c.levels_up += below,
                ExprKind::SubLink(_) => moves = false,
                _ => {}
            }
            Ok(!moves)
        })?;
        if moves { down.push(moved) } else { keep.push(qual.clone()) }
    }
    if down.is_empty() {
        return Ok(None);
    }
    let mut child = child.clone();
    distribute_below_lock(&mut child, down)?;
    Ok(Some((child, keep)))
}

fn distribute_below_lock(plan: &mut LogicalPlan, quals: Vec<BoundExpr>) -> Result<()> {
    match &mut plan.node {
        LogicalNode::Project(p) => distribute_below_lock(&mut p.input, quals),
        LogicalNode::Sort(s) => distribute_below_lock(&mut s.input, quals),
        // Several clauses lock the same input.
        LogicalNode::LockRows(l) => distribute_below_lock(&mut l.input, quals),
        _ => {
            *plan = crate::pushdown::distribute(plan.clone(), quals)?;
            Ok(())
        }
    }
}

fn locks_rows(plan: &LogicalPlan) -> bool {
    match &plan.node {
        LogicalNode::Project(p) => locks_rows(&p.input),
        LogicalNode::Sort(s) => locks_rows(&s.input),
        LogicalNode::LockRows(_) => true,
        _ => false,
    }
}

fn has_sublink(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_)))
}
