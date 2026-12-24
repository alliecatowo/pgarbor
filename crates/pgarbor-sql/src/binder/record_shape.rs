//! The field structure of a `record` value that a range table entry produces (PG
//! `expandRecordVariable` in `parse_target.c`, `get_expr_result_type` for a sub-SELECT).
//!
//! `(c).f1` on a `record` column needs the fields of that record while binding. When the column is
//! a `ROW(...)` (directly, or through a sub-query, a CTE reference or an outer query level) those
//! fields are the row's names and argument types. The walk follows PG: a `Var` names a range table
//! entry of some enclosing query; a sub-query or CTE entry is followed to the target-list entry the
//! `Var` picks, and a `Var` there is followed again. A whole-row `Var` (attnum 0) of a sub-query or
//! CTE has the sub-query's output columns as its fields.

use pgarbor_types::TypeId;

use super::context::Binder;
use crate::ir::{BoundExpr, BoundQuery, ColumnRef, CteBody, ExprKind, QueryBody, RangeEntry, RangeKind};

/// Deepest chain of sub-queries and CTE references followed; bound IR nests far less than this.
const MAX_DEPTH: u32 = 64;

/// One enclosing query level while the walk is in progress.
#[derive(Clone, Copy)]
enum Level<'a> {
    /// A query still being bound: index into `Binder::scopes`.
    Scope(usize),
    /// A query that is already bound (a sub-query or CTE body reached through the walk).
    Query(&'a BoundQuery),
}

/// What the walk finds out about a record.
pub(super) enum Shape {
    /// Its field names and types.
    Fields(Vec<(String, TypeId)>),
    /// It is made by something PostgreSQL cannot describe either.
    Undescribed,
    /// The walk does not cover the way it is made.
    Unknown,
}

/// The structure of the record that the column `arg` produces.
pub(super) fn record_fields(b: &Binder<'_>, arg: &BoundExpr) -> Shape {
    let ExprKind::Column(var) = &arg.kind else { return Shape::Unknown };
    let Some(top) = b.scopes.len().checked_sub(1) else { return Shape::Unknown };
    let levels: Vec<Level<'_>> = (0..=top).map(Level::Scope).collect();
    var_fields(b, &levels, *var, 0).unwrap_or(Shape::Unknown)
}

/// Fields of the record that the `Var` `var` produces, seen from the innermost level of `levels`.
fn var_fields<'a>(
    b: &'a Binder<'_>,
    levels: &[Level<'a>],
    var: ColumnRef,
    depth: u32,
) -> Option<Shape> {
    if depth > MAX_DEPTH {
        return None;
    }
    let owner = levels.len().checked_sub(1 + var.levels_up as usize)?;
    let entry = range_entry(b, levels[owner], var.rt_index)?;
    match &entry.kind {
        RangeKind::Subquery { query } => {
            let mut inner = levels[..=owner].to_vec();
            inner.push(Level::Query(query.as_ref()));
            output_fields(b, &inner, query.as_ref(), var.attnum, depth)
        }
        RangeKind::Cte { cte_index, levels_up, frame, .. } => {
            let body = cte_body(b, levels[owner], *cte_index, *levels_up, *frame)?;
            let mut inner = levels[..=owner].to_vec();
            inner.push(Level::Query(body));
            output_fields(b, &inner, body, var.attnum, depth)
        }
        RangeKind::Values { .. } | RangeKind::Function { .. } => Some(Shape::Undescribed),
        _ => None,
    }
}

/// The range table entry `rt_index` (1-based) of a level.
fn range_entry<'a>(b: &'a Binder<'_>, level: Level<'a>, rt_index: u32) -> Option<&'a RangeEntry> {
    let index = usize::try_from(rt_index).ok()?.checked_sub(1)?;
    let table: &'a [RangeEntry] = match level {
        Level::Scope(i) => &b.scopes.get(i)?.range_table,
        Level::Query(q) => match &q.body {
            QueryBody::Select(sel) => &sel.range_table,
            _ => return None,
        },
    };
    table.get(index)
}

/// The bound body of the CTE `cte_index` that a reference names, made from the level `level`. A
/// reference to the WITH clause of a bound sub-query (`levels_up` 0) reads that query's own CTEs; any
/// other reference reads the WITH frame it recorded when bound (`frame`, amendment p22-cte-frame-index):
/// the frames open now are deeper than those the reference was bound under.
fn cte_body<'a>(
    b: &'a Binder<'_>,
    level: Level<'a>,
    cte_index: u32,
    levels_up: u32,
    frame: usize,
) -> Option<&'a BoundQuery> {
    if let Level::Query(q) = level {
        if levels_up == 0 && !q.ctes.is_empty() {
            return match &q.ctes.get(cte_index as usize)?.body {
                CteBody::Query(body) => Some(body.as_ref()),
                CteBody::Modify(_) => None,
            };
        }
    }
    b.cte_frames.get(frame)?.entries.iter().find(|e| e.index == cte_index)?.body.as_deref()
}

/// Fields of the output column `attnum` of `query`, whose level is the innermost of `levels`.
/// Whole-row (`attnum` 0) gives the output columns themselves.
fn output_fields<'a>(
    b: &'a Binder<'_>,
    levels: &[Level<'a>],
    query: &'a BoundQuery,
    attnum: i16,
    depth: u32,
) -> Option<Shape> {
    if attnum == 0 {
        return Some(Shape::Fields(query.output.iter().map(|c| (c.name.clone(), c.ty)).collect()));
    }
    let select = match &query.body {
        QueryBody::Select(select) => select,
        // PG describes a set operation by its leftmost query.
        QueryBody::SetOp(set) if depth <= MAX_DEPTH => {
            let mut inner = levels.to_vec();
            inner.push(Level::Query(set.left.as_ref()));
            return output_fields(b, &inner, set.left.as_ref(), attnum, depth + 1);
        }
        _ => return None,
    };
    let column = usize::try_from(attnum).ok()?.checked_sub(1)?;
    let target = select.target_list.iter().filter(|t| !t.junk).nth(column)?;
    match &target.expr.kind {
        ExprKind::Row(row) => Some(Shape::Fields(row.names.iter().cloned().zip(row.args.iter().map(|a| a.ty)).collect())),
        ExprKind::Column(inner) => var_fields(b, levels, *inner, depth + 1),
        ExprKind::FuncCall(call) => {
            let outs = super::from::function_out_columns(b, Some(call.func), &target.expr);
            // A polymorphic OUT column whose type the call does not fix stays unknown: not a field type.
            let known = outs.iter().all(|(_, ty)| !pgarbor_types::registry::is_polymorphic(*ty));
            if outs.is_empty() {
                Some(Shape::Undescribed)
            } else {
                known.then(|| Shape::Fields(outs.into_iter().map(|(name, ty)| (name, TypeId::of(ty))).collect()))
            }
        }
        ExprKind::Cast(_) => None,
        _ => Some(Shape::Undescribed),
    }
}
