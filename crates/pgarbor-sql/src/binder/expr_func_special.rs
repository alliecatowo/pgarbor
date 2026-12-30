//! Special SQL function syntax (`EXTRACT`, `SUBSTRING`, `POSITION`, `OVERLAY`, `TRIM`,
//! `CEIL`, `FLOOR`, `IS NORMALIZED`, SQL value functions, `ROW`, collation checks, SRF placement).
use std::borrow::Cow;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::cast::{find_cast, CastPathway};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{oids, registry, Datum, TypeEnv, TypeId};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};
use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::{
    CeilFloorKind, DateTimeField, DuplicateTreatment, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, SelectItemQualifiedWildcardKind, Spanned, TrimWhereField,
    Value,
};

use super::super::coerce;
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::{bind_arg, collate_keyword_pos};
use super::super::expr_agg;
use super::super::expr_misc;
use super::super::expr_sublink;
use super::super::target;
use super::{is_star_call, pg_call, resolve_and_build_call, MAX_TIME_PRECISION, PG_CATALOG};
use crate::diag::{self, ExprClause};
use crate::ir::{BoolExpr, BoolOp, BoundExpr, CoercionForm, ExprKind, SqlValueOp};

/// `CURRENT_DATE` & co. `precision`: optional typmod argument (`CURRENT_TIMESTAMP(3)`; > 6 is a
/// WARNING `TIMESTAMP(7) precision reduced to maximum allowed, 6` and clamps). Result types:
/// current_date `date`, current_time `timetz`, current_timestamp `timestamptz`, localtime `time`,
/// localtimestamp `timestamp`, current_role/current_user/session_user/user `name`,
/// current_catalog `name`, current_schema `name` (typmod from precision for the time ones).
pub fn bind_sql_value_function(b: &mut Binder, op: SqlValueOp, precision: Option<i32>, pos: Option<u32>) -> Result<BoundExpr> {
    // (type OID, time kind name and whether WITH TIME ZONE applies) for the precision checks.
    let (oid, prec_kind): (Oid, Option<(&'static str, bool)>) = match op {
        SqlValueOp::CurrentDate => (oids::DATE, None),
        SqlValueOp::CurrentTime => (oids::TIMETZ, Some(("TIME", true))),
        SqlValueOp::CurrentTimestamp => (oids::TIMESTAMPTZ, Some(("TIMESTAMP", true))),
        SqlValueOp::LocalTime => (oids::TIME, Some(("TIME", false))),
        SqlValueOp::LocalTimestamp => (oids::TIMESTAMP, Some(("TIMESTAMP", false))),
        SqlValueOp::CurrentRole
        | SqlValueOp::CurrentUser
        | SqlValueOp::SessionUser
        | SqlValueOp::User
        | SqlValueOp::CurrentCatalog
        | SqlValueOp::CurrentSchema => (oids::NAME, None),
        SqlValueOp::LostColumn { expected, .. } => (expected, None),
    };
    let typmod = match (precision, prec_kind) {
        (Some(p), Some((kind, istz))) => anytime_typmod(b, kind, istz, p, pos)?,
        _ => -1,
    };
    Ok(BoundExpr::new(ExprKind::SqlValue(op), TypeId::new(oid, typmod)))
}

/// Marks the `extract` call of `EXTRACT(field FROM src)` so the deparser keeps the SQL syntax.
pub(super) fn mark_sql_extract(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_extract = true;
    }
    e
}

/// Marks the `normalize` call of `NORMALIZE(src, form)` (the unicode_normal_form keyword form) so the
/// deparser keeps the SQL syntax.
pub(super) fn mark_sql_normalize(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_normalize = true;
    }
    e
}

/// Position of the `substring`/`substr`/`ceil`/`floor` keyword that opens a call whose first argument is `operand`:
/// the word before the `(` and blanks that precede the operand's first token.
pub(super) fn call_keyword_pos(src: &crate::source::SourceMap, operand: &Expr) -> Option<u32> {
    let text = src.text();
    let start = src.byte_offset(operand.span().start)?;
    let head = text.get(..start)?.trim_end_matches(|c: char| c == '(' || c.is_whitespace());
    ["substring", "substr", "ceil", "floor"].into_iter().find_map(|kw| {
        let at = head.len().checked_sub(kw.len())?;
        head.get(at..)?.eq_ignore_ascii_case(kw).then(|| src.pos_of_byte(at))
    })
}

/// `Extract`, `Substring`, `Position`, `Overlay`, `Trim`, `Ceil`, `Floor` forms (module docs
/// "Special syntax"). `e` is the whole `Expr`; only those variants are passed.
pub fn bind_special_syntax(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(e);
    match e {
        Expr::Extract { field, expr, .. } => {
            let field_arg = BoundArg::new(
                BoundExpr::constant(Datum::text(extract_field_name(field)), TypeId::of(oids::UNKNOWN)),
                pos,
            );
            let src = bind_arg(b, expr, ec)?;
            let call = pg_call(b, "extract", vec![field_arg, src], pos, ec)?;
            Ok(mark_sql_extract(call))
        }
        Expr::Substring { expr, substring_from, substring_for, special, shorthand } => {
            let mut args = vec![bind_arg(b, expr, ec)?];
            if let Some(from) = substring_from {
                args.push(bind_arg(b, from, ec)?);
            } else if substring_for.is_some() {
                // gram.y `substr_list: a_expr FOR a_expr` is `substring(a, 1, b)`.
                args.push(BoundArg::new(BoundExpr::constant(Datum::Int4(1), TypeId::INT4), pos));
            }
            if let Some(for_expr) = substring_for {
                let length = bind_arg(b, for_expr, ec)?;
                if substring_from.is_none() {
                    // PostgreSQL inserts an explicit int4 cast for SUBSTRING(s FOR length).
                    let cast = coerce::coerce_strict(
                        b,
                        &length,
                        TypeId::INT4,
                        CastContext::Explicit,
                        CoercionForm::Explicit,
                    )?;
                    args.push(BoundArg::new(cast, length.pos));
                } else {
                    args.push(length);
                }
            }
            let name = if *shorthand { "substr" } else { "substring" };
            // Comma form, or no FROM/FOR: gram.y reads `SUBSTRING(...)`/`SUBSTR(...)` as an ordinary
            // call, so resolution errors are reported at the function name rather than at the argument.
            let plain = *shorthand || *special || (substring_from.is_none() && substring_for.is_none());
            let call_pos = if plain {
                call_keyword_pos(b.src, expr).or(pos)
            } else {
                pos
            };
            // Only the FROM/FOR syntax names `pg_catalog.substring`.
            let schema = (!plain).then_some(PG_CATALOG);
            let n = args.len();
            let call = resolve_and_build_call(
                b,
                super::CallSpec { schema, name, args, arg_names: vec![None; n], variadic_kw: false, pos: call_pos },
                ec,
            )?;
            Ok(if plain { call } else { mark_sql_normalize(call) })
        }
        Expr::Position { expr, r#in } => {
            // PG: POSITION(needle IN haystack) -> position(haystack, needle).
            let haystack = bind_arg(b, r#in, ec)?;
            let needle = bind_arg(b, expr, ec)?;
            pg_call(b, "position", vec![haystack, needle], pos, ec).map(mark_sql_normalize)
        }
        Expr::Overlay { expr, overlay_what, overlay_from, overlay_for } => {
            let mut args = vec![
                bind_arg(b, expr, ec)?,
                bind_arg(b, overlay_what, ec)?,
                bind_arg(b, overlay_from, ec)?,
            ];
            if let Some(for_expr) = overlay_for {
                args.push(bind_arg(b, for_expr, ec)?);
            }
            pg_call(b, "overlay", args, pos, ec).map(mark_sql_normalize)
        }
        Expr::Trim { trim_where, trim_what, expr, trim_characters } => {
            let name = match trim_where {
                Some(TrimWhereField::Leading) => "ltrim",
                Some(TrimWhereField::Trailing) => "rtrim",
                _ => "btrim",
            };
            let mut args = vec![bind_arg(b, expr, ec)?];
            if let Some(what) = trim_what {
                args.push(bind_arg(b, what, ec)?);
            } else if let Some(chars) = trim_characters {
                match chars.as_slice() {
                    [] => {}
                    [one] => args.push(bind_arg(b, one, ec)?),
                    _ => return Err(diag::syntax("syntax error", pos)),
                }
            }
            pg_call(b, name, args, pos, ec).map(mark_sql_normalize)
        }
        Expr::IsNormalized { expr, form, negated } => {
            let omitted = form.is_none();
            let form = form.as_ref().map_or_else(|| "NFC".to_string(), |f| f.to_string());
            let args = vec![
                bind_arg(b, expr, ec)?,
                BoundArg::new(BoundExpr::constant(Datum::text(form), TypeId::of(oids::UNKNOWN)), pos),
            ];
            let mut call = mark_sql_normalize(pg_call(b, "is_normalized", args, pos, ec)?);
            if omitted {
                call = mark_sql_extract(call);
            }
            if !*negated {
                return Ok(call);
            }
            Ok(BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Not, args: vec![call] })), TypeId::BOOL))
        }
        Expr::Ceil { expr, field } => ceil_floor(b, "ceil", expr, field, pos, ec),
        Expr::Floor { expr, field } => ceil_floor(b, "floor", expr, field, pos, ec),
        _ => Err(PgError::internal("binder: bind_special_syntax called on a non-special expression")),
    }
}

/// Whether the call has any argument at all.
fn has_args(f: &Function) -> bool {
    match &f.args {
        FunctionArguments::None => false,
        FunctionArguments::List(list) => !list.args.is_empty(),
        FunctionArguments::Subquery(_) => true,
    }
}

/// The plain positional expressions of a call (for the special forms that take a fixed argument
/// list). Named arguments, `*`, DISTINCT and ORDER BY inside the call are syntax errors.
pub(super) fn plain_exprs(f: &Function, pos: Option<u32>) -> Result<Vec<Cow<'_, Expr>>> {
    let list = match &f.args {
        FunctionArguments::None => return Ok(Vec::new()),
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
        FunctionArguments::List(list) => list,
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() || !f.within_group.is_empty() {
        return Err(diag::syntax("syntax error", pos));
    }
    let mut out = Vec::with_capacity(list.args.len());
    for a in &list.args {
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(Cow::Borrowed(e)),
            FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(row)) => {
                out.push(Cow::Owned(Expr::QualifiedWildcard(row.clone(), AttachedToken::empty())));
            }
            _ => return Err(diag::syntax("syntax error", pos)),
        }
    }
    Ok(out)
}

fn refs<'e>(exprs: &'e [Cow<'_, Expr>]) -> Vec<&'e Expr> {
    exprs.iter().map(Cow::as_ref).collect()
}


/// `ROW(..)`: like [`plain_exprs`], but `t.*` arguments expand to the columns of `t`
/// (PG `transformExpressionList` expands `A_Star` references for a row constructor).
fn bind_row_call(b: &mut Binder, f: &Function, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let fields = bind_row_call_fields(b, f, pos, ec)?;
    expr_misc::row_from_args(b, fields)
}

/// Fields of a row constructor written as `(a, b)` or `ROW(...)`; `None` for any other expression.
pub(in super::super) fn bind_row_fields(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<Option<Vec<BoundArg>>> {
    match e {
        Expr::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(bind_arg(b, item, ec)?);
            }
            Ok(Some(out))
        }
        Expr::Function(f) if is_row_keyword(f) => {
            let pos = b.pos(e);
            bind_row_call_fields(b, f, pos, ec).map(Some)
        }
        _ => Ok(None),
    }
}

/// Is `f` the `ROW(...)` constructor (the unquoted keyword, not a function named "row")?
pub(in super::super) fn is_row_keyword(f: &Function) -> bool {
    match f.name.0.as_slice() {
        [sqlparser::ast::ObjectNamePart::Identifier(id)] => id.quote_style.is_none() && id.value.eq_ignore_ascii_case("row"),
        _ => false,
    }
}

fn bind_row_call_fields(b: &mut Binder, f: &Function, pos: Option<u32>, ec: ExprCtx) -> Result<Vec<BoundArg>> {
    let list = match &f.args {
        FunctionArguments::None => return Ok(Vec::new()),
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
        FunctionArguments::List(list) => list,
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() || !f.within_group.is_empty() {
        return Err(diag::syntax("syntax error", pos));
    }
    let mut out: Vec<BoundArg> = Vec::with_capacity(list.args.len());
    for a in &list.args {
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(bind_arg(b, e, ec)?),
            FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                let apos = b.qual(name)?.pos;
                let kind = SelectItemQualifiedWildcardKind::ObjectName(name.clone());
                for (_, e) in target::bind_qualified_star(b, &kind, ec, apos)? {
                    out.push(BoundArg::new(e, apos));
                }
            }
            _ => return Err(diag::syntax("syntax error", pos)),
        }
    }
    Ok(out)
}

/// Where PostgreSQL's parser gives up on `position(..)` without `IN`: the first comma of the call, or
/// its closing parenthesis.
fn position_syntax_error(b: &Binder, pos: Option<u32>) -> PgError {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, b.src.text()).tokenize_with_location().unwrap_or_default();
    let mut depth = 0usize;
    for t in tokens.iter().skip_while(|t| b.src.char_pos(t.span.start) < pos) {
        let near = match t.token {
            Token::LParen => {
                depth += 1;
                continue;
            }
            Token::RParen if depth > 1 => {
                depth -= 1;
                continue;
            }
            Token::RParen => ")",
            Token::Comma if depth == 1 => ",",
            _ => continue,
        };
        return diag::syntax_error_near(near, b.src.char_pos(t.span.start));
    }
    diag::syntax_error_near(")", pos)
}

/// Special names handled without function lookup (module docs step 2). `None` when `name` is an
/// ordinary function name.
pub(super) fn bind_special_function(b: &mut Binder, name: &str, f: &Function, pos: Option<u32>, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let e = match name {
        // POSITION has only its `x IN y` form: the grammar refuses a plain argument list.
        "position" if matches!(f.name.0.as_slice(), [part] if part.as_ident().is_some_and(|i| i.quote_style.is_none())) => {
            return Err(position_syntax_error(b, pos));
        }
        "coalesce" => {
            let exprs = plain_exprs(f, pos)?;
            expr_misc::bind_coalesce(b, &refs(&exprs), pos, ec)?
        }
        "greatest" | "least" => {
            let exprs = plain_exprs(f, pos)?;
            expr_misc::bind_minmax(b, name == "greatest", &refs(&exprs), pos, ec)?
        }
        "nullif" => {
            let exprs = plain_exprs(f, pos)?;
            expr_misc::bind_nullif(b, &refs(&exprs), pos, ec)?
        }
        "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => {
            let op = match name {
                "current_date" => SqlValueOp::CurrentDate,
                "current_time" => SqlValueOp::CurrentTime,
                "current_timestamp" => SqlValueOp::CurrentTimestamp,
                "localtime" => SqlValueOp::LocalTime,
                _ => SqlValueOp::LocalTimestamp,
            };
            let precision = if name == "current_date" {
                if has_args(f) {
                    return Err(diag::syntax("syntax error", pos));
                }
                None
            } else {
                sql_value_precision(f, pos)?
            };
            bind_sql_value_function(b, op, precision, pos)?
        }
        "current_role" | "current_user" | "session_user" | "user" | "current_catalog" | "current_schema" => {
            let op = match name {
                "current_role" => SqlValueOp::CurrentRole,
                "current_user" => SqlValueOp::CurrentUser,
                "session_user" => SqlValueOp::SessionUser,
                "user" => SqlValueOp::User,
                "current_catalog" => SqlValueOp::CurrentCatalog,
                _ => SqlValueOp::CurrentSchema,
            };
            if has_args(f) {
                return Err(diag::syntax("syntax error", pos));
            }
            bind_sql_value_function(b, op, None, pos)?
        }
        // `COLLATION FOR (expr)` reaches here as the call `pg_collation_for(expr)` (parser::collation_for_as_function).
        "pg_collation_for" => {
            let exprs = plain_exprs(f, pos)?;
            let [arg] = exprs.as_slice() else {
                return Err(diag::syntax("syntax error", pos));
            };
            expr_misc::bind_collation_for(b, arg, ec)?
        }
        "grouping" => expr_agg::bind_grouping(b, f, ec)?,
        "merge_action" => super::super::merge::bind_merge_action(b, f, pos)?,
        "row" => bind_row_call(b, f, pos, ec)?,
        "array" => match &f.args {
            FunctionArguments::Subquery(q) => expr_sublink::bind_array_subquery(b, q, pos, ec)?,
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok(Some(e))
}

/// Precision argument of `CURRENT_TIME(n)` & co.: exactly one unsigned integer literal.
fn sql_value_precision(f: &Function, pos: Option<u32>) -> Result<Option<i32>> {
    let list = match &f.args {
        FunctionArguments::None => return Ok(None),
        FunctionArguments::List(list) => list,
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
    };
    let [arg] = list.args.as_slice() else {
        return Err(diag::syntax("syntax error", pos));
    };
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) = arg else {
        return Err(diag::syntax("syntax error", pos));
    };
    let Value::Number(text, _) = &v.value else {
        return Err(diag::syntax("syntax error", pos));
    };
    let n: i64 = text.parse().map_err(|_| diag::syntax("syntax error", pos))?;
    Ok(Some(n.clamp(i32::MIN as i64, i32::MAX as i64) as i32))
}

/// PG `anytime_typmod_check` / `anytimestamp_typmod_check` (date.c, timestamp.c): negative is an
/// error, above the maximum is a WARNING and clamps.
fn anytime_typmod(b: &mut Binder, kind: &str, istz: bool, typmod: i32, pos: Option<u32>) -> Result<i32> {
    let suffix = if istz { " WITH TIME ZONE" } else { "" };
    if typmod < 0 {
        return Err(diag::invalid_parameter_value(
            format!("{kind}({typmod}){suffix} precision must not be negative"),
            pos,
        ));
    }
    if typmod > MAX_TIME_PRECISION {
        b.notice(
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("{kind}({typmod}){suffix} precision reduced to maximum allowed, {MAX_TIME_PRECISION}"),
            )
            .with_severity(Severity::Warning),
        );
        return Ok(MAX_TIME_PRECISION);
    }
    Ok(typmod)
}

/// The `EXTRACT` field as PG's lower-case text constant.
pub(super) fn extract_field_name(field: &DateTimeField) -> String {
    match field {
        DateTimeField::Custom(id) => id.value.to_lowercase(),
        DateTimeField::Week(_) => "week".to_string(),
        DateTimeField::Millenium | DateTimeField::Millennium => "millennium".to_string(),
        other => other.to_string().to_lowercase(),
    }
}

/// `CEIL(x)` / `FLOOR(x)` and the scale form `CEIL(x, s)` (which is not PG and fails to resolve).
fn ceil_floor(b: &mut Binder, name: &str, expr: &Expr, field: &CeilFloorKind, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let mut args = vec![bind_arg(b, expr, ec)?];
    match field {
        CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) => {}
        CeilFloorKind::DateTimeField(_) => return Err(diag::syntax("syntax error", pos)),
        CeilFloorKind::Scale(v) => args.push(bind_arg(b, &Expr::Value(v.clone()), ec)?),
    }
    // CEIL and FLOOR are ordinary function names in PG's grammar: no `pg_catalog` is implied.
    let pos = call_keyword_pos(b.src, expr).or(pos);
    let n = args.len();
    resolve_and_build_call(
        b,
        super::CallSpec { schema: None, name, args, arg_names: vec![None; n], variadic_kw: false, pos },
        ec,
    )
}


/// Explicit collation of a call argument (PG `COLLATE_EXPLICIT` strength): the `COLLATE` clause
/// itself. Explicit collations flowing out of other operators and functions are not tracked yet.
pub(in super::super) fn explicit_collation(e: &BoundExpr) -> Option<Oid> {
    match &e.kind {
        ExprKind::Collate(c) => Some(c.collation),
        _ => None,
    }
}

/// PG `merge_collation_state` over the arguments of one call: two different explicit collations
/// conflict (42P21 `collation mismatch between explicit collations "a" and "b"`), reported at the
/// `COLLATE` clause of the second one.
pub(super) fn check_argument_collations(b: &Binder, f: &Function, args: &[BoundArg]) -> Result<()> {
    let mut first: Option<Oid> = None;
    for (i, arg) in args.iter().enumerate() {
        let Some(coll) = explicit_collation(&arg.expr) else {
            continue;
        };
        let Some(prev) = first else {
            first = Some(coll);
            continue;
        };
        if prev == coll {
            continue;
        }
        let msg = format!(
            "collation mismatch between explicit collations \"{}\" and \"{}\"",
            collation_name(b, prev)?,
            collation_name(b, coll)?
        );
        let pos = collate_clause_pos(b, f, i).or(arg.pos);
        return Err(diag::with_position(PgError::new(SqlState::COLLATION_MISMATCH, msg), pos));
    }
    Ok(())
}

/// Name of a collation for diagnostics (PG `get_collation_name`).
pub(in super::super) fn collation_name(b: &Binder, oid: Oid) -> Result<String> {
    let info = b.env.collation_info(oid);
    info.map(|c| c.name).ok_or_else(|| PgError::internal(format!("cache lookup failed for collation {oid}")))
}

/// Position of the `COLLATE` clause of call argument `index`, when that argument is written
/// `expr COLLATE name` (arguments past the positional list, such as WITHIN GROUP keys, have none).
fn collate_clause_pos(b: &Binder, f: &Function, index: usize) -> Option<u32> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let arg = list.args.get(index)?;
    let e = match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e,
        FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. } => e,
        FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. } => e,
        _ => return None,
    };
    let mut inner: &Expr = e;
    while let Expr::Nested(x) = inner {
        inner = &**x;
    }
    match inner {
        Expr::Collate { expr, .. } => collate_keyword_pos(b.src, expr),
        _ => None,
    }
}


/// PG `FuncNameAsType` cast call `type(arg)`: when the name is a type and a cast path exists in
/// the explicit context. `Ok(None)` leaves ordinary function resolution to the caller.
pub(super) fn function_style_cast(b: &mut Binder, schema: Option<&str>, name: &str, arg: &BoundArg) -> Result<Option<BoundExpr>> {
    let Some(oid) = b.env.lookup_cast_type(schema, name)? else {
        return Ok(None);
    };
    let source = arg.ty().oid;
    // PostgreSQL's func_get_detail excludes row-to-string I/O paths. Check the
    // resolved pathway so a declared cast with another method keeps its behavior.
    if registry::type_category(b.env, oid) == b'S'
        && (source == oids::RECORD || b.env.type_info(source).is_some_and(|ty| ty.typtype == b'c'))
        && matches!(find_cast(b.env, source, oid, CastContext::Explicit)?, Some(CastPathway::ViaIo))
    {
        return Ok(None);
    }
    coerce::try_coerce(b, arg, TypeId::of(oid), CastContext::Explicit, CoercionForm::ExplicitCall)
}

/// PG `ParseComplexProjection` (`ParseFuncOrColumn`): when no function matches `name(x)` and `x` is a composite
/// value with a field called `name`, the call is the field selection `x.name` (function notation). `None` for any
/// other shape, or when the composite has no such field, so the caller keeps the undefined-function error.
pub(super) fn complex_projection(
    b: &mut Binder,
    f: &Function,
    args: &[BoundArg],
    names: &[Option<String>],
    name: &str,
    pos: Option<u32>,
) -> Result<Option<BoundExpr>> {
    let [arg] = args else { return Ok(None) };
    if names.iter().any(|n| n.is_some()) || is_star_call(f) || f.over.is_some() || f.filter.is_some() {
        return Ok(None);
    }
    if !f.within_group.is_empty() {
        return Ok(None);
    }
    if let FunctionArguments::List(list) = &f.args
        && (list.duplicate_treatment == Some(DuplicateTreatment::Distinct) || !list.clauses.is_empty()) {
            return Ok(None);
        }
    let composite = matches!(arg.expr.kind, crate::ir::ExprKind::Row(_)) || {
        let base = registry::base_type(b.env, arg.expr.ty.oid);
        b.env.type_info(base).is_some_and(|t| t.is_composite())
    };
    if !composite {
        return Ok(None);
    }
    let field = sqlparser::ast::Ident::with_quote('"', name);
    match super::super::expr_misc::select_field(b, arg.expr.clone(), &field, arg.pos.or(pos)) {
        Ok(e) => Ok(Some(e)),
        Err(e) if e.sqlstate == SqlState::UNDEFINED_COLUMN => Ok(None),
        Err(e) => Err(e),
    }
}


/// A set in a function of FROM can only be that function itself (PG `transformRangeFunction`).
pub(super) fn reject_nested_from_srf(b: &Binder, args: &[BoundArg], ec: ExprCtx) -> Result<()> {
    if matches!(ec.clause, ExprClause::FunctionInFrom) && args.iter().any(|a| a.expr.contains_srf()) {
        let msg = "set-returning functions must appear at top level of FROM";
        return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg), b.last_srf_pos));
    }
    Ok(())
}

/// PG `check_srf_call_placement` for a call that returns a set.
pub(super) fn check_srf_placement(b: &mut Binder, retset: bool, ec: ExprCtx, pos: Option<u32>) -> Result<()> {
    if !retset {
        return Ok(());
    }
    b.last_srf_pos = pos;
    if b.agg_depth > 0 {
        return Err(diag::with_position(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "aggregate function calls cannot contain set-returning function calls",
            )
            .with_hint("You might be able to move the set-returning function into a LATERAL FROM item."),
            pos,
        ));
    }
    if ec.clause == ExprClause::FunctionInFrom {
        return Ok(());
    }
    if !ec.srf_ok {
        return Err(diag::srf_not_allowed(ec.clause, pos));
    }
    if let Ok(scope) = b.scope_mut() {
        scope.has_target_srfs = true;
    }
    Ok(())
}

/// 42809 wrong-kind error with the position of the call.
pub(super) fn wrong_kind(msg: String, pos: Option<u32>) -> PgError {
    diag::with_position(PgError::new(SqlState::WRONG_OBJECT_TYPE, msg), pos)
}
