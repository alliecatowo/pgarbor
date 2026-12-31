//! Collation propagation and validation helpers for ORDER BY, set operations, recursive CTEs,
//! function calls, and CTAS (PG `parse_collate.c`, `analyze.c`, `parse_clause.c`).

use pgarbor_catalog::ddl::spec::ColumnSpec;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::Expr;

use super::order_limit::strip_nested;
use super::super::context::Binder;
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundValues, ColumnRef, ExprKind, QueryBody, RangeKind, SetOpBody, SortKey,
};

/// Collation state of one expression, merged across the arms of a set operation (PG
/// `merge_collation_state`, ordered Nothing < Implicit < Conflict < Explicit). `Unsure` marks a
/// shape this check does not model; it never raises an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CollState {
    Nothing,
    Implicit(Oid),
    Conflict,
    Explicit(Oid),
    /// Two different `COLLATE` clauses meet.
    Mismatch(Oid, Oid),
    Unsure,
}

/// PG `merge_collation_state` for two sibling inputs.
pub(super) fn merge_collation(a: CollState, b: CollState) -> CollState {
    match (a, b) {
        (CollState::Unsure, _) | (_, CollState::Unsure) => CollState::Unsure,
        (CollState::Mismatch(x, y), _) | (_, CollState::Mismatch(x, y)) => CollState::Mismatch(x, y),
        (CollState::Nothing, x) | (x, CollState::Nothing) => x,
        (CollState::Explicit(x), CollState::Explicit(y)) => {
            if x == y {
                CollState::Explicit(x)
            } else {
                CollState::Mismatch(x, y)
            }
        }
        (CollState::Explicit(x), _) | (_, CollState::Explicit(x)) => CollState::Explicit(x),
        (CollState::Conflict, _) | (_, CollState::Conflict) => CollState::Conflict,
        (CollState::Implicit(x), CollState::Implicit(y)) => {
            if x == y {
                CollState::Implicit(x)
            } else if x == oids::DEFAULT_COLLATION {
                CollState::Implicit(y)
            } else if y == oids::DEFAULT_COLLATION {
                CollState::Implicit(x)
            } else {
                CollState::Conflict
            }
        }
    }
}

/// Collation a column of a range entry hands to its references. A sub-query's or CTE's column is
/// implicit even where the expression behind it used `COLLATE`.
fn column_collation(b: &Binder, kind: &RangeKind, col: usize) -> CollState {
    let implicit = |c: Oid| if c == 0 { CollState::Nothing } else { CollState::Implicit(c) };
    match kind {
        RangeKind::Relation { oid, .. } => match b.env.snapshot().relation(*oid).and_then(|r| r.columns.get(col)) {
            Some(c) => implicit(c.collation),
            None => CollState::Unsure,
        },
        RangeKind::Subquery { query } => match query_column_collation(b, query, col) {
            CollState::Explicit(c) => CollState::Implicit(c),
            state => state,
        },
        RangeKind::Cte { collations, .. } => implicit(collations.get(col).copied().unwrap_or(0)),
        RangeKind::Values { values } => match values_column_collation(b, values, col) {
            CollState::Explicit(c) => CollState::Implicit(c),
            state => state,
        },
        _ => CollState::Nothing,
    }
}

/// Collation state of column `i` of a VALUES list: the merge over its rows.
fn values_column_collation(b: &Binder, values: &BoundValues, i: usize) -> CollState {
    values.rows.iter().filter_map(|row| row.get(i)).fold(CollState::Nothing, |state, e| {
        merge_collation(state, collation_state(b, e, &|_, type_collation| CollState::Implicit(type_collation)))
    })
}

/// The collation of each output column of a CTE body, 0 where nothing decides one.
pub(in crate::binder) fn output_collations(b: &Binder, q: &BoundQuery) -> Vec<Oid> {
    (0..q.output.len())
        .map(|i| match query_column_collation(b, q, i) {
            CollState::Explicit(c) | CollState::Implicit(c) => c,
            CollState::Conflict => oids::INDETERMINATE_COLLATION,
            CollState::Nothing | CollState::Mismatch(..) | CollState::Unsure => 0,
        })
        .collect()
}

/// Collation of an expression of a SELECT block. Column references take the collation of the column
/// they name; `COLLATE` is explicit; other collatable expressions merge the inputs of their result.
fn expr_collation(b: &Binder, sel: &BoundSelect, e: &BoundExpr) -> CollState {
    match &e.kind {
        ExprKind::Collate(c) => CollState::Explicit(c.collation),
        ExprKind::Column(cr) if cr.levels_up == 0 && cr.attnum > 0 => {
            let Some(entry) = (cr.rt_index as usize).checked_sub(1).and_then(|k| sel.range_table.get(k)) else {
                return CollState::Unsure;
            };
            column_collation(b, &entry.kind, (cr.attnum as usize) - 1)
        }
        _ if TypeEnv::type_info(b.env, e.ty.oid).map_or(0, |t| t.collation) == 0 => CollState::Nothing,
        _ => {
            let mut state = CollState::Nothing;
            for_each_result_input(e, &mut |child| state = merge_collation(state, expr_collation(b, sel, child)));
            state
        }
    }
}

/// The inputs of `e` that reach its result and so take part in its collation: not a CASE operand or
/// condition, nor an array subscript.
fn for_each_result_input<'a>(e: &'a BoundExpr, f: &mut dyn FnMut(&'a BoundExpr)) {
    match &e.kind {
        ExprKind::Case(case) => case.arms.iter().map(|arm| &arm.result).chain(case.default.as_deref()).for_each(f),
        ExprKind::Subscript(subscript) => f(&subscript.array),
        _ => e.for_each_child(f),
    }
}

/// Collation state of output column `i` of a bound query (visible entries only).
fn query_column_collation(b: &Binder, q: &BoundQuery, i: usize) -> CollState {
    match &q.body {
        QueryBody::Select(sel) => match sel.target_list.iter().filter(|t| !t.junk).nth(i) {
            Some(t) => expr_collation(b, sel, &t.expr),
            None => CollState::Unsure,
        },
        QueryBody::SetOp(s) => setop_column_collation(b, s, i),
        QueryBody::Values(v) => values_column_collation(b, v, i),
    }
}

/// Collation state of output column `i` of a set operation: the merge over both arms.
fn setop_column_collation(b: &Binder, s: &SetOpBody, i: usize) -> CollState {
    merge_collation(query_column_collation(b, &s.left, i), query_column_collation(b, &s.right, i))
}

/// PG `assign_collations` over the arguments of a case-mapping call: the collation the function
/// runs under, 0 when nothing decides one and [`oids::INDETERMINATE_COLLATION`] when implicit
/// collations conflict.
pub(in crate::binder) fn call_input_collation(b: &Binder, args: &[BoundExpr]) -> Oid {
    let state = args.iter().fold(CollState::Nothing, |s, a| merge_collation(s, input_collation_state(b, a)));
    match state {
        CollState::Explicit(c) | CollState::Implicit(c) => c,
        CollState::Conflict => oids::INDETERMINATE_COLLATION,
        CollState::Nothing | CollState::Mismatch(..) | CollState::Unsure => 0,
    }
}

/// Collation flowing out of one expression: a `COLLATE` clause, a column's declared collation, or
/// else the merge of its collatable inputs, falling back to the collation of its type (`name` is
/// `C`). A type that is not collatable passes none on.
fn input_collation_state(b: &Binder, e: &BoundExpr) -> CollState {
    collation_state(b, e, &|cr, type_collation| {
        let entry = (b.scopes.len().checked_sub(1 + cr.levels_up as usize))
            .and_then(|level| b.scopes.get(level))
            .zip((cr.rt_index as usize).checked_sub(1))
            .and_then(|(scope, k)| scope.range_table.get(k));
        let column = usize::try_from(cr.attnum - 1).ok();
        match entry.zip(column).map(|(entry, col)| column_collation(b, &entry.kind, col)) {
            None | Some(CollState::Nothing | CollState::Unsure) => CollState::Implicit(type_collation),
            Some(state) => state,
        }
    })
}

/// PG `exprCollation` of an expression over the columns of a table being defined, whose collations
/// `column` gives by attribute number: 0 when its type is not collatable, `None` when its inputs'
/// collations conflict. Two different `COLLATE` clauses are an error (42P21).
pub(in crate::binder) fn table_expr_collation(
    b: &Binder,
    e: &BoundExpr,
    column: &dyn Fn(i16) -> Option<Oid>,
) -> Result<Option<Oid>> {
    let state = collation_state(b, e, &|cr, type_collation| {
        CollState::Implicit(column(cr.attnum).filter(|c| *c != 0).unwrap_or(type_collation))
    });
    Ok(match state {
        CollState::Explicit(c) | CollState::Implicit(c) => Some(c),
        CollState::Nothing => Some(0),
        CollState::Mismatch(x, y) => {
            let msg = format!(
                "collation mismatch between explicit collations \"{}\" and \"{}\"",
                super::super::expr_func::collation_name(b, x)?,
                super::super::expr_func::collation_name(b, y)?
            );
            return Err(PgError::new(SqlState::COLLATION_MISMATCH, msg));
        }
        CollState::Conflict | CollState::Unsure => None,
    })
}

/// [`input_collation_state`] with the state of a column (given its type's collation) from `column`.
fn collation_state(b: &Binder, e: &BoundExpr, column: &dyn Fn(&ColumnRef, Oid) -> CollState) -> CollState {
    if let ExprKind::Collate(c) = &e.kind {
        return CollState::Explicit(c.collation);
    }
    let type_collation = TypeEnv::type_info(b.env, e.ty.oid).map_or(0, |t| t.collation);
    if type_collation == 0 {
        return CollState::Nothing;
    }
    if let ExprKind::Column(cr) = &e.kind {
        return column(cr, type_collation);
    }
    // A field carries the collation it was declared with, whatever its row was made of.
    if let ExprKind::FieldSelect(f) = &e.kind {
        let declared = TypeEnv::type_info(b.env, f.arg.ty.oid)
            .and_then(|t| b.env.snapshot().relation(t.relid))
            .and_then(|r| r.columns.get(usize::try_from(f.field).ok()?.checked_sub(1)?))
            .map(|c| c.collation);
        if let Some(c) = declared.filter(|c| *c != 0) {
            return CollState::Implicit(c);
        }
    }
    let mut state = CollState::Nothing;
    for_each_result_input(e, &mut |child| state = merge_collation(state, collation_state(b, child, column)));
    match (&e.kind, state) {
        // A domain declared with a collation of its own imposes it on all but a COLLATE clause.
        (ExprKind::CoerceToDomain(_), CollState::Nothing | CollState::Implicit(_) | CollState::Conflict)
            if type_collation != oids::DEFAULT_COLLATION =>
        {
            CollState::Implicit(type_collation)
        }
        (_, CollState::Nothing) => CollState::Implicit(type_collation),
        (_, state) => state,
    }
}

/// PG `select_common_collation` for set-operation columns: a sort key on a column whose arms have
/// conflicting implicit collations (no explicit COLLATE wins) has no determinable collation, and
/// the sort fails with 42P22 `could not determine which collation to use for string comparison`.
/// PG raises it when the sort starts; this check raises it when the ORDER BY is bound.
pub fn check_setop_sort_collations(b: &Binder, body: &QueryBody, order_by: &[SortKey]) -> Result<()> {
    let QueryBody::SetOp(s) = body else {
        return Ok(());
    };
    for key in order_by {
        if setop_column_collation(b, s, key.target_idx) == CollState::Conflict {
            return Err(PgError::new(
                SqlState::INDETERMINATE_COLLATION,
                "could not determine which collation to use for string comparison",
            )
            .with_hint("Use the COLLATE clause to set the collation explicitly."));
        }
    }
    Ok(())
}

/// The first two different implicit collations met by the inputs of `e` or of one of them.
fn conflicting_collations(b: &Binder, e: &BoundExpr) -> Option<(Oid, Oid)> {
    let mut merged = CollState::Nothing;
    let mut found = None;
    for_each_result_input(e, &mut |child| {
        if found.is_some() {
            return;
        }
        let state = input_collation_state(b, child);
        let before = merged;
        merged = merge_collation(merged, state);
        match (merged, before, state) {
            (CollState::Conflict, _, CollState::Conflict) => found = conflicting_collations(b, child),
            (CollState::Conflict, CollState::Implicit(x), CollState::Implicit(y)) => found = Some((x, y)),
            _ => {}
        }
    });
    found
}

/// PG `assign_collations` at a sort or grouping entry: its value takes part in a comparison, so
/// conflicting implicit collations are 42P21, reported at the second of the two inputs.
pub(in crate::binder) fn check_sort_entry_collation(b: &Binder, e: &BoundExpr, ast: &Expr) -> Result<()> {
    if input_collation_state(b, e) != CollState::Conflict {
        return Ok(());
    }
    let Some((x, y)) = conflicting_collations(b, e) else {
        return Ok(());
    };
    let second = match strip_nested(ast) {
        Expr::BinaryOp { right, .. } => &**right,
        other => other,
    };
    Err(implicit_mismatch(b, x, y, b.pos(second))?)
}

fn implicit_mismatch(b: &Binder, x: Oid, y: Oid, pos: Option<u32>) -> Result<PgError> {
    let (x, y) = (super::super::expr_func::collation_name(b, x)?, super::super::expr_func::collation_name(b, y)?);
    let msg = format!("collation mismatch between implicit collations \"{x}\" and \"{y}\"");
    let mut error = PgError::new(SqlState::COLLATION_MISMATCH, msg)
        .with_hint("You can choose the collation by applying the COLLATE clause to one or both expressions.");
    error.position = pos;
    Ok(error)
}

/// PG `transformSetOperationTree`: every operation but `UNION ALL` compares the values of column
/// `i`, so the implicit collations of its arms must agree. `pos` is the right arm's column.
pub(in crate::binder) fn check_setop_column_collation(
    b: &Binder,
    left: &BoundQuery,
    right: &BoundQuery,
    i: usize,
    pos: Option<u32>,
) -> Result<()> {
    let states = (query_column_collation(b, left, i), query_column_collation(b, right, i));
    match states {
        (CollState::Implicit(x), CollState::Implicit(y)) if merge_collation(states.0, states.1) == CollState::Conflict => {
            Err(implicit_mismatch(b, x, y, pos)?)
        }
        _ => Ok(()),
    }
}

/// PG `analyzeCTE`: the columns of a recursive query keep the collations of its non-recursive term.
pub(in crate::binder) fn check_recursive_column_collation(
    b: &Binder,
    cte_name: &str,
    non_recursive: &BoundQuery,
    recursive: &BoundQuery,
    i: usize,
    pos: Option<u32>,
) -> Result<()> {
    let first = query_column_collation(b, non_recursive, i);
    let overall = merge_collation(first, query_column_collation(b, recursive, i));
    let (CollState::Implicit(x) | CollState::Explicit(x)) = first else {
        return Ok(());
    };
    let (CollState::Implicit(y) | CollState::Explicit(y)) = overall else {
        return Ok(());
    };
    if x == y {
        return Ok(());
    }
    let msg = format!(
        "recursive query \"{cte_name}\" column {} has collation \"{}\" in non-recursive term but collation \"{}\" overall",
        i + 1,
        super::super::expr_func::collation_name(b, x)?,
        super::super::expr_func::collation_name(b, y)?
    );
    let mut error = PgError::new(SqlState::COLLATION_MISMATCH, msg)
        .with_hint("Use the COLLATE clause to set the collation of the non-recursive term.");
    error.position = pos;
    Err(error)
}

/// PG `CheckAttributeType`: a column of a new table needs a collation when its type is collatable.
pub(in crate::binder) fn check_ctas_collations(b: &Binder, q: &BoundQuery, columns: &[ColumnSpec]) -> Result<()> {
    for ((column, output), collation) in columns.iter().zip(&q.output).zip(output_collations(b, q)) {
        if collation == oids::INDETERMINATE_COLLATION {
            let msg = format!(
                "no collation was derived for column \"{}\" with collatable type {}",
                column.name,
                b.type_name(TypeId::of(output.ty.oid))
            );
            return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, msg)
                .with_hint("Use the COLLATE clause to set the collation explicitly."));
        }
    }
    Ok(())
}
