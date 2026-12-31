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
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::registry;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::Spanned;
use sqlparser::ast::{DataType, DateTimeField, Expr, IntervalFields};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::expr_ops::make_op;
use super::literal::bind_typed_string;
use crate::diag;
use crate::ir::{ArrayExpr, BoundExpr, CaseArm, CaseExpr, CoercionForm, CollateExpr, ExprKind, MinMaxExpr, NullIfExpr, OpExpr};

#[path = "expr_misc_access.rs"]
mod access;
#[cfg(test)]
#[path = "expr_misc_tests.rs"]
mod tests;

pub(crate) use access::field_dependency;
pub(super) use access::{bind_jsonb_assign_subscripts, bind_subscripts, is_raw_array, named_field, raw_array_unsupported};
pub use access::{
    bind_composite_row_literal, bind_field_access, bind_row, bind_row_literal_as, expand_composite, row_from_args,
    row_keep_unknown, row_literal_elems, select_field,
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
        Some(p) if p > max && i32::try_from(p).is_ok() => {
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
