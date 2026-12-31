//! `VALUES (...), (...)` lists (SQL-24). PG references: `analyze.c` (`transformValuesClause`,
//! `transformInsertStmt` for the INSERT variant), `parse_coerce.c`.
//!
//! * Every row must have the same number of expressions: 42601 `VALUES lists must all be the same
//!   length` (`diag::values_length_mismatch`, position = first surplus expression of the offending row).
//! * Cells are bound with `ExprCtx::values()` (no aggregates/windows/SRFs/columns of this query:
//!   a column reference is 42703; outer references allowed in sub-selects).
//! * Per column: `coerce::coerce_to_common(cells, "VALUES")` ; all-unknown columns are text;
//!   `types[i]` = the common type. A standalone `VALUES (1),(2.5)` has columns `column1`, ... of type
//!   numeric.
//! * `DEFAULT` in a VALUES list is legal ONLY as an INSERT source (`InsertTarget` given): produces
//!   `ExprKind::SetToDefault{attnum}` for the matching target column and the column's own type; elsewhere
//!   42601 `DEFAULT is not allowed in this context`.
//! * INSERT source mode: cells are NOT unified into a common type per column; each cell is
//!   assignment-coerced directly to its target column type (`coerce::coerce_assignment`) — PG's
//!   `transformInsertStmt` does the same for a single-row/multi-row VALUES. The caller passes
//!   `insert_targets`.
use pgarbor_common::Result;
use pgarbor_types::{oids, Datum, TypeId};
use sqlparser::ast::{Expr, SelectItemQualifiedWildcardKind, UnaryOperator, Value, Values};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr;
use super::expr_misc;
use super::target;
use crate::diag;
use crate::ir::{BoundExpr, BoundValues, ExprKind, OutputColumn};

/// Target column description for INSERT ... VALUES.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct InsertTargetCol {
    pub attnum: i16,
    pub name: String,
    pub ty: TypeId,
    /// Source position of the column name in the INSERT column list (`None` for an implicit list).
    pub pos: Option<u32>,
    /// `Some` when the cell assigns into a part of the column (`INSERT (a[1]) ..`): it is coerced with
    /// the subscript/field wording (see `insert_target::coerce_indirect`). `ty` is then the part's type.
    pub indirect: Option<Indirect>,
}

/// What an indirected INSERT cell assigns into: decides the coercion error wording, and `pos` is the
/// position of the column entry, where PG reports that error.
#[derive(Clone, Debug, PartialEq)]
pub struct Indirect {
    pub kind: IndirectKind,
    pub pos: Option<u32>,
}

/// The part an indirected INSERT cell assigns into.
#[derive(Clone, Debug, PartialEq)]
pub enum IndirectKind {
    /// An array element or slice.
    Element,
    /// A composite field of this name.
    Field(String),
}

/// Bind a VALUES list. `insert_targets`: `Some` when this VALUES is an INSERT source (then rows must
/// have exactly that many cells: 42601 `INSERT has more expressions than target columns` /
/// `INSERT has more target columns than expressions`) and cells are assignment-coerced.
pub fn bind_values_body(b: &mut Binder, values: &Values, insert_targets: Option<&[InsertTargetCol]>) -> Result<BoundValues> {
    match insert_targets {
        Some(targets) => bind_insert_source(b, values, targets),
        None => bind_standalone(b, values),
    }
}

/// Output columns of a standalone VALUES: `column1`, `column2`, ... (or the given aliases).
pub fn values_output_columns(values: &BoundValues, aliases: &[String]) -> Vec<OutputColumn> {
    values
        .types
        .iter()
        .enumerate()
        .map(|(i, ty)| OutputColumn {
            name: aliases.get(i).cloned().unwrap_or_else(|| format!("column{}", i + 1)),
            ty: *ty,
            origin: None,
        })
        .collect()
}

/// True when `ty` is a composite (row) type, or a domain over one: the only targets a ROW literal is
/// field-coerced into (PG `coerce_record_to_complex` looks through the domain to its base).
fn is_composite_type(b: &Binder, ty: TypeId) -> bool {
    let env: &dyn pgarbor_types::TypeEnv = b.env;
    let base = pgarbor_types::registry::base_type(env, ty.oid);
    env.type_info(base).is_some_and(|t| t.typtype == b'c')
}

/// `DEFAULT` as sqlparser produces it in expression position: an unquoted identifier spelled
/// `DEFAULT` in any case. A quoted `"DEFAULT"` is an ordinary column reference.
fn is_default_keyword(e: &Expr) -> bool {
    matches!(e, Expr::Identifier(id) if id.quote_style.is_none() && id.value.eq_ignore_ascii_case("DEFAULT"))
}

/// Bind one cell where `DEFAULT` is not allowed (standalone VALUES): PG `transformExpressionList`
/// with `allow_default = false` raises 42601 at the keyword (`parse_expr.c`, `T_SetToDefault`).
fn bind_plain_cell(b: &mut Binder, e: &Expr) -> Result<BoundArg> {
    if is_default_keyword(e) {
        return Err(diag::syntax("DEFAULT is not allowed in this context", b.pos(e)));
    }
    expr::bind_arg(b, e, ExprCtx::values())
}

/// The columns a `t.*` cell expands to (PG `transformExpressionList` expands `A_Star` in VALUES
/// rows, including a PL/pgSQL record such as `NEW.*`). `None` for any other expression.
fn expand_cell(b: &mut Binder, e: &Expr) -> Result<Option<Vec<BoundArg>>> {
    let Expr::QualifiedWildcard(name, _) = e else { return Ok(None) };
    let pos = b.qual(name)?.pos;
    let kind = SelectItemQualifiedWildcardKind::ObjectName(name.clone());
    let cols = target::bind_qualified_star(b, &kind, ExprCtx::values(), pos)?;
    Ok(Some(cols.into_iter().map(|(_, e)| BoundArg::new(e, pos)).collect()))
}

/// Number of values a VALUES row supplies once its `t.*` cells are expanded.
pub(super) fn row_width(b: &mut Binder, row: &[Expr]) -> Result<usize> {
    let mut width = 0;
    for e in row {
        width += expand_cell(b, e)?.map_or(1, |cols| cols.len());
    }
    Ok(width)
}

/// Standalone VALUES: bind row by row (each row's cells first, then the length check, as PG's
/// `transformValuesClause` does), then resolve each column's common type.
fn bind_standalone(b: &mut Binder, values: &Values) -> Result<BoundValues> {
    let mut cols: Vec<Vec<BoundArg>> = Vec::new();
    let mut width: Option<usize> = None;
    for row in &values.rows {
        let mut cells: Vec<BoundArg> = Vec::with_capacity(row.content.len());
        for e in &row.content {
            match expand_cell(b, e)? {
                Some(cols) => cells.extend(cols),
                None => cells.push(bind_plain_cell(b, e)?),
            }
        }
        // PG `exprLocation(sublist)`: the location of the first member of the offending row
        // (`nodeFuncs.c`, `T_List`).
        let first_pos = cells.first().and_then(|c| c.pos);
        if let Some(w) = width {
            if w != cells.len() {
                return Err(diag::values_length_mismatch(first_pos));
            }
        } else {
            width = Some(cells.len());
            cols = std::iter::repeat_with(|| Vec::with_capacity(values.rows.len())).take(cells.len()).collect();
        }
        for (c, arg) in cells.into_iter().enumerate() {
            if let Some(col) = cols.get_mut(c) {
                col.push(arg);
            }
        }
    }

    let nrows = values.rows.len();
    let ncols = cols.len();
    let mut rows: Vec<Vec<BoundExpr>> = std::iter::repeat_with(|| Vec::with_capacity(ncols)).take(nrows).collect();
    let mut types: Vec<TypeId> = Vec::with_capacity(ncols);
    for col in cols {
        let (exprs, ty) = coerce::coerce_to_common(b, col, "VALUES")?;
        types.push(ty);
        // `coerce_to_common` returns one expression per argument, in order: row r gets entry r.
        for (r, e) in exprs.into_iter().enumerate() {
            if let Some(row) = rows.get_mut(r) {
                row.push(e);
            }
        }
    }
    Ok(BoundValues { rows, types })
}

/// One cell of an INSERT source row. `DEFAULT` stays unbound until its target column is known.
enum Cell {
    Default(Option<u32>),
    Value(BoundArg),
}

impl Cell {
    fn pos(&self) -> Option<u32> {
        match self {
            Cell::Default(p) => *p,
            Cell::Value(arg) => arg.pos,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastColKind {
    Int2,
    Int4,
    Int8,
    Text,
    Bool,
    Slow,
}

fn classify_fast_col(target: &InsertTargetCol) -> FastColKind {
    if target.indirect.is_some() || target.ty.typmod != -1 {
        return FastColKind::Slow;
    }
    match target.ty.oid {
        oids::INT2 => FastColKind::Int2,
        oids::INT4 => FastColKind::Int4,
        oids::INT8 => FastColKind::Int8,
        oids::TEXT => FastColKind::Text,
        oids::BOOL => FastColKind::Bool,
        _ => FastColKind::Slow,
    }
}

#[inline]
fn parse_ascii_u64(s: &str) -> Option<u64> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 19 {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        let digit = b.wrapping_sub(b'0');
        if digit > 9 {
            return None;
        }
        val = val * 10 + u64::from(digit);
    }
    Some(val)
}

#[inline]
fn try_bind_fast_int4_text_row(row: &[Expr]) -> Option<Vec<BoundExpr>> {
    let [Expr::Value(v0), Expr::Value(v1)] = row else {
        return None;
    };
    let c0 = match &v0.value {
        Value::Number(s, false) => {
            let val = parse_ascii_u64(s)?;
            if val > i32::MAX as u64 {
                return None;
            }
            BoundExpr::constant(Datum::Int4(val as i32), TypeId::INT4)
        }
        Value::Null => BoundExpr::null(TypeId::INT4),
        _ => return None,
    };
    let c1 = match &v1.value {
        Value::SingleQuotedString(s) if !s.as_bytes().contains(&0) => {
            BoundExpr::constant(Datum::Text(s.clone()), TypeId::TEXT)
        }
        Value::Null => BoundExpr::null(TypeId::TEXT),
        _ => return None,
    };
    Some(vec![c0, c1])
}

fn try_bind_fast_insert_row(row: &[Expr], targets: &[InsertTargetCol], kinds: &[FastColKind]) -> Option<Vec<BoundExpr>> {
    if row.len() != targets.len() {
        return None;
    }
    let mut out = Vec::with_capacity(row.len());
    for ((expr, target), &kind) in row.iter().zip(targets.iter()).zip(kinds.iter()) {
        if kind == FastColKind::Slow {
            return None;
        }
        let bound = match expr {
            Expr::Value(v) => match &v.value {
                Value::Null => BoundExpr::null(target.ty),
                Value::Number(s, false) => {
                    let val = parse_ascii_u64(s)?;
                    match kind {
                        FastColKind::Int2 if let Ok(v) = i16::try_from(val) => {
                            BoundExpr::constant(Datum::Int2(v), TypeId::INT2)
                        }
                        FastColKind::Int4 if let Ok(v) = i32::try_from(val) => {
                            BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
                        }
                        FastColKind::Int8 if let Ok(v) = i64::try_from(val) => {
                            BoundExpr::constant(Datum::Int8(v), TypeId::INT8)
                        }
                        _ => return None,
                    }
                }
                Value::SingleQuotedString(s) if kind == FastColKind::Text && !s.as_bytes().contains(&0) => {
                    BoundExpr::constant(Datum::Text(s.as_str().into()), TypeId::TEXT)
                }
                Value::Boolean(val) if kind == FastColKind::Bool => {
                    BoundExpr::constant(Datum::Bool(*val), TypeId::BOOL)
                }
                _ => return None,
            },
            Expr::UnaryOp { op: UnaryOperator::Minus, expr: inner } => {
                let Expr::Value(v) = inner.as_ref() else { return None };
                let Value::Number(s, false) = &v.value else { return None };
                let mag = parse_ascii_u64(s)?;
                match kind {
                    FastColKind::Int2 if mag <= (i16::MAX as u64) + 1 => {
                        BoundExpr::constant(Datum::Int2(mag.wrapping_neg() as i16), TypeId::INT2)
                    }
                    FastColKind::Int4 if mag <= (i32::MAX as u64) + 1 => {
                        BoundExpr::constant(Datum::Int4(mag.wrapping_neg() as i32), TypeId::INT4)
                    }
                    FastColKind::Int8 if mag <= (i64::MAX as u64) + 1 => {
                        BoundExpr::constant(Datum::Int8(mag.wrapping_neg() as i64), TypeId::INT8)
                    }
                    _ => return None,
                }
            }
            _ if is_default_keyword(expr) => BoundExpr::new(ExprKind::SetToDefault { attnum: target.attnum }, target.ty),
            _ => return None,
        };
        out.push(bound);
    }
    Some(out)
}

fn bind_insert_row_slow(b: &mut Binder, row: &[Expr], targets: &[InsertTargetCol], ctx: ExprCtx) -> Result<Vec<BoundExpr>> {
    let mut cells: Vec<Cell> = Vec::with_capacity(row.len());
    for e in row {
        if let Some(cols) = expand_cell(b, e)? {
            cells.extend(cols.into_iter().map(Cell::Value));
        } else if is_default_keyword(e) {
            cells.push(Cell::Default(b.pos(e)));
        } else if let (Some(elems), Some(target)) = (expr_misc::row_literal_elems(e), targets.get(cells.len())) {
            // A ROW literal for a composite column keeps its unknown fields unknown so each one
            // is coerced to its field type (PG transformRowExpr + coerce_record_to_complex).
            if is_composite_type(b, target.ty) {
                let row_expr = expr_misc::bind_composite_row_literal(b, &elems, ctx)?;
                cells.push(Cell::Value(BoundArg::new(row_expr, b.pos(e))));
            } else {
                cells.push(Cell::Value(expr::bind_arg(b, e, ctx)?));
            }
        } else {
            cells.push(Cell::Value(expr::bind_arg(b, e, ctx)?));
        }
    }
    if cells.len() > targets.len() {
        // Position = first surplus expression (PG `exprLocation(list_nth(exprlist, icolumns))`).
        let pos = cells.get(targets.len()).and_then(Cell::pos);
        return Err(diag::insert_too_many_expressions(pos));
    }
    if cells.len() < targets.len() {
        // Position = first target column without an expression (PG `exprLocation` of the
        // unmatched column in the INSERT column list).
        return Err(diag::insert_too_many_columns(targets.get(cells.len()).and_then(|t| t.pos)));
    }
    let mut out: Vec<BoundExpr> = Vec::with_capacity(cells.len());
    for (cell, target) in cells.into_iter().zip(targets.iter()) {
        let bound = match cell {
            Cell::Default(_) => BoundExpr::new(ExprKind::SetToDefault { attnum: target.attnum }, target.ty),
            Cell::Value(arg) => match &target.indirect {
                None => coerce::coerce_assignment(b, &arg, &target.name, target.ty)?,
                Some(kind) => super::insert_target::coerce_indirect(b, &arg, &target.name, target.ty, kind)?,
            },
        };
        out.push(bound);
    }
    Ok(out)
}

/// INSERT source: per row, bind the cells (DEFAULT allowed), check the cell count against the target
/// list (PG `transformInsertRow`), then assignment-coerce each cell to its own target column.
fn bind_insert_source(b: &mut Binder, values: &Values, targets: &[InsertTargetCol]) -> Result<BoundValues> {
    let ctx = if values.rows.len() == 1 { ExprCtx::values_single() } else { ExprCtx::values() };
    let fast_kinds = if !b.storing_definition && !targets.is_empty() {
        let kinds: Vec<FastColKind> = targets.iter().map(classify_fast_col).collect();
        kinds.iter().all(|&k| k != FastColKind::Slow).then_some(kinds)
    } else {
        None
    };
    let mut rows: Vec<Vec<BoundExpr>> = Vec::with_capacity(values.rows.len());
    if let Some(kinds) = &fast_kinds {
        if kinds.as_slice() == [FastColKind::Int4, FastColKind::Text] {
            for row in &values.rows {
                if let Some(out) = try_bind_fast_int4_text_row(&row.content) {
                    rows.push(out);
                    continue;
                }
                if let Some(out) = try_bind_fast_insert_row(&row.content, targets, kinds) {
                    rows.push(out);
                    continue;
                }
                rows.push(bind_insert_row_slow(b, &row.content, targets, ctx)?);
            }
        } else {
            for row in &values.rows {
                if let Some(out) = try_bind_fast_insert_row(&row.content, targets, kinds) {
                    rows.push(out);
                    continue;
                }
                rows.push(bind_insert_row_slow(b, &row.content, targets, ctx)?);
            }
        }
    } else {
        for row in &values.rows {
            rows.push(bind_insert_row_slow(b, &row.content, targets, ctx)?);
        }
    }
    let types: Vec<TypeId> = targets.iter().map(|t| t.ty).collect();
    Ok(BoundValues { rows, types })
}

#[cfg(test)]
#[path = "values_tests.rs"]
mod tests;
