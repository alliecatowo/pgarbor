//! UNION / INTERSECT / EXCEPT (SQL-23). PG references: `analyze.c` (`transformSetOperationStmt`,
//! `transformSetOperationTree`, `determineRecursiveColTypes`, `coerce_setop_columns`/
//! `select_common_type`/`select_common_typmod` use), `parse_coerce.c`.
//!
//! `bind_set_operation(b, op, quantifier, left, right, qctx)`:
//! 1. Bind both sides as independent queries (`select::bind_query` on a synthesized `Query`, or the
//!    block binder for `SetExpr::Select`); the sides see the OUTER scopes but not each other;
//!    parenthesized sides keep their own ORDER BY/LIMIT.
//! 2. Column counts must match: 42601 `each UNION query must have the same number of columns`
//!    (`INTERSECT` / `EXCEPT` likewise; `diag::setop_column_count`), position = the first column of
//!    the offending side.
//! 3. Per column: `coerce::coerce_to_common([l_i, r_i], "UNION"|"INTERSECT"|"EXCEPT")`
//!    (`UNION types integer and text cannot be matched`, 42804, `diag::setop_type_mismatch`);
//!    all-unknown columns resolve to text. Insert casts into each child's output: for a SELECT body
//!    wrap the target expression; for VALUES coerce the cells; for a nested set operation re-type its
//!    `types` and cast through an enclosing projection (build a `Subquery` SELECT over it if needed).
//!    Typmods: `select_common_typmod` keeps a typmod only when both sides agree.
//! 4. Result: `BoundQuery { body: SetOp(SetOpBody { op, all: quantifier == All, left, right, types }),
//!    output: one OutputColumn per common column named after the LEFT child's names (origin None),
//!    ctes: [], order_by: [] , limit: None }` — the caller (`select::bind_query`) attaches ORDER BY /
//!    LIMIT of the enclosing query.
//! 5. Quantifiers: `ALL` -> all = true; `DISTINCT`/none -> false; `BY NAME`/`ALL BY NAME` (DuckDB) ->
//!    42601. Operators: `Union`, `Intersect`, `Except`; `Minus` -> 42601.
//! 6. Recursive CTE support: `cte::bind_with` calls [`bind_recursive_union`] with the non-recursive
//!    term already typed; the recursive term's columns are coerced to the non-recursive term's types
//!    (not the other way): mismatch -> 42804 `recursive query "x" column 1 has type integer in
//!    non-recursive term but type numeric overall` HINT `Cast the output of the non-recursive term to
//!    the correct type.`
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::TypeId;
use sqlparser::ast::{Query, SetExpr, SetOperator, SetQuantifier};

use super::coerce;
use super::context::{Binder, BoundArg, SET_OPERATION_FRAME};
use super::order;
use super::rule_walk;
use super::scope::ScopeKind;
use super::select::{self, QueryCtx};
use super::values;
use crate::diag;
use crate::ir::{
    AccessNeeded, BoundExpr, BoundQuery, BoundSelect, CoercionForm, ExprKind, FromItem, OutputColumn, QueryBody,
    RangeColumn, RangeEntry, RangeKind, SetOpBody, SetOpKind, TargetEntry,
};

/// Operator kind and its PG keyword (`Minus` is not PostgreSQL: syntax error).
fn operator_kind(op: &SetOperator) -> Result<(SetOpKind, &'static str)> {
    match op {
        SetOperator::Union => Ok((SetOpKind::Union, "UNION")),
        SetOperator::Intersect => Ok((SetOpKind::Intersect, "INTERSECT")),
        SetOperator::Except => Ok((SetOpKind::Except, "EXCEPT")),
        SetOperator::Minus => Err(PgError::syntax("syntax error at or near \"MINUS\"", None)),
    }
}

/// `ALL` keeps duplicates; no quantifier or `DISTINCT` removes them. The `BY NAME` forms are not
/// PostgreSQL syntax.
fn quantifier_all(quantifier: &SetQuantifier) -> Result<bool> {
    match quantifier {
        SetQuantifier::All => Ok(true),
        SetQuantifier::Distinct | SetQuantifier::None => Ok(false),
        SetQuantifier::ByName | SetQuantifier::AllByName | SetQuantifier::DistinctByName => {
            Err(PgError::syntax("syntax error at or near \"BY\"", None))
        }
    }
}

/// Source position of the first column of a query expression (error position for column counts).
fn first_column_pos(b: &Binder, set: &SetExpr) -> Option<u32> {
    match set {
        SetExpr::Select(sel) => sel.projection.first().and_then(|item| b.pos(item)),
        SetExpr::Values(v) => v.rows.first().and_then(|row| row.content.first()).and_then(|e| b.pos(e)),
        SetExpr::Query(q) => first_column_pos(b, &q.body),
        SetExpr::SetOperation { left, .. } => first_column_pos(b, left),
        _ => None,
    }
}

/// Source positions of the `width` output columns of a query expression, read from the AST. Only
/// an unexpanded select list (no `*`) or the first VALUES row gives per-column positions; anything
/// else reports `None` rather than a wrong position.
pub(super) fn column_positions(b: &Binder, set: &SetExpr, width: usize) -> Vec<Option<u32>> {
    match set {
        SetExpr::Select(sel) if sel.projection.len() == width => {
            sel.projection.iter().map(|item| b.pos(item)).collect()
        }
        SetExpr::Values(v) => match v.rows.first() {
            Some(row) if row.content.len() == width => row.content.iter().map(|e| b.pos(e)).collect(),
            _ => vec![None; width],
        },
        SetExpr::Query(q) => column_positions(b, &q.body, width),
        SetExpr::SetOperation { left, .. } => column_positions(b, left, width),
        _ => vec![None; width],
    }
}

/// Context for the two sides: unknown output literals stay unknown so that the set operation can
/// coerce them to the other side's type.
fn child_ctx() -> QueryCtx {
    QueryCtx { keep_unknown_outputs: true, ..QueryCtx::default() }
}

/// A `Query` whose body is `body` and which has no clauses of its own (used to hand a bare set
/// expression to `select::bind_query`).
fn synth_query(body: &SetExpr) -> Query {
    Query {
        with: None,
        body: Box::new(body.clone()),
        order_by: None,
        limit_clause: None,
        fetch: None,
        locks: Vec::new(),
        for_clause: None,
        settings: None,
        format_clause: None,
        pipe_operators: Vec::new(),
    }
}

/// A bound query with no CTEs, ORDER BY, LIMIT, OFFSET or locking clause.
fn plain_query(body: QueryBody, output: Vec<OutputColumn>) -> BoundQuery {
    BoundQuery {
        ctes: Vec::new(),
        body,
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    }
}

/// Put `query` under a [`derived_select`] in place.
pub(super) fn wrap_in_select(query: &mut BoundQuery) -> Result<()> {
    let empty = plain_query(QueryBody::Select(Box::new(BoundSelect::empty())), Vec::new());
    *query = derived_select(std::mem::replace(query, empty))?;
    Ok(())
}

/// Bind one side of a set operation as an independent query.
fn bind_child(b: &mut Binder, set: &SetExpr) -> Result<BoundQuery> {
    match set {
        SetExpr::Select(sel) => {
            let block = select::bind_select_block(b, sel, &[], true, &[])?;
            Ok(plain_query(QueryBody::Select(Box::new(block.select)), block.output))
        }
        SetExpr::Values(v) => {
            let bound = select::with_scope(b, ScopeKind::Empty, |b| values::bind_values_body(b, v, None))?;
            let output = values::values_output_columns(&bound, &[]);
            Ok(plain_query(QueryBody::Values(bound), output))
        }
        SetExpr::SetOperation { op, set_quantifier, left, right } => {
            bind_set_operation(b, op, set_quantifier, left, right, &child_ctx())
        }
        SetExpr::Query(q) => {
            select::refuse_locks_in_set_operation(&q.locks)?;
            select::bind_query_in_parens(b, q, &child_ctx())
        }
        other => select::bind_query(b, &synth_query(other), &child_ctx()),
    }
}

/// Bind both sides, left first.
fn bind_children(b: &mut Binder, left: &SetExpr, right: &SetExpr) -> Result<(BoundQuery, BoundQuery)> {
    let l = bind_child(b, left)?;
    let r = bind_child(b, right)?;
    Ok((l, r))
}

/// A nested set operation has no target list to cast, so it is put under a derived SELECT. Other
/// bodies are returned unchanged.
fn wrap_set_operation(child: BoundQuery) -> Result<BoundQuery> {
    if matches!(child.body, QueryBody::SetOp(_)) { derived_select(child) } else { Ok(child) }
}

/// Undo [`derived_select`] when its target list still only reads the columns of the query under it.
fn unwrap_uncast(query: &mut BoundQuery) -> Result<()> {
    let QueryBody::Select(sel) = &mut query.body else { return Ok(()) };
    let uncast = sel.target_list.iter().enumerate().all(|(i, t)| {
        matches!(&t.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && usize::try_from(c.attnum).is_ok_and(|n| n == i + 1))
    });
    if !uncast {
        return Ok(());
    }
    let Some(RangeEntry { kind: RangeKind::Subquery { query: mut child }, .. }) = sel.range_table.pop() else {
        return Err(PgError::internal("set operation: derived SELECT lost its query"));
    };
    rule_walk::walk_query(&mut child, 1, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind {
            if c.levels_up > depth {
                c.levels_up -= 1;
            }
        }
        Ok(false)
    })?;
    *query = *child;
    Ok(())
}

/// `SELECT #1.c1, .., #1.cN FROM (<child>) unnamed_subquery`: the rows of `child` with a target list,
/// whose entries can be cast like those of any SELECT body. `child` moves one query level down, away
/// from the queries around it.
fn derived_select(mut child: BoundQuery) -> Result<BoundQuery> {
    rule_walk::walk_query(&mut child, 1, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind {
            if c.levels_up >= depth {
                c.levels_up += 1;
            }
        }
        Ok(false)
    })?;
    let output = child.output.clone();
    let target_list: Vec<TargetEntry> = child
        .output
        .iter()
        .enumerate()
        .map(|(i, col)| TargetEntry {
            expr: BoundExpr::column(0, 1, i16::try_from(i + 1).unwrap_or(i16::MAX), col.ty),
            name: col.name.clone(),
            junk: false,
            origin: None,
        })
        .collect();
    let columns: Vec<RangeColumn> = child
        .output
        .iter()
        .map(|col| RangeColumn { name: col.name.clone(), ty: col.ty, dropped: false, mark: Default::default() })
        .collect();
    let mut select = BoundSelect::empty();
    select.range_table.push(RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(child) },
        alias: "unnamed_subquery".to_string(),
        columns,
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    });
    select.from.push(FromItem::Range(1));
    select.target_list = target_list;
    Ok(plain_query(QueryBody::Select(Box::new(select)), output))
}

/// Index into `target_list` of the `i`-th non-junk entry.
fn visible_index(sel: &BoundSelect, i: usize) -> Result<usize> {
    sel.target_list
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.junk)
        .nth(i)
        .map(|(idx, _)| idx)
        .ok_or_else(|| PgError::internal("set operation: missing output column"))
}

/// The expression of output column `i` of a child, for the common-type decision. A SELECT body
/// gives its real expression (it is written back by [`write_column`]); a VALUES body gives a typed
/// placeholder because its cells are cast individually later.
fn column_rep(child: &mut BoundQuery, i: usize) -> Result<BoundExpr> {
    match &mut child.body {
        QueryBody::Select(sel) => {
            let idx = visible_index(&**sel, i)?;
            let target = sel
                .target_list
                .get_mut(idx)
                .ok_or_else(|| PgError::internal("set operation: missing target entry"))?;
            let placeholder = BoundExpr::null(target.expr.ty);
            Ok(std::mem::replace(&mut target.expr, placeholder))
        }
        QueryBody::Values(v) => {
            let ty = v
                .types
                .get(i)
                .copied()
                .ok_or_else(|| PgError::internal("set operation: missing VALUES column type"))?;
            Ok(BoundExpr::null(ty))
        }
        QueryBody::SetOp(_) => Err(PgError::internal("set operation: child was not wrapped")),
    }
}

/// Store the coerced column `i` into a child and retype the child's output column to `ty`. For a
/// SELECT body `expr` replaces the target expression; for VALUES every cell is cast to `ty`
/// (`expr` is then only the decision placeholder and is not used).
fn write_column(
    b: &mut Binder,
    child: &mut BoundQuery,
    i: usize,
    expr: BoundExpr,
    ty: TypeId,
    op: &str,
) -> Result<()> {
    match &mut child.body {
        QueryBody::Select(sel) => {
            let idx = visible_index(&**sel, i)?;
            let target = sel
                .target_list
                .get_mut(idx)
                .ok_or_else(|| PgError::internal("set operation: missing target entry"))?;
            target.expr = expr;
        }
        QueryBody::Values(v) => {
            for row in v.rows.iter_mut() {
                let slot = row
                    .get_mut(i)
                    .ok_or_else(|| PgError::internal("set operation: VALUES row is too short"))?;
                if slot.ty == ty {
                    continue;
                }
                let from_ty = slot.ty;
                let cell = std::mem::replace(&mut *slot, BoundExpr::null(ty));
                let coerced =
                    coerce::try_coerce(b, &BoundArg::new(cell, None), ty, CastContext::Implicit, CoercionForm::Implicit)?;
                match coerced {
                    Some(e) => *slot = e,
                    None => {
                        return Err(diag::setop_type_mismatch(op, &b.type_name(from_ty), &b.type_name(ty), None));
                    }
                }
            }
            let slot = v
                .types
                .get_mut(i)
                .ok_or_else(|| PgError::internal("set operation: missing VALUES column type"))?;
            *slot = ty;
        }
        QueryBody::SetOp(_) => return Err(PgError::internal("set operation: child was not wrapped")),
    }
    let col = child
        .output
        .get_mut(i)
        .ok_or_else(|| PgError::internal("set operation: missing output column"))?;
    col.ty = ty;
    col.origin = None;
    Ok(())
}

/// Bind `left <op> right` (module docs).
pub fn bind_set_operation(
    b: &mut Binder,
    op: &SetOperator,
    quantifier: &SetQuantifier,
    left: &SetExpr,
    right: &SetExpr,
    qctx: &QueryCtx,
) -> Result<BoundQuery> {
    // Set operations always resolve their unknown columns (to the other side's type, or text), so
    // the caller's `keep_unknown_outputs` does not change them.
    let _ = qctx;
    // PG gram.y rejects INTO on any operand after the first SELECT at parse time, before the
    // operands are analyzed, so this check runs before the left side is bound.
    if let SetExpr::Select(sel) = right {
        if let Some(into) = &sel.into {
            let pos = into.targets.first().and_then(|t| b.pos(t));
            return Err(diag::syntax("INTO is only allowed on first SELECT of UNION/INTERSECT/EXCEPT", pos));
        }
    }
    let (kind, word) = operator_kind(op)?;
    let all = quantifier_all(quantifier)?;

    b.enter(SET_OPERATION_FRAME)?;
    let bound = bind_children(b, left, right);
    b.leave(SET_OPERATION_FRAME);
    let (l, r) = bound?;

    let width = l.width();
    if width != r.width() {
        return Err(diag::setop_column_count(word, first_column_pos(b, right)));
    }
    let lpos = column_positions(b, left, width);
    let rpos = column_positions(b, right, width);

    let nested = [matches!(l.body, QueryBody::SetOp(_)), matches!(r.body, QueryBody::SetOp(_))];
    let mut l = wrap_set_operation(l)?;
    let mut r = wrap_set_operation(r)?;
    let mut types: Vec<TypeId> = Vec::with_capacity(width);
    for i in 0..width {
        if !(all && kind == SetOpKind::Union) {
            order::check_setop_column_collation(b, &l, &r, i, rpos.get(i).copied().flatten())?;
        }
        let lrep = column_rep(&mut l, i)?;
        let rrep = column_rep(&mut r, i)?;
        let args = vec![
            BoundArg::new(lrep, lpos.get(i).copied().flatten()),
            BoundArg::new(rrep, rpos.get(i).copied().flatten()),
        ];
        let (mut exprs, common) = coerce::coerce_to_common(b, args, word)?;
        let rexpr = exprs.pop().ok_or_else(|| PgError::internal("set operation: missing coerced column"))?;
        let lexpr = exprs.pop().ok_or_else(|| PgError::internal("set operation: missing coerced column"))?;
        write_column(b, &mut l, i, lexpr, common, word)?;
        write_column(b, &mut r, i, rexpr, common, word)?;
        // Duplicate elimination (UNION/INTERSECT/EXCEPT without ALL) needs an equality operator
        // for the column type (PG reports it at the left column).
        if !all {
            order::require_equality_op(b, common, lpos.get(i).copied().flatten())?;
        }
        types.push(common);
    }

    // A nested operation whose columns needed no cast stays as written.
    for (child, nested) in [(&mut l, nested[0]), (&mut r, nested[1])] {
        if nested {
            unwrap_uncast(child)?;
        }
    }

    // Output names come from the LEFT side (PG `transformSetOperationTree`).
    let output: Vec<OutputColumn> = l
        .output
        .iter()
        .zip(types.iter())
        .map(|(col, ty)| OutputColumn { name: col.name.clone(), ty: *ty, origin: None })
        .collect();
    let body = QueryBody::SetOp(SetOpBody {
        op: kind,
        all,
        left: Box::new(l),
        right: Box::new(r),
        types, collations: Vec::new() });
    Ok(plain_query(body, output))
}

/// Combine an already bound non-recursive term with the recursive term for `WITH RECURSIVE`
/// (module docs item 6). `cte_name` is used in the error messages.
pub fn bind_recursive_union(
    b: &mut Binder,
    cte_name: &str,
    non_recursive: BoundQuery,
    recursive: BoundQuery,
    (non_recursive_ast, recursive_ast): (&SetExpr, &SetExpr),
    all: bool,
) -> Result<BoundQuery> {
    let width = non_recursive.width();
    if width != recursive.width() {
        return Err(diag::setop_column_count("UNION", first_column_pos(b, recursive_ast)));
    }
    let positions = column_positions(b, recursive_ast, width);
    let type_positions = column_positions(b, non_recursive_ast, width);
    let nonrec = non_recursive;
    let mut rec = wrap_set_operation(recursive)?;
    let mut types: Vec<TypeId> = Vec::with_capacity(width);
    for i in 0..width {
        let ntype = nonrec
            .output
            .get(i)
            .map(|col| col.ty)
            .ok_or_else(|| PgError::internal("recursive union: missing non-recursive column"))?;
        let npos = column_positions(b, non_recursive_ast, width).get(i).copied().flatten();
        order::check_recursive_column_collation(b, cte_name, &nonrec, &rec, i, npos)?;
        let rrep = column_rep(&mut rec, i)?;
        // PG `select_common_typmod`: a typmod holds only if both terms have this type and typmod.
        // An anonymous record's typmod only numbers its row shape.
        let same_typmod = rrep.type_id() == ntype || matches!(ntype.oid, 2249 | 2287);
        let args = vec![BoundArg::new(BoundExpr::null(ntype), None), BoundArg::new(rrep, positions.get(i).copied().flatten())];
        let (mut exprs, common) = coerce::coerce_to_common(b, args, "UNION")?;
        if common.oid != ntype.oid || (ntype.typmod >= 0 && !same_typmod) {
            let mut error = PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "recursive query \"{cte_name}\" column {} has type {} in non-recursive term but type {} overall",
                    i + 1,
                    b.type_name_typmod(ntype),
                    b.type_name(if same_typmod { common } else { TypeId::of(common.oid) })
                ),
            )
            .with_hint("Cast the output of the non-recursive term to the correct type.");
            error.position = type_positions.get(i).copied().flatten();
            return Err(error);
        }
        let rexpr = exprs.pop().ok_or_else(|| PgError::internal("recursive union: missing coerced column"))?;
        write_column(b, &mut rec, i, rexpr, ntype, "UNION")?;
        types.push(ntype);
    }

    let output: Vec<OutputColumn> = nonrec
        .output
        .iter()
        .zip(types.iter())
        .map(|(col, ty)| OutputColumn { name: col.name.clone(), ty: *ty, origin: None })
        .collect();
    let body = QueryBody::SetOp(SetOpBody {
        op: SetOpKind::Union,
        all,
        left: Box::new(nonrec),
        right: Box::new(rec),
        types, collations: Vec::new() });
    Ok(plain_query(body, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{BoundValues, SetOpBody};

    fn leaf(ncols: usize) -> BoundQuery {
        let output: Vec<OutputColumn> = (0..ncols)
            .map(|i| OutputColumn { name: format!("c{}", i + 1), ty: TypeId::BOOL, origin: None })
            .collect();
        let types = vec![TypeId::BOOL; ncols];
        plain_query(QueryBody::Values(BoundValues { rows: Vec::new(), types }), output)
    }

    #[test]
    fn operators_map_to_kinds() {
        assert!(matches!(operator_kind(&SetOperator::Union), Ok((SetOpKind::Union, "UNION"))));
        assert!(matches!(operator_kind(&SetOperator::Intersect), Ok((SetOpKind::Intersect, "INTERSECT"))));
        assert!(matches!(operator_kind(&SetOperator::Except), Ok((SetOpKind::Except, "EXCEPT"))));
        assert!(operator_kind(&SetOperator::Minus).is_err());
    }

    #[test]
    fn quantifiers_map_to_all_flag() {
        assert!(matches!(quantifier_all(&SetQuantifier::All), Ok(true)));
        assert!(matches!(quantifier_all(&SetQuantifier::Distinct), Ok(false)));
        assert!(matches!(quantifier_all(&SetQuantifier::None), Ok(false)));
        assert!(quantifier_all(&SetQuantifier::ByName).is_err());
        assert!(quantifier_all(&SetQuantifier::AllByName).is_err());
        assert!(quantifier_all(&SetQuantifier::DistinctByName).is_err());
    }

    #[test]
    fn plain_child_is_not_wrapped() {
        let q = wrap_set_operation(leaf(2)).unwrap();
        assert!(matches!(q.body, QueryBody::Values(_)));
        assert_eq!(q.output.len(), 2);
    }

    #[test]
    fn nested_set_operation_is_wrapped_in_derived_select() {
        let output = leaf(2).output;
        let inner = plain_query(
            QueryBody::SetOp(SetOpBody {
                op: SetOpKind::Union,
                all: false,
                left: Box::new(leaf(2)),
                right: Box::new(leaf(2)),
                types: vec![TypeId::BOOL; 2], collations: Vec::new() }),
            output,
        );
        let wrapped = wrap_set_operation(inner).unwrap();
        match &wrapped.body {
            QueryBody::Select(sel) => {
                assert_eq!(sel.target_list.len(), 2);
                assert_eq!(sel.range_table.len(), 1);
                assert_eq!(sel.from.len(), 1);
            }
            _ => assert!(false, "expected a derived SELECT"),
        }
        assert_eq!(wrapped.output.len(), 2);
        assert_eq!(wrapped.output[1].name, "c2");
    }

    #[test]
    fn visible_index_skips_junk_entries() {
        let mut sel = BoundSelect::empty();
        for (i, junk) in [false, true, false].into_iter().enumerate() {
            sel.target_list.push(TargetEntry {
                expr: BoundExpr::null(TypeId::BOOL),
                name: format!("c{i}"),
                junk,
                origin: None,
            });
        }
        assert_eq!(visible_index(&sel, 0).ok(), Some(0));
        assert_eq!(visible_index(&sel, 1).ok(), Some(2));
        assert!(visible_index(&sel, 2).is_err());
    }
}
