//! CASE, COALESCE/NULLIF/GREATEST/LEAST, ARRAY[], ROW, subscripts, field selection, COLLATE,
//! INTERVAL literals (SQL-14). PG references: `parse_expr.c` (`transformCaseExpr`,
//! `transformArrayExpr`, `transformRowExpr`, `transformCoalesceExpr`, `transformMinMaxExpr`,
//! `transformIndirection`, `transformCollateClause`), `parse_coerce.c` (`select_common_type`,
//! `coerce_to_common_type`), `parse_node.c` (`transformContainerSubscripts`, `transformContainerType`),
//! `parse_target.c` (`ParseComplexProjection`).
//!
//! * **CASE** (`Expr::Case { operand, conditions: Vec<CaseWhen>, else_result }`): simple form
//!   `CASE x WHEN v THEN r`: bind `x` once as `CaseExpr.arg`; each `cond` becomes `Op(=)(CaseTestValue,
//!   v)` resolved with the operand type; searched form: each condition `coerce_to_boolean("CASE/WHEN")`.
//!   Results unified with `coerce_to_common(else + results, "CASE")`; no ELSE -> `default: Some(typed NULL constant)` (PG's `transformCaseExpr` always
//!   fills the default; the view definition prints `ELSE NULL::text`, oracle).
//!   Type error: 42804 `CASE types integer and text cannot be matched`. Result type of all-unknown
//!   branches: `text`.
//! * **COALESCE(a, b, ...)** -> `ExprKind::Coalesce` with the common type (context `COALESCE`;
//!   42804 `COALESCE types integer and text cannot be matched`). **NULLIF(a, b)** -> `NullIf` with
//!   `=` resolved on the (a, b) operand types; result type = type of `a` after unknown resolution.
//!   **GREATEST/LEAST** -> `MinMax` with common type (context `GREATEST`/`LEAST`).
//! * **ARRAY[a, b]** (`Expr::Array(Array { elem, named })`): element type = common type of the
//!   elements (context `ARRAY`); nested `ARRAY[ARRAY[1,2],ARRAY[3,4]]` -> multidimensional
//!   `ArrayExpr{multidims: true}` (sub-arrays must have the same dims: 2202E `multidimensional
//!   arrays must have array expressions with matching dimensions`); empty `ARRAY[]` requires a cast
//!   (42P18 `cannot determine type of empty array` HINT `Explicitly cast to the desired type, for
//!   example ARRAY[]::integer[].`); `ARRAY[..]::type[]` with explicit cast coerces each element.
//!   Array-of-array element types: arrays whose element is an array type are merged to
//!   multidimensional. Type of the node = array type of the element (`TypeEnv::type_info.array_oid`
//!   or `catalog_data` lookup); no array type -> 42704 `could not find array type for data type X`.
//! * **ROW(a, b)** / `(a, b)` (`Expr::Tuple`) -> `Row` with `ty = record` and field names `f1`, `f2`...
//!   `ROW()` with no fields is allowed. A parenthesized single expression is NOT a row.
//! * **Subscripts** `a[i]`, `a[i][j]`, `a[lo:hi]` (sqlparser `CompoundFieldAccess { root, access_chain:
//!   Vec<AccessExpr> }` with `AccessExpr::Subscript(Subscript::Index|Slice)` and `Dot(expr)`): `root` must
//!   be an array type (or `int2vector`/`oidvector`, json/jsonb subscripting `j['k']` -> operator
//!   `->`-style `SubscriptExpr` is NOT supported: 0A000 `jsonb subscripting`): else 42804 `cannot
//!   subscript type integer because it does not support subscripting`. Index expressions are coerced to
//!   `int4`. A slice anywhere makes every subscript a slice (`[2]` becomes `[1:2]`). Result type: element
//!   type for plain subscripts; the array type for slices.
//! * **Field selection** `(expr).field` and `(expr).*`: `expr` must be composite (a named composite,
//!   `record` from a function with column definitions, or a whole-row `Column`); field looked up in
//!   `TypeEnv::composite_fields` -> `FieldSelect { field: 1-based index }`; unknown field -> 42703
//!   `column "x" not found in data type t`; non-composite -> 42809 `type integer is not composite`.
//!   [`expand_composite`] expands `(expr).*` to `(name, FieldSelect)` pairs.
//! * **COLLATE** (`Expr::Collate { expr, collation }`): collation name resolved with
//!   `env.collation_oid(schema, name)` (42704 `collation "x" for encoding "UTF8" does not exist`);
//!   the operand must be collatable (text-ish): 42804 `collations are not supported by type integer`.
//!   -> `ExprKind::Collate`. v1 treats all collations as code-point order.
//! * **INTERVAL** (`Expr::Interval(Interval { value, leading_field, leading_precision,
//!   last_field, fractional_seconds_precision })`): `INTERVAL '1 day'` and `INTERVAL '1' DAY` /
//!   `INTERVAL '1-2' YEAR TO MONTH`: build a typed literal of type `interval` with the `TypeName`
//!   interval range/precision (same as `literal::bind_typed_string` with an `interval` type);
//!   non-literal `value` expressions -> 0A000 (PG's grammar only allows string literals there).
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};
use crate::source::SourceMap;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::anon_record::record_type;
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::registry;
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};
use sqlparser::ast::Spanned;
use sqlparser::ast::{
    AccessExpr, DataType, DateTimeField, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, IntervalFields, Subscript,
};

use pgarbor_catalog::ObjectAddress;
use pgarbor_common::Oid;

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::{bind_arg, bind_column_ref};
use super::expr_ops::make_op;
use super::literal::bind_typed_string;
use crate::diag;
use crate::ir::{
    ColumnRef, ArrayExpr, BoundExpr, CaseArm, CaseExpr, CoercionForm, CollateExpr, ExprKind, FieldSelect, MinMaxExpr,
    NullIfExpr, OpExpr, RowExpr, SubscriptExpr, SubscriptItem,
};

// select_common_type sees OIDs without locations. Retain the location
// of the first result whose category conflicts with a prior known type.
fn case_mismatch_position(env: &dyn TypeEnv, results: &[BoundArg]) -> Option<u32> {
    let mut first = None;
    for result in results {
        let oid = registry::base_type(env, result.ty().oid);
        if oid == oids::UNKNOWN {
            continue;
        }
        let category = env.type_info(oid)?.category;
        if *first.get_or_insert(category) != category {
            return result.pos;
        }
    }
    None
}

/// Position of the `WHEN` that introduces `condition`, else of the condition itself.
fn when_position(b: &Binder, condition: &Expr) -> Option<u32> {
    let keyword = b.src.byte_offset(condition.span().start).and_then(|end| {
        let head = b.src.slice(0, end).trim_end_matches(|c: char| c == '(' || c.is_whitespace());
        let start = head.len().checked_sub(4)?;
        head.get(start..).filter(|word| word.eq_ignore_ascii_case("when")).map(|_| b.src.pos_of_byte(start))
    });
    keyword.or_else(|| b.pos(condition))
}

/// `Expr::Case`.
pub fn bind_case(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let Expr::Case { operand, conditions, else_result, .. } = e else {
        return Err(PgError::internal("bind_case: not a CASE expression"));
    };
    // Simple form: the operand is evaluated once and read through CaseTestValue placeholders.
    // An unknown operand (bare string literal) is resolved to text first.
    let arg: Option<BoundExpr> = match operand {
        Some(op) => {
            let a = bind_arg(b, op, ec)?;
            Some(if a.ty().oid == oids::UNKNOWN { coerce::resolve_unknown_output(b, &a)? } else { a.expr })
        }
        None => None,
    };

    let mut conds: Vec<BoundExpr> = Vec::with_capacity(conditions.len());
    let mut results = Vec::with_capacity(conditions.len() + 1);
    for cw in conditions {
        let cond = match &arg {
            Some(op_expr) => {
                let w = bind_arg(b, &cw.condition, ec)?;
                // PG builds the comparison at the WHEN keyword (`makeSimpleA_Expr` with the arm's location).
                let p = when_position(b, &cw.condition);
                let placeholder = BoundExpr::new(ExprKind::CaseTestValue, op_expr.ty);
                make_op(b, "=", Some(BoundArg::new(placeholder, None)), w, p)?
            }
            None => {
                let w = bind_arg(b, &cw.condition, ec)?;
                coerce::coerce_to_boolean(b, &w, "CASE/WHEN")?
            }
        };
        conds.push(cond);
        results.push(bind_arg(b, &cw.result, ec)?);
    }
    // transformCaseExpr considers ELSE first for type selection, but the
    // executor must still receive WHEN arms in source order.
    if let Some(el) = else_result {
        results.insert(0, bind_arg(b, el, ec)?);
    }
    let mismatch = case_mismatch_position(b.env, &results);
    let (exprs, common) = coerce::coerce_to_common(b, results, "CASE").map_err(|e| {
        if e.sqlstate == SqlState::DATATYPE_MISMATCH { diag::with_position(e, mismatch) } else { e }
    })?;
    let mut exprs = exprs.into_iter();
    let else_expr = if else_result.is_some() { exprs.next() } else { None };
    // PG always fills the default: a typed NULL when there is no ELSE.
    let default = else_expr.unwrap_or_else(|| BoundExpr::null(common));
    let parts = arg.iter().chain(conds.iter()).chain(exprs.as_slice()).chain([&default]);
    reject_set(b, parts, "CASE")?;
    let arms: Vec<CaseArm> = conds
        .into_iter()
        .zip(exprs)
        .map(|(cond, result)| CaseArm { cond, result })
        .collect();
    Ok(BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr { arg: arg.map(Box::new), arms, default: Some(Box::new(default)) })),
        common,
    ))
}

/// PG: CASE and COALESCE evaluate their arguments conditionally, so none may return a set.
fn reject_set<'a>(b: &Binder, parts: impl IntoIterator<Item = &'a BoundExpr>, what: &str) -> Result<()> {
    if !parts.into_iter().any(BoundExpr::contains_srf) {
        return Ok(());
    }
    Err(diag::with_position(
        PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {what}"),
        )
        .with_hint("You might be able to move the set-returning function into a LATERAL FROM item."),
        b.last_srf_pos,
    ))
}

/// `coalesce(args)`.
pub fn bind_coalesce(b: &mut Binder, args: &[&Expr], pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    if args.is_empty() {
        return Err(diag::syntax_error_near(")", pos));
    }
    let bound = bind_args(b, args, ec)?;
    let (exprs, ty) = coerce::coerce_to_common(b, bound, "COALESCE")?;
    reject_set(b, &exprs, "COALESCE")?;
    Ok(BoundExpr::new(ExprKind::Coalesce(exprs), ty))
}

/// `nullif(a, b)` (exactly two args; any other count is a grammar error, oracle `select nullif(1)`: 42601 syntax
/// error from the grammar; use 42601 `syntax error at or near ")"`-style via `diag::syntax`).
pub fn bind_nullif(b: &mut Binder, args: &[&Expr], pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    if args.len() != 2 {
        // PG grammar: NULLIF '(' a_expr ',' a_expr ')'. Too few args stop at ")", too many at ",".
        let token = if args.len() > 2 { "," } else { ")" };
        return Err(diag::syntax_error_near(token, pos));
    }
    let left = bind_arg(b, args[0], ec)?;
    let right = bind_arg(b, args[1], ec)?;
    // PG transformAExprNullIf: make_op("=") coerces both operands; the result type is the first operand's.
    let eq = make_op(b, "=", Some(left), right, pos)?;
    match eq.kind {
        ExprKind::Op(op) => {
            let OpExpr { op: eq_ref, args: operands } = *op;
            let mut it = operands.into_iter();
            let (Some(l), Some(r), None) = (it.next(), it.next(), it.next()) else {
                return Err(PgError::internal("NULLIF: operator node without two operands"));
            };
            let l = if l.ty.oid == oids::UNKNOWN {
                coerce::resolve_unknown_output(b, &BoundArg::new(l, pos))?
            } else {
                l
            };
            let ty = l.ty;
            Ok(BoundExpr::new(ExprKind::NullIf(Box::new(NullIfExpr { left: l, right: r, eq: eq_ref })), ty))
        }
        _ => Err(PgError::internal("NULLIF: operator resolution did not produce an operator node")),
    }
}

/// `greatest(args)` / `least(args)`.
pub fn bind_minmax(b: &mut Binder, greatest: bool, args: &[&Expr], pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    if args.is_empty() {
        return Err(diag::syntax_error_near(")", pos));
    }
    let bound = bind_args(b, args, ec)?;
    let context = if greatest { "GREATEST" } else { "LEAST" };
    // PG transformMinMaxExpr does not look for the comparison: the executor does, when it starts the
    // plan (a view over a type without one is created, and fails only when it runs).
    let (exprs, ty) = coerce::coerce_to_common(b, bound, context)?;
    Ok(BoundExpr::new(ExprKind::MinMax(Box::new(MinMaxExpr { greatest, args: exprs })), ty))
}

/// `Expr::Array`.
pub fn bind_array(b: &mut Binder, elems: &[Expr], pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    if elems.is_empty() {
        return Err(empty_array_error(pos.or_else(|| uncast_empty_array_pos(b.src))));
    }
    let bound = bind_array_elems(b, elems, ec)?;
    // PG transformArrayExpr: the element type is the common type of the elements (context ARRAY).
    let (exprs, common) = coerce::coerce_to_common(b, bound, "ARRAY")?;
    build_array(b, exprs, common, pos)
}

/// `ARRAY[..]::T[]` (PG `transformTypeCast` / `transformArrayExpr` with a target type): every element is
/// coerced on its own instead of first finding a common type. It is coerced to `T`, or to the array
/// type when the constructor holds any sub-array and so builds a multidimensional array.
pub fn bind_array_as(b: &mut Binder, elems: &[Expr], target: TypeId, elem_type: TypeId, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let mut args = Vec::with_capacity(elems.len());
    let mut multidims = false;
    for e in elems {
        let mut bare = e;
        while let Expr::Nested(inner) = bare {
            bare = inner;
        }
        let arg = match bare {
            // A nested constructor, with or without the keyword, takes the same target.
            Expr::Array(inner) => {
                let inner_pos = b.pos(e);
                multidims = true;
                BoundArg::new(bind_array_as(b, &inner.elem, target, elem_type, inner_pos, ec)?, inner_pos)
            }
            _ => {
                let arg = bind_arg(b, e, ec)?;
                multidims |= registry::stacks_in_array_constructor(b.env as &dyn TypeEnv, arg.ty().oid);
                arg
            }
        };
        args.push(arg);
    }
    let to = if multidims { target } else { elem_type };
    let mut exprs = Vec::with_capacity(args.len());
    for arg in args {
        match coerce::try_coerce(b, &arg, to, CastContext::Explicit, CoercionForm::Explicit)? {
            Some(expr) => exprs.push(expr),
            None => return Err(diag::cannot_cast(&b.type_name(arg.ty()), &b.type_name(to), arg.pos)),
        }
    }
    let mut array = build_array(b, exprs, to, pos)?;
    // PG gives the node the named array type itself, which `int2vector` needs.
    array.ty = target;
    Ok(array)
}

/// Elements of `ARRAY[..]`. A nested `[..]` element (`ARRAY[[1,2],[3,4]]`) is an array constructor without
/// the keyword: sqlparser yields it as an unnamed array expression, which only an element list may hold
/// (a bare `[` anywhere else is a syntax error, as in PG gram.y).
fn bind_array_elems(b: &mut Binder, elems: &[Expr], ec: ExprCtx) -> Result<Vec<BoundArg>> {
    let mut out: Vec<BoundArg> = Vec::with_capacity(elems.len());
    for e in elems {
        let arg = match e {
            Expr::Array(inner) if !inner.named => {
                let inner_pos = b.pos(e);
                let nested = bind_array(b, &inner.elem, inner_pos, ec)?;
                BoundArg::new(nested, inner_pos)
            }
            _ => bind_arg(b, e, ec)?,
        };
        out.push(arg);
    }
    Ok(out)
}

/// `ROW(..)` / `Expr::Tuple`.
pub fn bind_row(b: &mut Binder, elems: &[Expr], ec: ExprCtx) -> Result<BoundExpr> {
    let mut bound: Vec<BoundArg> = Vec::with_capacity(elems.len());
    for e in elems {
        bound.push(bind_arg(b, e, ec)?);
    }
    row_from_args(b, bound)
}

/// A `ROW` constructor over bound fields, each kept as bound (no unknown-literal resolution).
pub fn row_keep_unknown(args: Vec<BoundExpr>) -> BoundExpr {
    let names: Vec<String> = (1..=args.len()).map(|i| format!("f{i}")).collect();
    BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), TypeId::of(oids::RECORD))
}

/// The members of a written row, `(a, b)` or `ROW(a, b)`. `None` for anything else, including a
/// `ROW` with a `t.*` member or decorations, which binds as an ordinary expression.
pub fn row_literal_elems(e: &Expr) -> Option<Vec<Expr>> {
    match e {
        Expr::Tuple(elems) => Some(elems.clone()),
        Expr::Function(f) if super::expr_func::is_row_keyword(f) && f.within_group.is_empty() => match &f.args {
            FunctionArguments::List(list) if list.duplicate_treatment.is_none() && list.clauses.is_empty() => list
                .args
                .iter()
                .map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e.clone()),
                    _ => None,
                })
                .collect(),
            _ => None,
        },
        _ => None,
    }
}

/// A `ROW` literal assigned to a composite column (PG `transformRowExpr` as used by INSERT). Unknown
/// fields stay unknown, and nested `ROW` fields are bound the same way, so `coerce_record_to_complex`
/// can coerce each literal to its declared field type.
pub fn bind_composite_row_literal(b: &mut Binder, elems: &[Expr], ec: ExprCtx) -> Result<BoundExpr> {
    let mut args: Vec<BoundExpr> = Vec::with_capacity(elems.len());
    for e in elems {
        let arg = match row_literal_elems(e) {
            Some(inner) => bind_composite_row_literal(b, &inner, ec)?,
            None => bind_arg(b, e, ec)?.expr,
        };
        args.push(arg);
    }
    let ty = record_type(b.env, args.iter().map(|a| a.ty))?;
    let names: Vec<String> = (1..=args.len()).map(|i| format!("f{i}")).collect();
    Ok(BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty))
}

/// [`bind_composite_row_literal`] under a cast to the composite type `target`. An unknown literal is
/// read as its field's type here, where its position is known, as that is where PostgreSQL reports it.
/// A row that does not have the type's width, or stored text written for other attributes, is left to
/// the coercion of the whole row.
pub fn bind_row_literal_as(b: &mut Binder, elems: &[Expr], target: TypeId, ec: ExprCtx) -> Result<BoundExpr> {
    let env: &dyn TypeEnv = b.env;
    let composite = if coerce::is_domain(env, target.oid) { coerce::domain_base(env, target) } else { target };
    let fields: Vec<TypeId> = env
        .composite_fields(composite.oid)
        .map(|fields| fields.iter().filter(|f| !f.dropped).map(|f| f.type_id).collect())
        .unwrap_or_default();
    let stored = env.type_info(composite.oid).is_some_and(|t| b.env.stored_shape(t.relid).is_some());
    if fields.len() != elems.len() || stored {
        return bind_composite_row_literal(b, elems, ec);
    }
    let mut args: Vec<BoundExpr> = Vec::with_capacity(elems.len());
    for (e, field) in elems.iter().zip(fields) {
        let arg = match row_literal_elems(e) {
            Some(inner) => bind_row_literal_as(b, &inner, field, ec)?,
            None => {
                let arg = bind_arg(b, e, ec)?;
                match arg.is_unknown() {
                    true => coerce::coerce_strict(b, &arg, field, CastContext::Explicit, CoercionForm::Explicit)?,
                    false => arg.expr,
                }
            }
        };
        args.push(arg);
    }
    let ty = record_type(b.env, args.iter().map(|a| a.ty))?;
    let mut row = row_keep_unknown(args);
    row.ty = ty;
    Ok(row)
}

/// A `ROW` constructor over already bound arguments. As in PostgreSQL an unknown literal stays
/// unknown until something gives the row, or the field, a type.
pub fn row_from_args(b: &mut Binder, bound: Vec<BoundArg>) -> Result<BoundExpr> {
    let ty = record_type(b.env, bound.iter().map(BoundArg::ty))?;
    let mut row = row_keep_unknown(bound.into_iter().map(|a| a.expr).collect());
    row.ty = ty;
    Ok(row)
}

/// `Expr::CompoundFieldAccess` (subscripts and `.field` chains) and `Expr::Subscript`-like forms.
///
/// The root of `t.col[1]` is an identifier followed by a `.col` access: PG reads `t.col` as a column
/// reference, so the first identifier access after a bare identifier root joins the column reference.
pub fn bind_field_access(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let Expr::CompoundFieldAccess { root, access_chain } = e else {
        return Err(PgError::internal("bind_field_access: not a compound field access"));
    };
    let root_pos = b.pos(&**root);
    let mut rest: &[AccessExpr] = access_chain.as_slice();
    // `(t).col` where `t` is not a column is a field of the whole row of `t`, which PG turns into the
    // plain column `t.col`, so `col` keeps its origin. A column named `t` wins (PG `transformColumnRef`).
    let ident_root = match &**root {
        Expr::Identifier(id) => Some((id, root_pos)),
        Expr::Nested(inner) => match (&**inner, rest.first()) {
            (Expr::Identifier(id), Some(AccessExpr::Dot(Expr::Identifier(_))))
                if super::expr::is_column_identifier(id) && !super::plhook::hook_active(b.src) => {
                let pos = b.pos(&**inner);
                let name = b.ident(id);
                (!super::scope::names_column(b, &name, pos)?).then_some((id, pos))
            }
            _ => None,
        },
        _ => None,
    };
    let mut cur: BoundArg = if let Some((id, pos)) = ident_root {
        let mut parts: Vec<Ident> = vec![id.clone()];
        if let Some(AccessExpr::Dot(Expr::Identifier(field))) = rest.first() {
            parts.push(field.clone());
            rest = &rest[1..];
        }
        let expr = bind_column_ref(b, &parts, pos, ec)?;
        if matches!(&**root, Expr::Nested(_)) {
            let table = b.ident(id);
            super::scope::mark_whole_row(b, &table)?;
        }
        BoundArg::new(expr, pos)
    } else {
        match &**root {
            Expr::CompoundIdentifier(ids) => {
                let expr = bind_column_ref(b, ids, root_pos, ec)?;
                BoundArg::new(expr, root_pos)
            }
            other => {
                // PG has no node for parentheses: the value is located inside them.
                let mut inner = other;
                while let Expr::Nested(e) = inner {
                    inner = e;
                }
                bind_arg(b, inner, ec)?
            }
        }
    };

    let mut idx = 0usize;
    while idx < rest.len() {
        if matches!(rest[idx], AccessExpr::Subscript(_)) {
            let start = idx;
            while idx < rest.len() && matches!(rest[idx], AccessExpr::Subscript(_)) {
                idx += 1;
            }
            cur = bind_subscripts(b, cur, &rest[start..idx], ec)?;
        } else {
            if let AccessExpr::Dot(field_expr) = &rest[idx] {
                cur = bind_dot(b, cur, field_expr, ec)?;
            }
            idx += 1;
        }
    }
    Ok(cur.expr)
}

/// `(composite_expr).field`.
pub fn select_field(b: &mut Binder, arg: BoundExpr, field: &Ident, pos: Option<u32>) -> Result<BoundExpr> {
    let name = b.ident(field);
    if name == crate::parser::STAR_MARKER {
        let error = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "row expansion via \"*\" is not supported here");
        return Err(diag::with_position(error, pos));
    }
    let attrs = composite_attrs(b, &arg, &name, pos)?;
    match attrs.iter().position(|a| !a.dropped && a.name == name) {
        Some(i) => {
            let ty = attrs[i].ty;
            let number = field_number(i)?;
            record_field_dependency(b, arg.ty.oid, number);
            Ok(field_of(arg, number, name, ty))
        }
        None => {
            let msg = if arg.ty.oid == oids::RECORD {
                format!("could not identify column \"{}\" in record data type", name)
            } else {
                format!("column \"{}\" not found in data type {}", name, b.type_name(arg.ty))
            };
            Err(diag::with_position(PgError::new(SqlState::UNDEFINED_COLUMN, msg), pos))
        }
    }
}

/// A definition that selects a field depends on that column of the composite type, as PG records for
/// a `FieldSelect`: DROP ATTRIBUTE / DROP COLUMN must see it. Inside a view expansion the view's own
/// dependencies stand for it (from.rs).
fn record_field_dependency(b: &mut Binder, type_oid: Oid, field: i16) {
    if !b.expanding_views.is_empty() {
        return;
    }
    let Some(dep) = field_dependency(b.env, type_oid, field) else {
        return;
    };
    if !b.deps.contains(&dep) {
        b.deps.push(dep);
    }
}

/// The composite column that selecting field `field` of a `type_oid` value reads.
pub(crate) fn field_dependency(env: &dyn TypeEnv, type_oid: Oid, field: i16) -> Option<ObjectAddress> {
    let base = registry::base_type(env, type_oid);
    let relid = env.type_info(base).map(|t| t.relid).filter(|r| *r >= pgarbor_common::ids::FIRST_NORMAL_OID)?;
    Some(ObjectAddress::column(relid, field))
}

/// `(composite_expr).*` -> (field name, FieldSelect) pairs; used by `target`.
pub fn expand_composite(b: &mut Binder, arg: BoundExpr, pos: Option<u32>) -> Result<Vec<(String, BoundExpr)>> {
    let attrs = composite_attrs(b, &arg, "*", pos)?;
    let mut out: Vec<(String, BoundExpr)> = Vec::with_capacity(attrs.len());
    for (i, attr) in attrs.iter().enumerate() {
        if attr.dropped {
            continue;
        }
        let number = field_number(i)?;
        record_field_dependency(b, arg.ty.oid, number);
        let expr = field_of(arg.clone(), number, attr.name.clone(), attr.ty);
        out.push((attr.name.clone(), expr));
    }
    Ok(out)
}

/// `Expr::Collate`.
pub fn bind_collate(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let Expr::Collate { expr, collation } = e else {
        return Err(PgError::internal("bind_collate: not a COLLATE expression"));
    };
    let arg = bind_arg(b, expr, ec)?;
    let name = b.qual(collation)?;
    let name_pos = name.pos;
    if let Some(catalog) = &name.catalog
        && *catalog != b.ctx.session.database {
            let qualified = [name.catalog.as_deref(), name.schema.as_deref(), Some(name.name.as_str())]
                .into_iter()
                .flatten()
                .collect::<Vec<&str>>()
                .join(".");
            return Err(diag::cross_database(&qualified, name_pos));
        }
    // PG transformCollateClause: the collation is looked up first, then the operand type is checked.
    // Both errors are reported at the COLLATE keyword (`CollateClause.location`).
    let clause_pos = super::expr::collate_keyword_pos(b.src, expr).or(name_pos);
    let oid = b
        .env
        .collation_oid(name.schema.as_deref(), &name.name)
        .map_err(|err| diag::with_position(err, clause_pos))?;
    let arg_ty = arg.ty();
    let collatable = arg_ty.oid == oids::UNKNOWN || {
        let env: &dyn TypeEnv = b.env;
        env.type_info(arg_ty.oid).map(|t| t.is_collatable()).unwrap_or(false)
    };
    if !collatable {
        let msg = format!("collations are not supported by type {}", b.type_name(arg_ty));
        return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), clause_pos));
    }
    Ok(BoundExpr::new(ExprKind::Collate(Box::new(CollateExpr { arg: arg.expr, collation: oid })), arg_ty))
}

/// `pg_collation_for("any")`.
pub(super) const PG_COLLATION_FOR: Oid = 3162;

fn collation_for_call(arg: BoundExpr) -> crate::ir::FuncCallExpr {
    crate::ir::FuncCallExpr {
        func: PG_COLLATION_FOR,
        name: "pg_collation_for".to_string(),
        args: vec![arg],
        variadic: false,
        retset: false,
        volatility: pgarbor_types::catalog_data::Volatility::Stable,
        strict: false,
        is_cast_call: false,
        sql_extract: false,
        sql_normalize: false,
        sql_at_time_zone: false,
        sql_at_local: false,
        identity_next: false,
        input_collation: 0,
        packed_arg: false, written_args: None,
    }
}

/// `COLLATION FOR (expr)` and `pg_collation_for(expr)` (PG `transformCollationFor`): the name of the collation
/// of `expr`, as text. The argument's type must be collatable (42804 otherwise). An argument written
/// `x COLLATE c` gives `c`. An expression with no collation-bearing node has the default collation, named
/// `default` for a text expression. An untyped literal has no collation. For a
/// column or an expression over one, the collation pass replaces the call this returns.
pub fn bind_collation_for(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    // PG refuses a non-collatable operand when the call runs (`pg_collation_for`), not when it is bound.
    let arg_ty = arg.ty();
    let collation = match &arg.expr.kind {
        ExprKind::Collate(c) => c.collation,
        // A subquery's output may have a collation of its own.
        _ if arg.expr.any(&mut |x| matches!(x.kind, ExprKind::Collate(_) | ExprKind::Column(_) | ExprKind::SubLink(_))) => {
            // Known once the whole statement is bound (`collation.rs`).
            return Ok(BoundExpr::new(ExprKind::FuncCall(Box::new(collation_for_call(arg.expr))), TypeId::TEXT));
        }
        _ => TypeEnv::type_info(b.env, arg_ty.oid).map_or(0, |ty| ty.collation),
    };
    // Kept as a call that reads its input collation at run time, as PG does (the deparser shows it).
    let mut call = collation_for_call(arg.expr);
    call.input_collation = collation;
    Ok(BoundExpr::new(ExprKind::FuncCall(Box::new(call)), TypeId::TEXT))
}

/// PG 18.7 `intervaltypmodin` (`timestamp.c:1103-1114`): warn with 22023 and clamp precision > 6 to 6.
pub(crate) fn clamp_interval_precision(b: &mut Binder, precision: Option<u64>) -> Option<u64> {
    let max = pgarbor_types::datetime::MAX_INTERVAL_PRECISION as u64;
    match precision {
        Some(p) if p > max && p <= i32::MAX as u64 => {
            b.notice(
                PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("INTERVAL({p}) precision reduced to maximum allowed, {max}"),
                )
                .with_severity(pgarbor_common::Severity::Warning),
            );
            Some(max)
        }
        other => other,
    }
}

/// `Expr::Interval`.
pub fn bind_interval(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    // The literal does not depend on the expression context.
    let _ = ec;
    let Expr::Interval(iv) = e else {
        return Err(PgError::internal("bind_interval: not an INTERVAL expression"));
    };
    let pos = b.pos(e);
    let Expr::Value(value) = &*iv.value else {
        // PG grammar: INTERVAL takes a string constant (`ConstInterval Sconst`), so `interval(...)` is a
        // syntax error at the first token of the argument (`interval('1 day')` -> near "'1 day'").
        let mut first = &*iv.value;
        while let Expr::Nested(inner) = first {
            first = &**inner;
        }
        let token = first.to_string();
        return Err(diag::syntax_error_near(&token, b.pos(first)));
    };
    // PG gram.y `interval_second: SECOND_P '(' Iconst ')'`: the precision of a lone SECOND field is the
    // fractional-seconds precision. Any other leading precision is not a PG form we bind yet.
    let precision = match (iv.leading_precision, iv.leading_field.as_ref(), iv.last_field.as_ref()) {
        (None, _, _) => iv.fractional_seconds_precision,
        (Some(p), Some(DateTimeField::Second), None) if iv.fractional_seconds_precision.is_none() => Some(p),
        (Some(_), _, _) => return Err(diag::unsupported_construct("INTERVAL leading field precision", pos)),
    };
    let precision = clamp_interval_precision(b, precision);
    let fields = interval_fields(iv.leading_field.as_ref(), iv.last_field.as_ref(), pos)?;
    let data_type = DataType::Interval { fields, precision };
    bind_typed_string(b, &data_type, value)
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn bind_args(b: &mut Binder, args: &[&Expr], ec: ExprCtx) -> Result<Vec<BoundArg>> {
    let mut out: Vec<BoundArg> = Vec::with_capacity(args.len());
    for a in args {
        out.push(bind_arg(b, a, ec)?);
    }
    Ok(out)
}

/// 42P18 `cannot determine type of empty array` with the PG hint.
fn empty_array_error(pos: Option<u32>) -> PgError {
    let e = PgError::new(SqlState::INDETERMINATE_DATATYPE, "cannot determine type of empty array").with_hint(
        "Explicitly cast to the desired type, for example ARRAY[]::integer[].",
    );
    diag::with_position(e, pos)
}

/// Whether a parenthesis that follows `previous` only groups an expression, rather than belonging to a
/// function call, `ANY`, `IN`, `ROW` or the like.
fn groups(previous: Option<&Token>) -> bool {
    const BEFORE_EXPRESSION: [&str; 17] = [
        "select", "distinct", "where", "and", "or", "not", "when", "then", "else", "case", "having", "on", "by",
        "returning", "between", "like", "from",
    ];
    match previous {
        Some(Token::Word(w)) => {
            w.quote_style.is_none() && BEFORE_EXPRESSION.iter().any(|k| w.value.eq_ignore_ascii_case(k))
        }
        Some(Token::RParen | Token::RBracket) => false,
        _ => true,
    }
}

/// Position of the first `ARRAY[]` of the statement that no cast names a type for, which is the one PG
/// reports. sqlparser gives an empty constructor no span, so it is found in the source text.
fn uncast_empty_array_pos(src: &SourceMap) -> Option<u32> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, src.text()).tokenize_with_location().ok()?;
    let sig: Vec<_> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let is = |k: usize, word: &str| {
        matches!(sig.get(k).map(|t| &t.token), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    let at = |k: usize| sig.get(k).map(|t| &t.token);
    (0..sig.len())
        .find(|&k| {
            if !is(k, "array") || !matches!(at(k + 1), Some(Token::LBracket)) || !matches!(at(k + 2), Some(Token::RBracket)) {
                return false;
            }
            // `ARRAY[]::t`, `(ARRAY[])::t` and `CAST(ARRAY[] AS t)` are typed. Only parentheses that wrap
            // the constructor alone are looked through: in `f(ARRAY[])::t` the cast types the call.
            let (mut open, mut close) = (k, k + 3);
            while open > 0
                && matches!(at(open - 1), Some(Token::LParen))
                && matches!(at(close), Some(Token::RParen))
                && groups(at(open.wrapping_sub(2)))
            {
                open -= 1;
                close += 1;
            }
            let in_cast = open > 1 && matches!(at(open - 1), Some(Token::LParen)) && is(open - 2, "cast") && is(close, "as");
            !matches!(at(close), Some(Token::DoubleColon)) && !in_cast
        })
        .and_then(|k| src.char_pos(sig[k].span.start))
}

/// 2202E `multidimensional arrays must have array expressions with matching dimensions`.
fn matching_dims_error() -> PgError {
    // PostgreSQL finds this while building the value, so there is no position.
    PgError::new(
        SqlState::ARRAY_SUBSCRIPT_ERROR,
        "multidimensional arrays must have array expressions with matching dimensions",
    )
}

/// Build the array node for `ARRAY[..]` once the elements are coerced to `common`.
fn build_array(b: &mut Binder, elements: Vec<BoundExpr>, common: TypeId, pos: Option<u32>) -> Result<BoundExpr> {
    let env: &dyn TypeEnv = b.env;
    if registry::stacks_in_array_constructor(env, common.oid) {
        // Elements are arrays: PG builds a multidimensional array of the common array type
        // (arrays of arrays are the same type as their multidimensional form).
        let elem_type = registry::element_type_of(env, common.oid).ok_or_else(|| {
            let msg = format!("could not find element type for data type {}", b.type_name(common));
            diag::with_position(PgError::new(SqlState::UNDEFINED_OBJECT, msg), pos)
        })?;
        sibling_dims(&elements, pos)?;
        return Ok(BoundExpr::new(
            ExprKind::Array(Box::new(ArrayExpr { elements, elem_type, multidims: true })),
            common,
        ));
    }
    let array_oid = registry::array_type_of(env, common.oid).ok_or_else(|| {
        let msg = format!("could not find array type for data type {}", b.type_name(common));
        diag::with_position(PgError::new(SqlState::UNDEFINED_OBJECT, msg), pos)
    })?;
    // An array of anonymous records keeps the shape its elements share, so that its values compare
    // by their field types (enum fields by sort order).
    let first = elements.first().map_or(-1, |e| e.ty.typmod);
    let shared = common.oid == oids::RECORD && elements.iter().all(|e| e.ty.oid == oids::RECORD && e.ty.typmod == first);
    let typmod = if shared { first } else { -1 };
    Ok(BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements, elem_type: common.oid, multidims: false })),
        TypeId::new(array_oid, typmod),
    ))
}

/// `ARRAY[]::T[]` (PG transformTypeCast: an empty A_ArrayExpr takes the cast's array type, since it has no
/// element to infer one from). `Some` when `target` is an array type, `None` otherwise.
pub fn cast_empty_array(b: &Binder, target: TypeId) -> Option<BoundExpr> {
    let env: &dyn TypeEnv = b.env;
    let elem_type = registry::element_type_of(env, target.oid)?;
    Some(BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements: Vec::new(), elem_type, multidims: false })),
        target,
    ))
}

/// Dimensions of a sibling list when they are statically known (nested `ARRAY[..]` constructors).
/// Siblings with different known dimensions are 2202E. Unknown siblings (column values) are skipped.
fn sibling_dims(elements: &[BoundExpr], pos: Option<u32>) -> Result<Option<Vec<usize>>> {
    let mut common: Option<Vec<usize>> = None;
    for el in elements {
        if let Some(d) = static_dims(el, pos)? {
            let mismatch = match &common {
                Some(c) => *c != d,
                None => false,
            };
            if mismatch {
                return Err(matching_dims_error());
            }
            if common.is_none() {
                common = Some(d);
            }
        }
    }
    Ok(common)
}

fn static_dims(e: &BoundExpr, pos: Option<u32>) -> Result<Option<Vec<usize>>> {
    let ExprKind::Array(a) = &e.kind else {
        return Ok(None);
    };
    let mut dims: Vec<usize> = vec![a.elements.len()];
    if a.multidims
        && let Some(sub) = sibling_dims(&a.elements, pos)? {
            dims.extend(sub);
        }
    Ok(Some(dims))
}

/// Composite attribute as seen by field selection.
struct CompositeAttr {
    name: String,
    ty: TypeId,
    dropped: bool,
}

fn row_attrs(row: &RowExpr) -> Vec<CompositeAttr> {
    row.names
        .iter()
        .zip(row.args.iter())
        .map(|(name, a)| CompositeAttr { name: name.clone(), ty: a.ty, dropped: false })
        .collect()
}

/// Attributes of a composite-valued expression (`ROW(..)` values carry their own names).
fn composite_attrs(b: &Binder<'_>, arg: &BoundExpr, what: &str, pos: Option<u32>) -> Result<Vec<CompositeAttr>> {
    if let ExprKind::Row(row) = &arg.kind {
        return Ok(row_attrs(row));
    }
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, arg.ty.oid);
    if base == oids::RECORD {
        // A call of a function with several OUT parameters has their row type.
        if let ExprKind::FuncCall(call) = &arg.kind {
            let outs = super::from::function_out_columns(b, Some(call.func), arg);
            if !outs.is_empty() {
                return Ok(outs
                    .into_iter()
                    .map(|(name, ty)| CompositeAttr { name, ty: TypeId::of(ty), dropped: false })
                    .collect());
            }
        }
        if let Some(fields) = super::record_fields::fields_of(b, arg) {
            return Ok(fields.into_iter().map(|(name, ty)| CompositeAttr { name, ty, dropped: false }).collect());
        }
        // PG follows a column down to what makes it, and fails there if that has no row type. Of
        // any other expression it only asks for the row type.
        let shape = super::record_shape::record_fields(b, arg);
        let column = matches!(arg.kind, ExprKind::Column(_));
        let error = match shape {
            super::record_shape::Shape::Fields(fields) => {
                return Ok(fields
                    .into_iter()
                    .map(|(name, ty)| CompositeAttr { name, ty, dropped: false })
                    .collect());
            }
            super::record_shape::Shape::Unknown if column => {
                return Err(diag::unsupported_construct("field selection from a record of unknown structure", pos));
            }
            _ if column || what == "*" => {
                PgError::new(SqlState::WRONG_OBJECT_TYPE, "record type has not been registered")
            }
            _ => PgError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("could not identify column \"{what}\" in record data type"),
            ),
        };
        // PG's "record type has not been registered" has no position.
        let pos = if error.sqlstate == SqlState::UNDEFINED_COLUMN { pos } else { None };
        return Err(diag::with_position(error, pos));
    }
    let is_composite = env.type_info(base).map(|t| t.is_composite()).unwrap_or(false);
    if !is_composite {
        let msg = format!(
            "column notation .{} applied to type {}, which is not a composite type",
            what,
            b.type_name(arg.ty)
        );
        return Err(diag::with_position(PgError::new(SqlState::WRONG_OBJECT_TYPE, msg), pos));
    }
    let Some(fields) = env.composite_fields(base) else {
        return Err(PgError::internal(format!("cache lookup failed for composite type {base}")));
    };
    Ok(fields
        .iter()
        .map(|f| CompositeAttr { name: f.name.clone(), ty: f.type_id, dropped: f.dropped })
        .collect())
}

/// The field called `name` of `arg`, when `arg` is of a composite type that has one.
pub(super) fn named_field(b: &Binder<'_>, arg: BoundExpr, name: &str) -> Option<BoundExpr> {
    let env: &dyn TypeEnv = b.env;
    let fields = env.composite_fields(registry::base_type(env, arg.ty.oid))?;
    let (i, f) = fields.iter().enumerate().find(|(_, f)| !f.dropped && f.name == name)?;
    let attnum = i16::try_from(i + 1).ok()?;
    Some(field_of(arg, attnum, f.name.clone(), f.type_id))
}

/// Field `field` of a composite value. A field of a whole-row reference is the column itself (PG
/// `ParseComplexProjection`), so `(t.*).id` and `t.id` are one expression.
fn field_of(arg: BoundExpr, field: i16, field_name: String, ty: TypeId) -> BoundExpr {
    match arg.kind {
        ExprKind::Column(row) if row.attnum == 0 => {
            BoundExpr::new(ExprKind::Column(ColumnRef { attnum: field, ..row }), ty)
        }
        _ => BoundExpr::new(ExprKind::FieldSelect(Box::new(FieldSelect { arg, field, field_name })), ty),
    }
}

/// 1-based attribute number of the `i`-th (0-based) attribute, as `FieldSelect::field` stores it.
fn field_number(i: usize) -> Result<i16> {
    i16::try_from(i + 1).map_err(|_| PgError::internal("composite attribute number out of range"))
}

/// `.name` / `.*` / `.1` after a value (one step of a field chain).
fn bind_dot(b: &mut Binder, cur: BoundArg, field_expr: &Expr, ec: ExprCtx) -> Result<BoundArg> {
    match field_expr {
        Expr::Identifier(id) => {
            let pos = b.pos_span(id.span);
            // PG points an unknown field at the value it was taken from.
            let found = select_field(b, cur.expr.clone(), id, cur.pos.or(pos));
            let expr = match found {
                Ok(expr) => expr,
                Err(missing) if missing.sqlstate == SqlState::UNDEFINED_COLUMN => {
                    // PG `ParseComplexProjection`: a name that is no field of the composite is a function
                    // of that composite (`(p.hobbies).equipment` is `equipment(p.hobbies)`). Without such a
                    // function the column error stands.
                    let name = b.ident(id);
                    let args = vec![BoundArg::new(cur.expr, cur.pos)];
                    match super::expr_func::resolve_and_build_call(b, None, &name, args, vec![None], false, pos, ec) {
                        Ok(call) => call,
                        Err(e) if e.sqlstate == SqlState::UNDEFINED_FUNCTION => return Err(missing),
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            };
            Ok(BoundArg::new(expr, pos))
        }
        Expr::Wildcard(_) => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "row expansion via \"*\" is not supported here",
        )),
        Expr::Value(v) => Err(diag::syntax_error_near(&v.value.to_string(), cur.pos)),
        other => {
            let text = other.to_string();
            Err(diag::syntax_error_near(&text, cur.pos))
        }
    }
}

/// One subscript position as an int4 expression (PG transformContainerSubscripts, COERCION_ASSIGNMENT).
pub(super) fn bind_index(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    match coerce::try_coerce(b, &arg, TypeId::INT4, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(expr) => Ok(expr),
        None => Err(diag::with_position(
            PgError::new(SqlState::DATATYPE_MISMATCH, "array subscript must have type integer"),
            arg.pos,
        )),
    }
}

/// `jsonb[...]` read (PG `jsonbsubs.c`): the positions form one JSONB path, so the result is
/// always jsonb and a lookup of the wrong kind or out of range is NULL. Slices are rejected. An unknown-typed
/// subscript is text; any other subscript must coerce implicitly to exactly one of integer or text.
fn bind_jsonb_subscripts(b: &mut Binder, cur: BoundArg, chain: &[AccessExpr], ec: ExprCtx) -> Result<BoundArg> {
    let pos = cur.pos;
    let mut items = Vec::with_capacity(chain.len());
    for access in chain {
        let AccessExpr::Subscript(sub) = access else {
            return Err(PgError::internal("bind_subscripts: non-subscript access in a subscript run"));
        };
        let (key_expr, key_pos) = bind_jsonb_key(b, sub, ec)?;
        // A textual key is read according to each actual container: a key in an object or an
        // integer index in an array.
        let key = coerce::coerce_strict(b, &BoundArg::new(key_expr, key_pos), TypeId::TEXT, CastContext::Explicit, CoercionForm::Implicit)?;
        items.push(SubscriptItem { lower: Some(key), upper: None });
    }
    let jsonb = TypeId::of(oids::JSONB);
    let array = coerce::coerce_strict(b, &cur, jsonb, CastContext::Implicit, CoercionForm::Implicit)?;
    let node = SubscriptExpr { array, subscripts: items, is_slice: false };
    Ok(BoundArg::new(BoundExpr::new(ExprKind::Subscript(Box::new(node)), jsonb), pos))
}

/// One jsonb subscript as an integer or text expression, with its position.
fn bind_jsonb_key(b: &mut Binder, sub: &Subscript, ec: ExprCtx) -> Result<(BoundExpr, Option<u32>)> {
    let index = match sub {
        Subscript::Index { index } => index,
        Subscript::Slice { lower_bound, upper_bound, .. } => {
            let err = PgError::new(SqlState::DATATYPE_MISMATCH, "jsonb subscript does not support slices");
            return Err(match upper_bound.as_ref().or(lower_bound.as_ref()) {
                Some(bound) => diag::with_position(err, bind_arg(b, bound, ec)?.pos),
                None => err,
            });
        }
    };
    let key = bind_arg(b, index, ec)?;
    let key_pos = key.pos;
    let key_oid = registry::base_type(b.env, key.ty().oid);
    let as_int = if key_oid == oids::UNKNOWN {
        None
    } else {
        coerce::try_coerce(b, &key, TypeId::INT4, CastContext::Implicit, CoercionForm::Implicit)?
    };
    let as_text = coerce::try_coerce(b, &key, TypeId::TEXT, CastContext::Implicit, CoercionForm::Implicit)?;
    match (as_int, as_text) {
        (Some(expr), None) | (None, Some(expr)) => Ok((expr, key_pos)),
        (as_int, as_text) => {
            let msg = format!("subscript type {} is not supported", b.type_name(key.ty()));
            let hint = if as_int.is_some() && as_text.is_some() {
                "jsonb subscript must be coercible to only one type, integer or text."
            } else {
                "jsonb subscript must be coercible to either integer or text."
            };
            Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg).with_hint(hint), key_pos))
        }
    }
}

/// The subscripts of an assignment into jsonb.
pub(super) fn bind_jsonb_assign_subscripts(
    b: &mut Binder,
    chain: &[AccessExpr],
    ec: ExprCtx,
) -> Result<Vec<SubscriptItem>> {
    let mut items = Vec::with_capacity(chain.len());
    for access in chain {
        let AccessExpr::Subscript(sub) = access else {
            return Err(PgError::internal("jsonb assignment: non-subscript access"));
        };
        let (key, _) = bind_jsonb_key(b, sub, ec)?;
        items.push(SubscriptItem { lower: Some(key), upper: None });
    }
    Ok(items)
}

/// Whether `ty` is a user type declared with ELEMENT, which PostgreSQL subscripts as raw memory.
pub(super) fn is_raw_array(env: &dyn TypeEnv, ty: Oid) -> bool {
    ty >= pgarbor_common::FIRST_NORMAL_OID && env.type_info(ty).is_some_and(|t| t.typtype == b'b' && t.elem != 0 && t.input != "array_in")
}

pub(super) fn raw_array_unsupported() -> PgError {
    PgError::unimplemented("CAT-18", "subscripting a user type declared with ELEMENT")
}

/// A run of consecutive `[..]` accesses applied to `cur` (PG groups them into one SubscriptingRef).
pub(super) fn bind_subscripts(b: &mut Binder, cur: BoundArg, chain: &[AccessExpr], ec: ExprCtx) -> Result<BoundArg> {
    let pos = cur.pos;
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, cur.ty().oid);
    if base == oids::JSONB {
        return bind_jsonb_subscripts(b, cur, chain, ec);
    }
    // `point`, `line`, `lseg` and `box` subscript like fixed-length arrays (pg_type.typelem).
    let fixed_length = match base {
        oids::POINT | oids::LINE => Some(oids::FLOAT8),
        oids::LSEG | oids::BOX => Some(oids::POINT),
        // `name` is 64 bytes of "char".
        oids::NAME => Some(oids::CHAR),
        _ => None,
    };
    let elem = match fixed_length.or_else(|| registry::element_type_of(env, base)) {
        Some(elem) => elem,
        None if is_raw_array(env, base) => return Err(raw_array_unsupported()),
        None => {
            let msg = format!(
                "cannot subscript type {} because it does not support subscripting",
                b.type_name(TypeId::of(base))
            );
            return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
        }
    };
    // A slice anywhere makes every subscript a slice; a plain index then becomes [1:idx].
    let is_slice = chain.iter().any(|a| matches!(a, AccessExpr::Subscript(Subscript::Slice { .. })));
    if is_slice && fixed_length.is_some() {
        let msg = "slices of fixed-length arrays not implemented";
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
    }
    let mut items: Vec<SubscriptItem> = Vec::with_capacity(chain.len());
    for access in chain {
        let AccessExpr::Subscript(sub) = access else {
            return Err(PgError::internal("bind_subscripts: non-subscript access in a subscript run"));
        };
        match sub {
            Subscript::Index { index } => {
                let ix = bind_index(b, index, ec)?;
                if is_slice {
                    let one = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
                    items.push(SubscriptItem { lower: Some(one), upper: Some(ix) });
                } else {
                    items.push(SubscriptItem { lower: Some(ix), upper: None });
                }
            }
            Subscript::Slice { lower_bound, upper_bound, stride } => {
                if stride.is_some() {
                    return Err(diag::syntax_error_near(":", pos));
                }
                let lower = match lower_bound {
                    Some(x) => Some(bind_index(b, x, ec)?),
                    None => None,
                };
                let upper = match upper_bound {
                    Some(x) => Some(bind_index(b, x, ec)?),
                    None => None,
                };
                items.push(SubscriptItem { lower, upper });
            }
        }
    }
    // A domain over an array is read through its base array type.
    let array = if cur.ty().oid == base {
        cur.expr
    } else {
        match coerce::try_coerce(b, &cur, TypeId::of(base), CastContext::Implicit, CoercionForm::Implicit)? {
            Some(expr) => expr,
            None => return Err(PgError::internal("subscript: domain does not coerce to its base array type")),
        }
    };
    let ty = if is_slice { TypeId::of(base) } else { TypeId::of(elem) };
    let node = SubscriptExpr { array, subscripts: items, is_slice };
    Ok(BoundArg::new(BoundExpr::new(ExprKind::Subscript(Box::new(node)), ty), pos))
}

fn single_interval_field(f: &DateTimeField) -> Option<IntervalFields> {
    match f {
        DateTimeField::Year => Some(IntervalFields::Year),
        DateTimeField::Month => Some(IntervalFields::Month),
        DateTimeField::Day => Some(IntervalFields::Day),
        DateTimeField::Hour => Some(IntervalFields::Hour),
        DateTimeField::Minute => Some(IntervalFields::Minute),
        DateTimeField::Second => Some(IntervalFields::Second),
        _ => None,
    }
}

fn pair_interval_field(lead: &DateTimeField, last: &DateTimeField) -> Option<IntervalFields> {
    match (lead, last) {
        (DateTimeField::Year, DateTimeField::Month) => Some(IntervalFields::YearToMonth),
        (DateTimeField::Day, DateTimeField::Hour) => Some(IntervalFields::DayToHour),
        (DateTimeField::Day, DateTimeField::Minute) => Some(IntervalFields::DayToMinute),
        (DateTimeField::Day, DateTimeField::Second) => Some(IntervalFields::DayToSecond),
        (DateTimeField::Hour, DateTimeField::Minute) => Some(IntervalFields::HourToMinute),
        (DateTimeField::Hour, DateTimeField::Second) => Some(IntervalFields::HourToSecond),
        (DateTimeField::Minute, DateTimeField::Second) => Some(IntervalFields::MinuteToSecond),
        _ => None,
    }
}

/// `INTERVAL <lead> [TO <last>]` field qualifier, mapped to the sqlparser form.
fn interval_fields(
    lead: Option<&DateTimeField>,
    last: Option<&DateTimeField>,
    pos: Option<u32>,
) -> Result<Option<IntervalFields>> {
    let unsupported = || diag::unsupported_construct("INTERVAL field qualifier", pos);
    match (lead, last) {
        (None, None) => Ok(None),
        (Some(l), None) => match single_interval_field(l) {
            Some(f) => Ok(Some(f)),
            None => Err(unsupported()),
        },
        (Some(l), Some(r)) => match pair_interval_field(l, r) {
            Some(f) => Ok(Some(f)),
            None => Err(unsupported()),
        },
        (None, Some(_)) => Err(unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collation_for_formats_names_and_untyped_literals() -> Result<()> {
        use crate::binder::context::{BindContext, BindSession};
        use crate::ir::BoundStatement;
        use pgarbor_types::context::IoConfig;

        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let raw = crate::parse_one(
            r#"SELECT COLLATION FOR (NULL::text), COLLATION FOR ('a' COLLATE "C"), COLLATION FOR ('a')"#,
        )?;
        let BoundStatement::Query(query) = crate::bind(&raw, &ctx)?.statement else {
            unreachable!("expected a query");
        };
        let targets = &query.as_select().expect("expected SELECT").target_list;
        // The call reads its collation when it runs, so the binder records the input collation of each call:
        // the default collation, "C", and none for an untyped literal (PostgreSQL 18.6 gives "default", "C", NULL).
        let input = |i: usize| match &targets[i].expr.kind {
            ExprKind::FuncCall(f) if f.func == PG_COLLATION_FOR => Some(f.input_collation),
            _ => None,
        };
        assert_eq!(input(0), Some(oids::DEFAULT_COLLATION));
        assert_eq!(input(1), Some(oids::C_COLLATION));
        assert_eq!(input(2), Some(0));
        Ok(())
    }

    fn int4_const(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn array_of(n: usize, multidims: bool) -> BoundExpr {
        let elements: Vec<BoundExpr> = (0..n).map(|i| int4_const(i as i32)).collect();
        BoundExpr::new(
            ExprKind::Array(Box::new(ArrayExpr { elements, elem_type: oids::INT4, multidims })),
            TypeId::of(1007),
        )
    }

    #[test]
    fn case_conflict_points_to_first_incompatible_result() {
        let env = registry::builtin_env();
        let results = [
            BoundArg::new(BoundExpr::null(TypeId::of(oids::UNKNOWN)), Some(41)),
            BoundArg::new(int4_const(1), Some(12)),
            BoundArg::new(int4_const(2), Some(23)),
            BoundArg::new(array_of(1, false), Some(34)),
        ];
        assert_eq!(case_mismatch_position(env, &results[..3]), None);
        assert_eq!(case_mismatch_position(env, &results), Some(34));
        let reversed = [BoundArg::new(array_of(1, false), Some(35)), BoundArg::new(int4_const(1), Some(28))];
        assert_eq!(case_mismatch_position(env, &reversed), Some(28));
    }

    #[test]
    fn the_uncast_empty_array_is_the_one_located() {
        let src = SourceMap::new("SELECT ARRAY[]::int[], CAST(ARRAY[] AS int[]), ARRAY[]");
        assert_eq!(uncast_empty_array_pos(&src), Some(48));
    }

    #[test]
    fn empty_array_is_42p18_with_cast_hint() {
        let e = empty_array_error(Some(8));
        assert_eq!(e.sqlstate.code(), "42P18");
        assert_eq!(e.message, "cannot determine type of empty array");
        assert_eq!(e.position, Some(8));
        assert_eq!(
            e.hint.as_deref(),
            Some("Explicitly cast to the desired type, for example ARRAY[]::integer[].")
        );
    }

    #[test]
    fn sibling_dims_accepts_equal_and_rejects_different_lengths() {
        let same = [array_of(2, false), array_of(2, false)];
        assert_eq!(sibling_dims(&same, None).ok().flatten(), Some(vec![2]));

        let different = [array_of(2, false), array_of(1, false)];
        match sibling_dims(&different, None) {
            Err(e) => assert_eq!(e.sqlstate.code(), "2202E"),
            Ok(_) => panic!("mismatched sub-array dimensions must be rejected"),
        }
    }

    #[test]
    fn sibling_dims_skips_unknown_siblings() {
        let mixed = [array_of(3, false), int4_const(7)];
        assert_eq!(sibling_dims(&mixed, None).ok().flatten(), Some(vec![3]));
    }

    #[test]
    fn interval_field_qualifiers_map_to_sqlparser_forms() {
        assert!(matches!(interval_fields(None, None, None), Ok(None)));
        assert!(matches!(
            interval_fields(Some(&DateTimeField::Day), None, None),
            Ok(Some(IntervalFields::Day))
        ));
        assert!(matches!(
            interval_fields(Some(&DateTimeField::Year), Some(&DateTimeField::Month), None),
            Ok(Some(IntervalFields::YearToMonth))
        ));
        assert!(matches!(
            interval_fields(Some(&DateTimeField::Hour), Some(&DateTimeField::Second), None),
            Ok(Some(IntervalFields::HourToSecond))
        ));
        // YEAR TO DAY is not a PostgreSQL interval qualifier.
        assert!(interval_fields(Some(&DateTimeField::Year), Some(&DateTimeField::Day), None).is_err());
    }

    #[test]
    fn interval_second_precision_binds_as_fractional_precision() -> Result<()> {
        use crate::binder::context::{BindContext, BindSession};
        use pgarbor_types::context::IoConfig;

        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        // PG gram.y `SECOND_P '(' Iconst ')'`: `(2)` is the fractional-seconds precision, not unsupported.
        for sql in ["SELECT interval '1.234' second(2)", "SELECT interval '1 2:03:04.5678' day to second(2)"] {
            let raw = crate::parse_one(sql)?;
            crate::bind(&raw, &ctx)?;
        }
        Ok(())
    }

    #[test]
    fn row_fields_are_numbered_from_one() {
        assert_eq!(field_number(0).ok(), Some(1));
        assert_eq!(field_number(1).ok(), Some(2));
    }
}
