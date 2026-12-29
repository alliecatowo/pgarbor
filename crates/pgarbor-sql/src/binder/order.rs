//! ORDER BY, DISTINCT / DISTINCT ON, LIMIT / OFFSET / FETCH (SQL-21).
//! PG references: `parse_clause.c` (`transformSortClause`, `transformDistinctClause`,
//! `transformDistinctOnClause`, `findTargetlistEntrySQL92`, `findTargetlistEntrySQL99`,
//! `addTargetToSortList`, `transformLimitClause`, `get_sortgroupref_tle`), `parse_oper.c`
//! (`get_ordering_op_properties`), `analyze.c`.
//!
//! ## ORDER BY item resolution (`bind_order_by`, SELECT blocks)
//! For each `OrderByExpr { expr, options: { asc, nulls_first }, with_fill }`:
//! 1. integer literal `n` -> target entry n (1-based, among NON-junk entries): out of range ->
//!    42P10 `ORDER BY position 3 is not in select list` (`diag::position_not_in_select_list`);
//!    a non-integer constant (`ORDER BY 'a'`, `ORDER BY 1.5`) is 42601 `non-integer constant in ORDER BY`
//!    (same for GROUP BY: `non-integer constant in GROUP BY`; DISTINCT ON: `non-integer constant in DISTINCT ON`).
//! 2. bare identifier (no qualifier): if it matches an OUTPUT column name -> that entry (SQL92 rule,
//!    output names win over input columns in ORDER BY; two outputs with that name ->
//!    42702 `ORDER BY "x" is ambiguous`, unless they are the same expression);
//! 3. otherwise bind the expression (`ExprCtx::order_by()`) and look for a structurally equal target
//!    entry (reuse); if none, append a JUNK target entry — except for `SELECT DISTINCT`, where it is
//!    42P10 `for SELECT DISTINCT, ORDER BY expressions must appear in select list`
//!    (`diag::distinct_order_by`).
//!
//! Direction: `ASC`/default ascending; `DESC`; `USING <op>` (not in sqlparser's PG dialect? if exposed,
//! resolve `<`/`>`-family operator and store `using_op`); default null ordering: `NULLS LAST` for ASC,
//! `NULLS FIRST` for DESC unless explicit. Ordering requires an ordering operator: type without
//! `<` -> 42883 `could not identify an ordering operator for type X`. Duplicate keys are kept
//! (PG removes redundant ones later; keep the first occurrence and drop later duplicates of the same
//! (index, direction)).
//! Positions for errors: the item expression start.
//!
//! ## DISTINCT ([`bind_distinct`])
//! `Distinct::Distinct` -> `DistinctSpec::All` (needs an equality operator on every output column;
//! 42883 `could not identify an equality operator for type X`); `Distinct::On(exprs)` -> each expression
//! resolved like an ORDER BY item (ordinal, output name, expression -> maybe junk entry); the DISTINCT ON
//! expressions must match the LEFTMOST ORDER BY expressions: 42P10 `SELECT DISTINCT ON expressions must
//! match initial ORDER BY expressions` (`diag::distinct_on_mismatch`). When ORDER BY is absent the
//! DISTINCT ON keys become the sort keys (planner). The distinct step runs BEFORE sort-key resolution
//! in PG (`transformDistinctOnClause` after `transformSortClause`); implement accordingly.
//!
//! ## Set operation / VALUES ORDER BY ([`bind_order_by_output`])
//! Only output-column references: ordinal or bare/qualified output name; any other expression ->
//! 0A000 `invalid UNION/INTERSECT/EXCEPT ORDER BY clause` DETAIL `Only result column names can be used,
//! not expressions or functions.` HINT `Add the expression/function to every SELECT, or move the UNION into
//! a FROM clause.` (`diag::setop_order_by_expression`).
//!
//! ## LIMIT / OFFSET / FETCH ([`bind_limit_clause`])
//! `LimitClause::LimitOffset { limit, offset, .. }`, `Query::fetch: Fetch { with_ties, percent, quantity }`.
//! Expressions bound with `ExprCtx::limit()` (no columns/aggregates: 42803/42P10 `argument of LIMIT must
//! not contain variables`), coerced to `int8` (`coerce_to_specific(.., "LIMIT")`; `OFFSET` -> "OFFSET";
//! `FETCH` -> "FETCH"). `LIMIT ALL` / `LIMIT NULL` = no limit. A negative value is NOT a bind-time error:
//! PG raises 2201W `LIMIT must not be negative` / 2201X `OFFSET must not be negative` (`diag::negative_limit`,
//! no position) when the executor starts the node, even for constants (oracle: `select 1 limit -1`). `FETCH FIRST n ROWS
//! ONLY|WITH TIES`: `FETCH FIRST ROW ONLY` = 1; `percent` -> 0A000; `FETCH` together with `LIMIT` -> 42601 `syntax error at or near "fetch"` (oracle). Returns
//! `(limit, offset, with_ties)`.
use pgarbor_catalog::ddl::spec::ColumnSpec;
use pgarbor_catalog::{index_am, CatalogEnv};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::compare;
use pgarbor_types::{oids, registry, Datum, TypeEnv, TypeId};
use sqlparser::ast::{
    Distinct, Expr, Fetch, FunctionArg, FunctionArgExpr, FunctionArguments, LimitClause, ObjectName, ObjectNamePart, OrderByExpr, OrderBySort, SelectItem, UnaryOperator, Value,
};

use super::context::{Binder, BoundArg, ExprCtx};
use super::coerce::{coerce_to_specific, resolve_unknown_output};
use super::expr::bind_expr;
use super::expr_ops::{op_ref, resolve_named_op};
use crate::diag::{self, ExprClause};
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundValues, CoercionForm, ColumnRef, DistinctSpec, ExprKind, OpRef, OutputColumn, QueryBody, RangeKind,
    SetOpBody, SortKey, TargetEntry,
};

/// Integer-constant view of a sort / distinct item (PG `A_Const` with `Integer` or non-`Integer` value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntConst {
    /// An `Integer` node (int4 range, sign folded in).
    Integer(i64),
    /// A constant that is not an `Integer` node (string, NULL, boolean, decimal, out-of-int4 integer).
    NonInteger,
}

/// ORDER BY of a SELECT block (module docs). May append junk entries to `target_list`.
/// `distinct` is the block's DISTINCT spec (`DistinctSpec::All` forbids junk entries).
pub fn bind_order_by(
    b: &mut Binder,
    order_by: &[OrderByExpr],
    target_list: &mut Vec<TargetEntry>,
    distinct: &DistinctSpec,
) -> Result<Vec<SortKey>> {
    let allow_junk = !matches!(distinct, DistinctSpec::All);
    let mut keys: Vec<SortKey> = Vec::with_capacity(order_by.len());
    for item in order_by {
        let pos = b.pos(&item.expr);
        if item.with_fill.is_some() {
            return Err(diag::unsupported_construct("ORDER BY ... WITH FILL", pos));
        }
        let idx = resolve_sort_item(b, &item.expr, target_list, "ORDER BY", allow_junk)?;
        let ty = sort_type_of(b, target_list, idx, pos)?;
        if let Some(entry) = target_list.get(idx) {
            check_sort_entry_collation(b, &entry.expr, &item.expr)?;
        }
        let key = make_sort_key(b, idx, ty, item, pos)?;
        push_sort_key(&mut keys, key);
    }
    Ok(keys)
}

/// DISTINCT / DISTINCT ON (module docs). `sort_keys` are the already bound ORDER BY keys (for the
/// prefix check). May append junk entries for DISTINCT ON expressions.
pub fn bind_distinct(
    b: &mut Binder,
    distinct: Option<&Distinct>,
    projection: &[SelectItem],
    target_list: &mut Vec<TargetEntry>,
    sort_keys: &[SortKey],
) -> Result<DistinctSpec> {
    match distinct {
        None | Some(Distinct::All) => Ok(DistinctSpec::None),
        Some(Distinct::Distinct) => {
            if !target_list.iter().any(|t| !t.junk) {
                return Err(diag::syntax("SELECT DISTINCT must have at least one column", None));
            }
            for i in 0..target_list.len() {
                if target_list[i].junk {
                    continue;
                }
                // Without a `*`, output columns map one to one onto the written expressions.
                let exprs: Option<Vec<&Expr>> = projection
                    .iter()
                    .map(|item| match item {
                        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => Some(e),
                        _ => None,
                    })
                    .collect();
                let pos = exprs.and_then(|es| es.get(i).and_then(|e| b.pos(*e)));
                let ty = sort_type_of(b, target_list, i, pos)?;
                check_equality_op(b, ty, pos)?;
            }
            Ok(DistinctSpec::All)
        }
        Some(Distinct::On(exprs)) => {
            let mut on: Vec<usize> = Vec::with_capacity(exprs.len());
            let mut on_pos: Vec<Option<u32>> = Vec::with_capacity(exprs.len());
            for e in exprs {
                let pos = b.pos(e);
                let idx = resolve_sort_item(b, e, target_list, "DISTINCT ON", true)?;
                let ty = sort_type_of(b, target_list, idx, pos)?;
                check_equality_op(b, ty, pos)?;
                on.push(idx);
                on_pos.push(pos);
            }
            let sort_targets: Vec<usize> = sort_keys.iter().map(|k| k.target_idx).collect();
            if let Err(j) = check_distinct_on_prefix(&on, &sort_targets) {
                return Err(diag::distinct_on_mismatch(on_pos[j]));
            }
            let mut result: Vec<usize> = Vec::with_capacity(on.len());
            for &idx in &on {
                if !result.contains(&idx) {
                    result.push(idx);
                }
            }
            Ok(DistinctSpec::On(result))
        }
    }
}

/// ORDER BY for VALUES / set-operation bodies (module docs). `leaves` are the output columns of
/// each set-operation leaf in left-to-right order (empty for VALUES); PG resolves an unknown name
/// against those leaves' range-table entries (`*SELECT* N`) to explain why it cannot be used.
pub fn bind_order_by_output(
    b: &mut Binder,
    order_by: &[OrderByExpr],
    output: &[OutputColumn],
    leaves: &[&[OutputColumn]],
) -> Result<Vec<SortKey>> {
    let mut keys: Vec<SortKey> = Vec::with_capacity(order_by.len());
    for item in order_by {
        let pos = b.pos(&item.expr);
        if item.with_fill.is_some() {
            return Err(diag::unsupported_construct("ORDER BY ... WITH FILL", pos));
        }
        let inner = strip_nested(&item.expr);
        let idx: usize = match int_constant(inner) {
            Some(IntConst::Integer(n)) => {
                if n >= 1 && (n as usize) <= output.len() {
                    (n - 1) as usize
                } else {
                    return Err(diag::position_not_in_select_list("ORDER BY", n, b.pos(inner)));
                }
            }
            Some(IntConst::NonInteger) => return Err(non_integer_constant("ORDER BY", b.pos(inner))),
            None => output_index_for_name(b, inner, output, leaves, pos)?,
        };
        let ty = output[idx].ty;
        let key = make_sort_key(b, idx, ty, item, pos)?;
        push_sort_key(&mut keys, key);
    }
    Ok(keys)
}

/// Collation state of one expression, merged across the arms of a set operation (PG
/// `merge_collation_state`, ordered Nothing < Implicit < Conflict < Explicit). `Unsure` marks a
/// shape this check does not model; it never raises an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollState {
    Nothing,
    Implicit(Oid),
    Conflict,
    Explicit(Oid),
    /// Two different `COLLATE` clauses meet.
    Mismatch(Oid, Oid),
    Unsure,
}

/// PG `merge_collation_state` for two sibling inputs.
fn merge_collation(a: CollState, b: CollState) -> CollState {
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
pub(super) fn output_collations(b: &Binder, q: &BoundQuery) -> Vec<Oid> {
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
pub(super) fn call_input_collation(b: &Binder, args: &[BoundExpr]) -> Oid {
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
pub(super) fn table_expr_collation(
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
                super::expr_func::collation_name(b, x)?,
                super::expr_func::collation_name(b, y)?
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
pub(super) fn check_sort_entry_collation(b: &Binder, e: &BoundExpr, ast: &Expr) -> Result<()> {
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
    let (x, y) = (super::expr_func::collation_name(b, x)?, super::expr_func::collation_name(b, y)?);
    let msg = format!("collation mismatch between implicit collations \"{x}\" and \"{y}\"");
    let mut error = PgError::new(SqlState::COLLATION_MISMATCH, msg)
        .with_hint("You can choose the collation by applying the COLLATE clause to one or both expressions.");
    error.position = pos;
    Ok(error)
}

/// PG `transformSetOperationTree`: every operation but `UNION ALL` compares the values of column
/// `i`, so the implicit collations of its arms must agree. `pos` is the right arm's column.
pub(super) fn check_setop_column_collation(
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
pub(super) fn check_recursive_column_collation(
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
        super::expr_func::collation_name(b, x)?,
        super::expr_func::collation_name(b, y)?
    );
    let mut error = PgError::new(SqlState::COLLATION_MISMATCH, msg)
        .with_hint("Use the COLLATE clause to set the collation of the non-recursive term.");
    error.position = pos;
    Err(error)
}

/// PG `CheckAttributeType`: a column of a new table needs a collation when its type is collatable.
pub(super) fn check_ctas_collations(b: &Binder, q: &BoundQuery, columns: &[ColumnSpec]) -> Result<()> {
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

/// LIMIT / OFFSET / FETCH (module docs).
pub fn bind_limit_clause(
    b: &mut Binder,
    limit_clause: Option<&LimitClause>,
    fetch: Option<&Fetch>,
) -> Result<(Option<BoundExpr>, Option<BoundExpr>, bool)> {
    let mut limit: Option<BoundExpr> = None;
    let mut offset: Option<BoundExpr> = None;
    let mut with_ties = false;
    if let Some(clause) = limit_clause {
        match clause {
            LimitClause::LimitOffset { limit: limit_expr, offset: offset_clause, limit_by } => {
                if let Some(first) = limit_by.first() {
                    return Err(diag::unsupported_construct("LIMIT ... BY", b.pos(first)));
                }
                if limit_expr.is_some() && fetch.is_some() {
                    return Err(diag::syntax_error_near("fetch", None));
                }
                if let Some(off) = offset_clause {
                    let ctx = ExprCtx { clause: ExprClause::Offset, ..ExprCtx::limit() };
                    offset = bind_count_expr(b, &off.value, ctx, "OFFSET")?;
                }
                if let Some(e) = limit_expr {
                    let tied = fetch_ties_count(e);
                    if tied.is_some_and(is_null_literal) {
                        return Err(with_ties_null_error());
                    }
                    with_ties = tied.is_some();
                    limit = bind_count_expr(b, tied.unwrap_or(e), ExprCtx::limit(), "LIMIT")?;
                }
            }
            LimitClause::OffsetCommaLimit { .. } => return Err(diag::syntax_error_near(",", None)),
        }
    }
    if let Some(f) = fetch {
        if f.percent {
            return Err(diag::unsupported_construct("FETCH FIRST ... PERCENT", None));
        }
        let fetch_limit = match &f.quantity {
            None => Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
            Some(q) => {
                if f.with_ties && is_null_literal(q) {
                    return Err(with_ties_null_error());
                }
                bind_count_expr(b, q, ExprCtx::limit(), "FETCH")?
            }
        };
        return Ok((fetch_limit, offset, f.with_ties));
    }
    Ok((limit, offset, with_ties))
}

/// The count inside the parser's marker for `FETCH FIRST (..) ROWS WITH TIES`.
fn fetch_ties_count(e: &Expr) -> Option<&Expr> {
    let Expr::Function(call) = e else { return None };
    let marked = matches!(call.name.0.as_slice(),
        [ObjectNamePart::Identifier(name)] if name.value == crate::parser::FETCH_TIES_MARKER);
    let FunctionArguments::List(list) = &call.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(count))] if marked => Some(count),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Strip parentheses (PG's grammar returns the inner node for `( a_expr )`).
fn strip_nested(e: &Expr) -> &Expr {
    match e {
        Expr::Nested(inner) => strip_nested(inner),
        _ => e,
    }
}

/// Strip implicit cast nodes the binder inserted (PG `strip_implicit_coercions`).
fn strip_implicit(e: &BoundExpr) -> &BoundExpr {
    match &e.kind {
        ExprKind::Cast(c) if c.form == CoercionForm::Implicit => strip_implicit(&c.arg),
        _ => e,
    }
}

/// `NULL` literal written directly (after parentheses).
fn is_null_literal(e: &Expr) -> bool {
    matches!(strip_nested(e), Expr::Value(v) if matches!(v.value, Value::Null))
}

/// PG `A_Const` view of an expression: integer constants (with a folded sign), other constants,
/// `None` for anything that is not a constant (placeholders are expressions, not constants).
fn int_constant(e: &Expr) -> Option<IntConst> {
    match e {
        Expr::Value(v) => value_int_constant(&v.value, false),
        Expr::UnaryOp { op: UnaryOperator::Minus, expr } => match &**expr {
            Expr::Value(v) => value_int_constant(&v.value, true),
            _ => None,
        },
        _ => None,
    }
}

fn value_int_constant(v: &Value, negative: bool) -> Option<IntConst> {
    match v {
        Value::Number(..) => Some(parse_int_text(&v.to_string(), negative)),
        Value::Placeholder(_) => None,
        // `-'a'` is an operator application in PG, not a constant.
        _ if negative => None,
        _ => Some(IntConst::NonInteger),
    }
}

/// Decimal text of a numeric literal -> `Integer` when it fits PG's int4 `Integer` node (magnitude
/// `2147483648` allowed only when negative), else `NonInteger` (PG makes it a `Float` node).
fn parse_int_text(text: &str, negative: bool) -> IntConst {
    let (neg, rest) = match text.strip_prefix('-') {
        Some(r) => (!negative, r),
        None => (negative, text),
    };
    let digits: String = rest.chars().filter(|c| *c != '_').collect();
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return IntConst::NonInteger;
    }
    let limit: u64 = if neg { 2_147_483_648 } else { 2_147_483_647 };
    match digits.parse::<u64>() {
        Ok(n) if n <= limit => IntConst::Integer(if neg { -(n as i64) } else { n as i64 }),
        _ => IntConst::NonInteger,
    }
}

/// Default NULL placement: `NULLS FIRST` for descending keys, `NULLS LAST` otherwise, unless explicit.
fn nulls_first_for(explicit: Option<bool>, descending: bool) -> bool {
    explicit.unwrap_or(descending)
}

/// Resolve one ORDER BY / DISTINCT ON item to a target-list index (module docs, PG
/// `findTargetlistEntrySQL92` then `findTargetlistEntrySQL99`). Junk entries are appended when
/// `allow_junk` is set; otherwise a new expression is 42P10 `for SELECT DISTINCT, ...`.
fn resolve_sort_item(
    b: &mut Binder,
    expr: &Expr,
    target_list: &mut Vec<TargetEntry>,
    clause: &'static str,
    allow_junk: bool,
) -> Result<usize> {
    let pos = b.pos(expr);
    let inner = strip_nested(expr);
    if let Some(ic) = int_constant(inner) {
        return match ic {
            IntConst::Integer(n) => {
                let found = if n >= 1 {
                    target_list.iter().enumerate().filter(|(_, t)| !t.junk).nth((n - 1) as usize).map(|(i, _)| i)
                } else {
                    None
                };
                match found {
                    Some(i) => Ok(i),
                    None => Err(diag::position_not_in_select_list(clause, n, b.pos(inner))),
                }
            }
            IntConst::NonInteger => Err(non_integer_constant(clause, b.pos(inner))),
        };
    }
    if let Expr::Identifier(id) = inner {
        let name = b.ident(id);
        let matches: Vec<usize> =
            target_list.iter().enumerate().filter(|(_, t)| !t.junk && t.name == name).map(|(i, _)| i).collect();
        // Text stored before such keys were qualified names the input column.
        let input = b.bare_outer.is_some() && !matches.is_empty() && super::scope::names_column(b, &name, pos)?;
        if input {
            let bound = bind_expr(b, inner, ExprCtx::order_by())?;
            if matches.iter().any(|&m| target_list[m].expr != bound) {
                b.bare_outer = Some(true);
            }
        }
        if let Some(&first) = matches.first().filter(|_| !input) {
            for &m in &matches[1..] {
                if target_list[m].expr != target_list[first].expr {
                    return Err(diag::output_name_ambiguous(clause, &name, pos));
                }
            }
            return Ok(first);
        }
    }
    let ec = ExprCtx { clause: ExprClause::Other(clause), ..ExprCtx::order_by() };
    let bound = bind_expr(b, expr, ec)?;
    if let Some(i) = target_list.iter().position(|t| t.expr == bound || strip_implicit(&t.expr) == &bound) {
        return Ok(i);
    }
    if !allow_junk {
        return Err(diag::distinct_order_by(pos));
    }
    target_list.push(TargetEntry { expr: bound, name: "?column?".to_string(), junk: true, origin: None });
    Ok(target_list.len() - 1)
}

/// Type of a target entry used for sorting; an `unknown` entry becomes `text` in place (PG
/// `addTargetToSortList` / `addTargetToGroupList`).
fn sort_type_of(b: &mut Binder, target_list: &mut [TargetEntry], idx: usize, pos: Option<u32>) -> Result<TypeId> {
    if target_list[idx].expr.ty.oid != pgarbor_types::oids::UNKNOWN {
        return Ok(target_list[idx].expr.ty);
    }
    let expr = target_list[idx].expr.clone();
    let coerced = resolve_unknown_output(b, &BoundArg::new(expr, pos))?;
    let ty = coerced.ty;
    target_list[idx].expr = coerced;
    Ok(ty)
}

/// Build the sort key for one ORDER BY item over an already resolved target / output index
/// (PG `addTargetToSortList`).
fn make_sort_key(b: &mut Binder, target_idx: usize, ty: TypeId, item: &OrderByExpr, pos: Option<u32>) -> Result<SortKey> {
    let (descending, using_op): (bool, Option<OpRef>) = match &item.options.sort {
        None | Some(OrderBySort::Asc) => (false, default_sort_op(b, ty, false, pos)?),
        Some(OrderBySort::Desc) => (true, default_sort_op(b, ty, true, pos)?),
        Some(OrderBySort::Using(name)) => {
            let op_name = super::expr_ops::using_operator_name(name);
            // PG `sortby` location: the operator token after USING (`qual_all_Op`), not the sort expression.
            let op_at = using_keyword_end(b, &item.expr);
            let op_pos = op_at.map(|at| b.src.pos_of_byte(at)).or(pos);
            if let Some(at) = op_at {
                check_using_operator_syntax(b, name, at)?;
            }
            let op = resolve_named_op(b, &op_name, ty, ty, op_pos)?;
            let descending = index_am::ordering_operator(b.env, op.op).ok_or_else(|| invalid_ordering_op(&op_name, op_pos))?;
            (descending, Some(op))
        }
    };
    let nulls_first = nulls_first_for(item.options.nulls_first, descending);
    Ok(SortKey { target_idx, descending, nulls_first, using_op })
}

/// Byte offset of the operator token that follows `USING` in `expr USING op` (the first word `using`
/// after the start of the sort expression that is in no quotes, comment or parentheses opened since
/// then). The expression's span can start inside parentheses or a `CAST(`, which close before `USING`.
fn using_keyword_end(b: &Binder, expr: &Expr) -> Option<usize> {
    use sqlparser::ast::Spanned;
    let text = b.src.text().as_bytes();
    let start = b.src.byte_offset(expr.span().start)?;
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut depth = 0i32;
    let mut i = start;
    while i < text.len() {
        let c = text[i];
        let past_comment = skip_comment(text, i);
        if past_comment > i {
            i = past_comment;
            continue;
        }
        if c == b'\'' || c == b'"' {
            i += 1;
            while i < text.len() && text[i] != c {
                i += 1;
            }
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
        } else if depth <= 0
            && text.get(i..i + 5).is_some_and(|w| w.eq_ignore_ascii_case(b"using"))
            && (i == 0 || !word(text[i - 1]))
            && !text.get(i + 5).is_some_and(|&n| word(n))
        {
            let mut j = i + 5;
            loop {
                while j < text.len() && text[j].is_ascii_whitespace() {
                    j += 1;
                }
                let past_comment = skip_comment(text, j);
                if past_comment == j {
                    break;
                }
                j = past_comment;
            }
            // `USING (` belongs to a join.
            if text.get(j) != Some(&b'(') {
                return Some(j);
            }
        }
        i += 1;
    }
    None
}

/// The end of the comment that starts at `at`, or `at` when none does. Block comments nest.
fn skip_comment(text: &[u8], at: usize) -> usize {
    let starts = |i: usize, mark: &[u8]| text.get(i..i + 2) == Some(mark);
    let mut i = at;
    if starts(i, b"--") {
        while i < text.len() && text[i] != b'\n' && text[i] != b'\r' {
            i += 1;
        }
    } else if starts(i, b"/*") {
        let mut depth = 1u32;
        i += 2;
        while i < text.len() && depth > 0 {
            if starts(i, b"/*") {
                depth += 1;
                i += 2;
            } else if starts(i, b"*/") {
                depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
        }
    }
    i
}

/// The grammar takes only a symbol operator after USING (`qual_all_Op`), optionally qualified inside
/// `OPERATOR(schema.op)`. Any other name is a syntax error at the token that does not fit: the name itself
/// for a bare name, the token after the name inside `OPERATOR(...)`.
fn check_using_operator_syntax(b: &Binder, name: &ObjectName, op_at: usize) -> Result<()> {
    let text = b.src.text().as_bytes();
    let Some(last) = name.0.last().and_then(|p| p.as_ident()) else {
        return Ok(());
    };
    let is_symbol = !last.value.is_empty() && last.value.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c));
    if is_symbol {
        return Ok(());
    }
    let op_form = text.get(op_at..op_at + 8).is_some_and(|w| w.eq_ignore_ascii_case(b"operator"));
    if op_form {
        // The token after the name, e.g. `)`.
        let after = b.src.byte_offset(last.span.end).unwrap_or(op_at);
        let mut j = after;
        while j < text.len() && text[j].is_ascii_whitespace() {
            j += 1;
        }
        let tok_len = match text.get(j) {
            Some(b')' | b'.' | b',') => 1,
            _ => text[j.min(text.len())..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count().max(1),
        };
        let tok = String::from_utf8_lossy(text.get(j..j + tok_len).unwrap_or_default()).into_owned();
        return Err(PgError::syntax(format!("syntax error at or near \"{tok}\""), Some(b.src.pos_of_byte(j))));
    }
    let len = text[op_at..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count().max(1);
    let tok = String::from_utf8_lossy(text.get(op_at..op_at + len).unwrap_or_default()).into_owned();
    Err(PgError::syntax(format!("syntax error at or near \"{tok}\""), Some(b.src.pos_of_byte(op_at))))
}

/// Keep the first occurrence of each (index, direction, operator) key.
fn push_sort_key(keys: &mut Vec<SortKey>, key: SortKey) {
    let dup = keys.iter().any(|k| {
        k.target_idx == key.target_idx
            && k.descending == key.descending
            && k.using_op.as_ref().map(|o| o.op) == key.using_op.as_ref().map(|o| o.op)
    });
    if !dup {
        keys.push(key);
    }
}

/// Look up an operator `name` for `ty op ty`. `Ok(None)` when none exists (42883 from resolution).
fn lookup_op(b: &mut Binder, name: &str, ty: TypeId, pos: Option<u32>) -> Result<Option<OpRef>> {
    match resolve_named_op(b, name, ty, ty, pos) {
        Ok(op) => Ok(Some(op)),
        Err(e) if e.sqlstate == SqlState::UNDEFINED_FUNCTION => Ok(None),
        Err(e) => Err(e),
    }
}

/// The type whose operators sort and group `ty`: a domain borrows its base type's default operator
/// class (PG `GetDefaultOpClass` calls `getBaseType`). This matters for a domain over an enum, where
/// `d = d` does not resolve but GROUP BY, DISTINCT and ORDER BY still work.
pub(super) fn sort_group_type(env: &dyn TypeEnv, ty: TypeId) -> TypeId {
    match registry::base_type(env, ty.oid) {
        base if base != ty.oid => TypeId::of(base),
        _ => ty,
    }
}

/// The type whose `<`, `>` and `=` sort and group `ty`. A composite type is compared as `record` whatever casts it
/// has: PG takes the operators of its default operator class and does not look them up by name.
fn comparison_type(env: &dyn TypeEnv, ty: TypeId) -> TypeId {
    let base = sort_group_type(env, ty);
    match env.type_info(base.oid) {
        Some(info) if info.typtype == b'c' => TypeId::of(pgarbor_types::oids::RECORD),
        _ => base,
    }
}

/// The operator an ASC or DESC sort of `ty` uses when that is not the builtin one: the `<` or `>` of
/// the user operator class that is the default for the type.
pub(super) fn default_sort_op(b: &mut Binder, ty: TypeId, descending: bool, pos: Option<u32>) -> Result<Option<OpRef>> {
    let env: &CatalogEnv = b.env;
    match index_am::user_sort_operator(env, ty.oid, descending) {
        Some(op) => op_ref(b, op).map(Some),
        None => check_default_sort_ops(b, ty, descending, pos).map(|()| None),
    }
}

/// Default ASC/DESC sorting needs `<` (or `>`) and `=` for the type (PG `get_sort_group_operators`).
fn check_default_sort_ops(b: &mut Binder, ty: TypeId, descending: bool, pos: Option<u32>) -> Result<()> {
    let lt = if descending { ">" } else { "<" };
    let op_ty = comparison_type(b.env, ty);
    if lookup_op(b, lt, op_ty, pos)?.is_none() || !compare::has_default_comparison(b.env, sort_group_type(b.env, ty).oid) {
        return Err(no_ordering_op(b.type_name(ty), pos));
    }
    check_equality_op(b, ty, pos)
}

/// Equality operator required for DISTINCT / DISTINCT ON / sorting (PG `get_sort_group_operators`).
pub(super) fn require_equality_op(b: &mut Binder, ty: TypeId, pos: Option<u32>) -> Result<()> {
    check_equality_op(b, ty, pos)
}

fn check_equality_op(b: &mut Binder, ty: TypeId, pos: Option<u32>) -> Result<()> {
    let op_ty = comparison_type(b.env, ty);
    // `=` on an array or composite resolves whatever it holds; the type has equality only if that does.
    if lookup_op(b, "=", op_ty, pos)?.is_none() || !compare::has_equality(b.env, sort_group_type(b.env, ty).oid) {
        return Err(no_equality_op(b.type_name(ty), pos));
    }
    Ok(())
}

/// Last identifier of a (possibly qualified) operator name.
/// Index of the set-operation output column an ORDER BY name refers to (module docs).
/// The result of a set operation is no range entry, so `ORDER BY t.col` finds no `t` unless an
/// enclosing query has one, and then the key is an expression.
pub fn check_setop_order_qualifiers(b: &mut Binder, order_by: &[OrderByExpr]) -> Result<()> {
    for item in order_by {
        let Expr::CompoundIdentifier(parts) = strip_nested(&item.expr) else { continue };
        let [table, _] = parts.as_slice() else { continue };
        let name = b.ident(table);
        let outer = b.scopes.iter().any(|s| s.namespace.iter().any(|n| n.alias.as_deref() == Some(name.as_str())));
        let pos = b.pos(&item.expr);
        return Err(if outer { diag::setop_order_by_expression(pos) } else { diag::missing_from_entry(&name, pos) });
    }
    Ok(())
}

fn output_index_for_name(
    b: &mut Binder,
    inner: &Expr,
    output: &[OutputColumn],
    leaves: &[&[OutputColumn]],
    pos: Option<u32>,
) -> Result<usize> {
    let (name, qualified) = match inner {
        Expr::Identifier(id) => (b.ident(id), false),
        Expr::CompoundIdentifier(parts) => match parts.last() {
            Some(id) => (b.ident(id), true),
            None => return Err(diag::setop_order_by_expression(pos)),
        },
        _ => return Err(diag::setop_order_by_expression(pos)),
    };
    let matches: Vec<usize> = output.iter().enumerate().filter(|(_, c)| c.name == name).map(|(i, _)| i).collect();
    match matches.as_slice() {
        [] if qualified => Err(diag::setop_order_by_expression(pos)),
        [] => Err(setop_missing_column(&name, leaves, pos)),
        [one] => Ok(*one),
        _ => Err(diag::output_name_ambiguous("ORDER BY", &name, pos)),
    }
}

/// PG `errorMissingColumn` for an unqualified ORDER BY name of a set operation: the leaves are
/// range-table entries `*SELECT* N` (numbered from 1 in left-to-right order), and a leaf column
/// with that name explains why the name is not usable here.
fn setop_missing_column(name: &str, leaves: &[&[OutputColumn]], pos: Option<u32>) -> PgError {
    let base = diag::undefined_column(None, name, pos);
    let holders: Vec<usize> =
        leaves.iter().enumerate().filter(|(_, cols)| cols.iter().any(|c| c.name == name)).map(|(i, _)| i + 1).collect();
    match holders.as_slice() {
        [] => base,
        [one] => base.with_detail(format!(
            "There is a column named \"{name}\" in table \"*SELECT* {one}\", but it cannot be referenced from this part of the query."
        )),
        _ => base
            .with_detail(format!(
                "There are columns named \"{name}\", but they are in tables that cannot be referenced from this part of the query."
            ))
            .with_hint("Try using a table-qualified name."),
    }
}

/// Bind a LIMIT / OFFSET / FETCH count, coerced to int8. A NULL constant means no limit.
fn bind_count_expr(b: &mut Binder, e: &Expr, ec: ExprCtx, what: &str) -> Result<Option<BoundExpr>> {
    let pos = b.pos(e);
    let bound = bind_expr(b, e, ec)?;
    let coerced = coerce_to_specific(b, &BoundArg::new(bound, pos), TypeId::INT8, what)?;
    if matches!(coerced.kind, ExprKind::Const(Datum::Null)) {
        Ok(None)
    } else {
        Ok(Some(coerced))
    }
}

/// DISTINCT ON prefix rule (PG `transformDistinctOnClause`). `on` = target indexes of the DISTINCT ON
/// expressions in written order, `sort` = target indexes of the ORDER BY keys in order. Ok when the
/// ORDER BY keys that match DISTINCT ON form a leading run and every DISTINCT ON expression is either
/// already a sort key or can follow the sort keys. `Err(j)` names the offending DISTINCT ON expression.
fn check_distinct_on_prefix(on: &[usize], sort: &[usize]) -> std::result::Result<(), usize> {
    let mut skipped = false;
    for &s in sort {
        match on.iter().position(|&o| o == s) {
            Some(j) => {
                if skipped {
                    return Err(j);
                }
            }
            None => skipped = true,
        }
    }
    for (j, &o) in on.iter().enumerate() {
        if sort.contains(&o) {
            continue;
        }
        if skipped {
            return Err(j);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Error builders (PG 18.6 wording)
// ---------------------------------------------------------------------------------------------

/// 42601 `non-integer constant in ORDER BY` (`clause` = ORDER BY | DISTINCT ON | GROUP BY).
fn non_integer_constant(clause: &str, pos: Option<u32>) -> PgError {
    diag::syntax(format!("non-integer constant in {clause}"), pos)
}

/// 42883 `could not identify an ordering operator for type X` + HINT (parse_oper.c).
fn no_ordering_op(type_name: String, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify an ordering operator for type {type_name}"))
            .with_hint("Use an explicit ordering operator or modify the query."),
        pos,
    )
}

/// 42883 `could not identify an equality operator for type X` (parse_oper.c).
fn no_equality_op(type_name: String, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify an equality operator for type {type_name}")),
        pos,
    )
}

/// 42809 `operator X is not a valid ordering operator` + HINT (parse_clause.c, USING form).
fn invalid_ordering_op(op: &str, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("operator {op} is not a valid ordering operator"))
            .with_hint("Ordering operators must be \"<\" or \">\" members of btree operator families."),
        pos,
    )
}

/// 2201W `row count cannot be null in FETCH FIRST ... WITH TIES clause`.
fn with_ties_null_error() -> PgError {
    PgError::new(
        SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
        "row count cannot be null in FETCH FIRST ... WITH TIES clause",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn parse_expr_text(sql: &str) -> Expr {
        let dialect = PostgreSqlDialect {};
        Parser::new(&dialect).try_with_sql(sql).expect("test SQL parses").parse_expr().expect("test expr parses")
    }

    #[test]
    fn integer_constants() {
        assert_eq!(int_constant(&parse_expr_text("3")), Some(IntConst::Integer(3)));
        assert_eq!(int_constant(&parse_expr_text("-1")), Some(IntConst::Integer(-1)));
        assert_eq!(int_constant(&parse_expr_text("-2147483648")), Some(IntConst::Integer(-2147483648)));
        assert_eq!(int_constant(&parse_expr_text("2147483648")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("'a'")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("1.5")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("NULL")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("$1")), None);
        assert_eq!(int_constant(&parse_expr_text("a")), None);
        assert_eq!(int_constant(strip_nested(&parse_expr_text("(2)"))), Some(IntConst::Integer(2)));
    }

    #[test]
    fn default_null_ordering() {
        assert!(!nulls_first_for(None, false));
        assert!(nulls_first_for(None, true));
        assert!(!nulls_first_for(Some(false), true));
        assert!(nulls_first_for(Some(true), false));
    }

    #[test]
    fn distinct_on_prefix_rule() {
        assert_eq!(check_distinct_on_prefix(&[0], &[]), Ok(()));
        assert_eq!(check_distinct_on_prefix(&[0], &[0, 1]), Ok(()));
        assert_eq!(check_distinct_on_prefix(&[0], &[1, 0]), Err(0));
        assert_eq!(check_distinct_on_prefix(&[0, 1], &[0]), Ok(()));
        assert_eq!(check_distinct_on_prefix(&[0], &[1]), Err(0));
        assert_eq!(check_distinct_on_prefix(&[2, 0], &[2, 0]), Ok(()));
    }

    #[test]
    fn error_texts() {
        let e = no_ordering_op("json".to_string(), Some(9));
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "could not identify an ordering operator for type json");
        assert_eq!(e.hint.as_deref(), Some("Use an explicit ordering operator or modify the query."));
        assert_eq!(e.position, Some(9));

        let e = no_equality_op("json".to_string(), None);
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "could not identify an equality operator for type json");

        let e = invalid_ordering_op("~~", None);
        assert_eq!(e.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(e.message, "operator ~~ is not a valid ordering operator");

        assert_eq!(non_integer_constant("ORDER BY", Some(10)).message, "non-integer constant in ORDER BY");
        assert_eq!(non_integer_constant("DISTINCT ON", None).message, "non-integer constant in DISTINCT ON");
        assert_eq!(
            diag::position_not_in_select_list("ORDER BY", 3, None).message,
            "ORDER BY position 3 is not in select list"
        );
        assert_eq!(
            with_ties_null_error().message,
            "row count cannot be null in FETCH FIRST ... WITH TIES clause"
        );
        assert_eq!(parse_int_text("7", false), IntConst::Integer(7));
        assert_eq!(parse_int_text("1_000", false), IntConst::Integer(1000));
    }

    #[test]
    fn merge_collation_follows_pg_strength_rules() {
        const C: Oid = 950;
        const POSIX: Oid = 951;
        let def = CollState::Implicit(oids::DEFAULT_COLLATION);
        // Two different non-default implicit collations conflict (PG COLLATE_CONFLICT).
        assert_eq!(merge_collation(CollState::Implicit(C), CollState::Implicit(POSIX)), CollState::Conflict);
        // Non-default implicit beats the default collation.
        assert_eq!(merge_collation(def, CollState::Implicit(C)), CollState::Implicit(C));
        // An explicit COLLATE on one arm resolves the conflict.
        assert_eq!(
            merge_collation(CollState::Conflict, CollState::Explicit(C)),
            CollState::Explicit(C)
        );
        assert_eq!(merge_collation(CollState::Implicit(C), CollState::Nothing), CollState::Implicit(C));
    }

    /// PG `errorMissingColumn` over the set-operation leaves: the name is in leaf 2 only.
    #[test]
    fn setop_missing_column_detail_names_the_leaf_holding_it() {
        let col = |name: &str| OutputColumn { name: name.to_string(), ty: TypeId::INT8, origin: None };
        let (left, right) = ([col("q1")], [col("q2")]);
        let leaves: Vec<&[OutputColumn]> = vec![&left, &right];
        let e = setop_missing_column("q2", &leaves, None);
        assert_eq!(e.message, "column \"q2\" does not exist");
        assert_eq!(
            e.detail.as_deref(),
            Some("There is a column named \"q2\" in table \"*SELECT* 2\", but it cannot be referenced from this part of the query.")
        );
        assert_eq!(e.hint, None);
        let plain = setop_missing_column("zz", &leaves, None);
        assert_eq!(plain.detail, None);
    }
}
