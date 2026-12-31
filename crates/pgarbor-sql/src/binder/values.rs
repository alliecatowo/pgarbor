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
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::source::SourceMap;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use sqlparser::ast::{Ident, SetExpr, Statement};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    /// Parse `sql` (a bare VALUES statement) and return its `Values` body.
    fn values_of(sql: &str) -> Values {
        let stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL parses");
        match stmts.into_iter().next() {
            Some(Statement::Query(q)) => match *q.body {
                SetExpr::Values(v) => v,
                other => panic!("expected VALUES, got {other:?}"),
            },
            other => panic!("expected a query, got {other:?}"),
        }
    }

    /// Bind the VALUES in `sql` against a bootstrapped catalog. Returns an owned result.
    fn bind(sql: &str, targets: Option<&[InsertTargetCol]>) -> Result<BoundValues> {
        let (_kv, env) = testing::bootstrapped()?;
        let values = values_of(sql);
        let src = SourceMap::new(sql);
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let mut b = Binder::new(&ctx, &src);
        bind_values_body(&mut b, &values, targets)
    }

    fn int_text_targets() -> [InsertTargetCol; 2] {
        [
            InsertTargetCol { attnum: 1, name: "a".to_string(), ty: TypeId::INT4, indirect: None, pos: Some(9) },
            InsertTargetCol { attnum: 2, name: "b".to_string(), ty: TypeId::TEXT, indirect: None, pos: Some(12) },
        ]
    }

    #[test]
    fn standalone_default_is_rejected() {
        let err = bind("values (default)", None).err().expect("DEFAULT must be rejected");
        assert_eq!(err.message, "DEFAULT is not allowed in this context");
        assert_eq!(err.position, Some(9));
    }

    #[test]
    fn insert_more_expressions_than_targets() {
        let targets = int_text_targets();
        let err = bind("values (default, default, default)", Some(&targets[..])).err().expect("too many cells");
        assert_eq!(err.message, "INSERT has more expressions than target columns");
        assert_eq!(err.position, Some(27));
    }

    #[test]
    fn insert_more_targets_than_expressions() {
        let targets = int_text_targets();
        let err = bind("values (default)", Some(&targets[..])).err().expect("too few cells");
        assert_eq!(err.message, "INSERT has more target columns than expressions");
        assert_eq!(err.position, Some(12));
    }

    #[test]
    fn output_columns_use_column_n_names_or_aliases() {
        let values = BoundValues { rows: Vec::new(), types: vec![TypeId::INT4, TypeId::TEXT] };
        let cols = values_output_columns(&values, &[]);
        assert_eq!(cols[0].name, "column1");
        assert_eq!(cols[1].name, "column2");
        let aliased = values_output_columns(&values, &["x".to_string()]);
        assert_eq!(aliased[0].name, "x");
        assert_eq!(aliased[1].name, "column2");
    }

    #[test]
    fn default_keyword_detection() {
        assert!(is_default_keyword(&Expr::Identifier(Ident::new("DEFAULT"))));
        assert!(is_default_keyword(&Expr::Identifier(Ident::new("default"))));
        assert!(!is_default_keyword(&Expr::Identifier(Ident::with_quote('"', "DEFAULT"))));
        assert!(!is_default_keyword(&Expr::Identifier(Ident::new("defaults"))));
    }

    #[test]
    fn standalone_common_types() {
        let v = bind("values (1,'a'),(2,'b')", None).ok().expect("binds");
        assert_eq!(v.types, vec![TypeId::INT4, TypeId::TEXT]);
    }

    #[test]
    fn standalone_numeric_column() {
        let v = bind("values (1),(2.5)", None).ok().expect("binds");
        assert_eq!(v.types, vec![TypeId::NUMERIC]);
    }

    #[test]
    fn standalone_length_mismatch() {
        let err = bind("values (1),(1,2)", None).err().expect("mismatch");
        assert_eq!(err.message, "VALUES lists must all be the same length");
    }

    #[test]
    fn insert_default_maps_to_set_to_default() {
        let targets = int_text_targets();
        let v = bind("values (1, default)", Some(&targets[..])).ok().expect("binds");
        assert_eq!(v.types, vec![TypeId::INT4, TypeId::TEXT]);
        let second = &v.rows[0][1];
        assert!(matches!(second.kind, ExprKind::SetToDefault { attnum: 2 }));
        assert_eq!(second.ty, TypeId::TEXT);
    }

    #[test]
    fn fast_insert_row_matches_slow_path_and_fallbacks() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let targets = [
            InsertTargetCol { attnum: 1, name: "c2".to_string(), ty: TypeId::INT2, indirect: None, pos: Some(1) },
            InsertTargetCol { attnum: 2, name: "c4".to_string(), ty: TypeId::INT4, indirect: None, pos: Some(2) },
            InsertTargetCol { attnum: 3, name: "c8".to_string(), ty: TypeId::INT8, indirect: None, pos: Some(3) },
            InsertTargetCol { attnum: 4, name: "ct".to_string(), ty: TypeId::TEXT, indirect: None, pos: Some(4) },
            InsertTargetCol { attnum: 5, name: "cb".to_string(), ty: TypeId::BOOL, indirect: None, pos: Some(5) },
        ];
        let kinds: Vec<FastColKind> = targets.iter().map(classify_fast_col).collect();
        assert_eq!(
            kinds,
            vec![FastColKind::Int2, FastColKind::Int4, FastColKind::Int8, FastColKind::Text, FastColKind::Bool]
        );

        let sql = "values \
            (-32768, -2147483648, -9223372036854775808, '', false), \
            (32767, 2147483647, 9223372036854775807, 'hello', true), \
            (0, 0, 0, 'it''s', true), \
            (null, null, null, null, null), \
            (default, default, default, default, default)";
        let values = values_of(sql);
        let src = SourceMap::new(sql);
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let mut b = Binder::new(&ctx, &src);
        let ectx = ExprCtx::values();

        for (row_idx, row) in values.rows.iter().enumerate() {
            let fast = try_bind_fast_insert_row(&row.content, &targets, &kinds)
                .unwrap_or_else(|| panic!("row {row_idx} should take fast path"));
            let slow = bind_insert_row_slow(&mut b, &row.content, &targets, ectx).expect("slow path binds");
            assert_eq!(fast.len(), slow.len());
            for (col_idx, (f, s)) in fast.iter().zip(slow.iter()).enumerate() {
                assert_eq!(f.ty, s.ty, "row {row_idx} col {col_idx} ty mismatch");
                assert_eq!(f.collation, s.collation, "row {row_idx} col {col_idx} collation mismatch");
                // For int2 and int4-ranged int8, slow wraps Const(Int4) in an implicit Cast; fast
                // emits the already-typed Const directly (same ty, collation, and integer value).
                match (col_idx, &f.kind, &s.kind) {
                    (0, ExprKind::Const(Datum::Int2(fv)), ExprKind::Cast(c)) => {
                        assert!(matches!(c.arg.kind, ExprKind::Const(Datum::Int4(sv)) if sv == i32::from(*fv)));
                    }
                    (2, ExprKind::Const(Datum::Int8(fv)), ExprKind::Cast(c)) => {
                        assert!(matches!(c.arg.kind, ExprKind::Const(Datum::Int4(sv)) if i64::from(sv) == *fv));
                    }
                    _ => assert_eq!(f, s, "row {row_idx} col {col_idx} BoundExpr mismatch"),
                }
            }
        }

        // Fallback cases must return None so the slow path preserves exact PG diagnostics/positions.
        let one_col = |ty: TypeId, indirect: Option<Indirect>| [InsertTargetCol {
            attnum: 1,
            name: "x".to_string(),
            ty,
            indirect,
            pos: Some(1),
        }];
        for (sql, ty) in [
            ("values (2147483648)", TypeId::INT4),
            ("values (-2147483649)", TypeId::INT4),
            ("values (32768)", TypeId::INT2),
            ("values (-32769)", TypeId::INT2),
            ("values (9223372036854775808)", TypeId::INT8),
            ("values (-9223372036854775809)", TypeId::INT8),
            ("values ('1')", TypeId::INT4),
            ("values (1 + 2)", TypeId::INT4),
            ("values (1, 2)", TypeId::INT4),
            ("values (1.5)", TypeId::INT4),
            ("values (-true)", TypeId::BOOL),
            ("values ('abc')", TypeId::new(oids::VARCHAR, 9)),
            ("values ('abc')", TypeId::new(oids::TEXT, 9)),
        ] {
            let v = values_of(sql);
            let t = one_col(ty, None);
            let k = [classify_fast_col(&t[0])];
            if ty.typmod != -1 {
                assert_eq!(k[0], FastColKind::Slow, "expected Slow for {sql} / {ty:?}");
            }
            assert!(
                try_bind_fast_insert_row(&v.rows[0].content, &t, &k).is_none(),
                "expected fallback for {sql} / {ty:?}"
            );
        }

        // Embedded NUL byte in text must fall back to slow path for 22021.
        let nul_row = [Expr::Value(sqlparser::ast::ValueWithSpan {
            value: Value::SingleQuotedString("a\0b".to_string()),
            span: sqlparser::tokenizer::Span::empty(),
        })];
        let text_col = one_col(TypeId::TEXT, None);
        assert!(try_bind_fast_insert_row(&nul_row, &text_col, &[FastColKind::Text]).is_none());

        // Wrong row length (too few columns) must fall back.
        let short = values_of("values (1, 2)");
        assert!(try_bind_fast_insert_row(&short.rows[0].content, &targets, &kinds).is_none());

        // Indirect target column must classify as Slow.
        let ind = one_col(TypeId::INT4, Some(Indirect { kind: IndirectKind::Element, pos: Some(1) }));
        assert_eq!(classify_fast_col(&ind[0]), FastColKind::Slow);

        // Passing FastColKind::Slow directly must return None.
        let ok_row = values_of("values (1)");
        assert!(try_bind_fast_insert_row(&ok_row.rows[0].content, &ind, &[FastColKind::Slow]).is_none());
    }

    #[test]
    fn fast_int4_text_row_matches_generic_fast_and_falls_back() {
        let targets = int_text_targets();
        let kinds = [FastColKind::Int4, FastColKind::Text];
        for sql in [
            "values (0, '')",
            "values (42, 'v42')",
            "values (2147483647, 'max')",
            "values (null, 'x')",
            "values (7, null)",
            "values (null, null)",
        ] {
            let v = values_of(sql);
            let fast = try_bind_fast_int4_text_row(&v.rows[0].content).expect("fast int4/text");
            let generic = try_bind_fast_insert_row(&v.rows[0].content, &targets, &kinds).expect("generic fast");
            assert_eq!(fast, generic, "mismatch for {sql}");
        }
        for sql in [
            "values (-1, 'neg')",
            "values (2147483648, 'ovf')",
            "values (1, default)",
            "values (1)",
            "values (1, 'a', 'b')",
        ] {
            let v = values_of(sql);
            assert!(try_bind_fast_int4_text_row(&v.rows[0].content).is_none(), "expected fallback for {sql}");
        }
    }
}
