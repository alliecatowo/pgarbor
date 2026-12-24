//! Mutable traversal of a bound statement: every expression, with the number of query levels between
//! it and the statement's own level. A `Column` at depth `d` refers to the level `d - levels_up`.
use std::sync::Arc;

use pgarbor_common::Result;

use crate::ir::{
    BoundDelete, BoundExpr, BoundInsert, BoundQuery, BoundSelect, BoundStatement, BoundUpdate, ConflictAction,
    CteBody, ExprKind, FrameBound, FromItem, InsertSource, QueryBody, RangeKind,
};

/// Visitor: returns `true` when it replaced the node (its children are then not visited).
pub type Visit<'f> = dyn FnMut(&mut BoundExpr, u32) -> Result<bool> + 'f;

pub fn walk_expr(e: &mut BoundExpr, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    if f(e, depth)? {
        return Ok(());
    }
    let mut out = Ok(());
    e.for_each_child_mut(&mut |c| {
        if out.is_ok() {
            out = walk_expr(c, depth, f);
        }
    });
    out?;
    if let ExprKind::SubLink(link) = &mut e.kind {
        walk_query(Arc::make_mut(&mut link.subquery), depth + 1, f)?;
    }
    Ok(())
}

pub fn walk_from(item: &mut FromItem, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    if let FromItem::Join(j) = item {
        walk_from(&mut j.left, depth, f)?;
        walk_from(&mut j.right, depth, f)?;
        if let Some(q) = &mut j.quals {
            walk_expr(q, depth, f)?;
        }
    }
    Ok(())
}

pub fn walk_range(entries: &mut [crate::ir::RangeEntry], depth: u32, f: &mut Visit<'_>) -> Result<()> {
    for entry in entries {
        match &mut entry.kind {
            RangeKind::Subquery { query } => walk_query(query, depth + 1, f)?,
            RangeKind::Function { funcs, .. } => {
                for func in funcs {
                    walk_expr(&mut func.expr, depth, f)?;
                }
            }
            RangeKind::Values { values } => {
                for e in values.rows.iter_mut().flatten() {
                    walk_expr(e, depth, f)?;
                }
            }
            RangeKind::Relation { sample, .. } => {
                for e in sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                    walk_expr(e, depth, f)?;
                }
            }
            RangeKind::Computed { exprs, .. } => {
                for (_, e) in exprs {
                    walk_expr(e, depth, f)?;
                }
            }
            RangeKind::Cte { .. } | RangeKind::Transition { .. } => {}
        }
    }
    Ok(())
}

pub fn walk_select(s: &mut BoundSelect, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    walk_range(&mut s.range_table, depth, f)?;
    for item in &mut s.from {
        walk_from(item, depth, f)?;
    }
    if let Some(w) = &mut s.where_ {
        walk_expr(w, depth, f)?;
    }
    for t in &mut s.target_list {
        walk_expr(&mut t.expr, depth, f)?;
    }
    if let Some(h) = &mut s.having {
        walk_expr(h, depth, f)?;
    }
    for w in &mut s.windows {
        for e in &mut w.partition_by {
            walk_expr(e, depth, f)?;
        }
        for o in &mut w.order_by {
            walk_expr(&mut o.expr, depth, f)?;
        }
        for bound in [&mut w.start, &mut w.end] {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                walk_expr(e, depth, f)?;
            }
        }
    }
    Ok(())
}

pub fn walk_query(q: &mut BoundQuery, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    // A WITH query opens one scope, like the query's own body, so both sit at the same depth. Depth 0 is
    // the statement's own level, which its WITH queries do not see.
    let cte_depth = depth.max(1);
    for cte in &mut q.ctes {
        match &mut cte.body {
            CteBody::Query(q) => walk_query(Arc::make_mut(q), cte_depth, f)?,
            CteBody::Modify(s) => walk_stmt(s, cte_depth, f)?,
        }
    }
    match &mut q.body {
        QueryBody::Select(s) => walk_select(s, depth, f)?,
        QueryBody::Values(v) => {
            for e in v.rows.iter_mut().flatten() {
                walk_expr(e, depth, f)?;
            }
        }
        QueryBody::SetOp(s) => {
            walk_query(&mut s.left, depth, f)?;
            walk_query(&mut s.right, depth, f)?;
        }
    }
    for e in [&mut q.limit, &mut q.offset].into_iter().flatten() {
        walk_expr(e, depth, f)?;
    }
    Ok(())
}

fn walk_insert(i: &mut BoundInsert, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    walk_range(&mut i.range_table, depth, f)?;
    for cte in &mut i.ctes {
        match &mut cte.body {
            CteBody::Query(q) => walk_query(Arc::make_mut(q), depth + 1, f)?,
            CteBody::Modify(s) => walk_stmt(s, depth + 1, f)?,
        }
    }
    match &mut i.source {
        InsertSource::Values(rows) => {
            for e in rows.iter_mut().flatten() {
                walk_expr(e, depth, f)?;
            }
        }
        InsertSource::Query(q) => walk_query(q, depth + 1, f)?,
        InsertSource::DefaultValues => {}
    }
    if let Some(oc) = &mut i.on_conflict {
        if let ConflictAction::DoUpdate { assignments, where_ } = &mut oc.action {
            for a in assignments {
                walk_expr(&mut a.value, depth, f)?;
            }
            if let Some(w) = where_ {
                walk_expr(w, depth, f)?;
            }
        }
    }
    for t in &mut i.returning {
        walk_expr(&mut t.expr, depth, f)?;
    }
    Ok(())
}

pub(super) fn walk_update(u: &mut BoundUpdate, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    walk_range(&mut u.range_table, depth, f)?;
    for cte in &mut u.ctes {
        match &mut cte.body {
            CteBody::Query(q) => walk_query(Arc::make_mut(q), depth + 1, f)?,
            CteBody::Modify(s) => walk_stmt(s, depth + 1, f)?,
        }
    }
    for item in &mut u.from {
        walk_from(item, depth, f)?;
    }
    for a in &mut u.assignments {
        walk_expr(&mut a.value, depth, f)?;
    }
    for w in u.policies.iter_mut().chain(&mut u.where_) {
        walk_expr(w, depth, f)?;
    }
    for t in &mut u.returning {
        walk_expr(&mut t.expr, depth, f)?;
    }
    Ok(())
}

pub(super) fn walk_delete(d: &mut BoundDelete, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    walk_range(&mut d.range_table, depth, f)?;
    for cte in &mut d.ctes {
        match &mut cte.body {
            CteBody::Query(q) => walk_query(Arc::make_mut(q), depth + 1, f)?,
            CteBody::Modify(s) => walk_stmt(s, depth + 1, f)?,
        }
    }
    for item in &mut d.using {
        walk_from(item, depth, f)?;
    }
    for w in d.policies.iter_mut().chain(&mut d.where_) {
        walk_expr(w, depth, f)?;
    }
    for t in &mut d.returning {
        walk_expr(&mut t.expr, depth, f)?;
    }
    Ok(())
}

/// Walk a query or data-modifying statement whose own level is at `depth`. Other statements have no
/// expressions a rule could rewrite.
pub fn walk_stmt(s: &mut BoundStatement, depth: u32, f: &mut Visit<'_>) -> Result<()> {
    match s {
        BoundStatement::Query(q) => walk_query(q, depth, f),
        BoundStatement::Insert(i) => walk_insert(i, depth, f),
        BoundStatement::Update(u) => walk_update(u, depth, f),
        BoundStatement::Delete(d) => walk_delete(d, depth, f),
        _ => Ok(()),
    }
}
