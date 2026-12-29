//! Expression binding entry point and the simple expression forms (SQL-10).
//! PG references: `parse_expr.c` (`transformExprRecurse` is the dispatch; `transformColumnRef`,
//! `transformParamRef`, `transformTypeCast`, `transformCollateClause`, `transformBooleanTest`),
//! `parse_node.c`.
//!
//! [`bind_expr`] recursively converts one `sqlparser::ast::Expr` into a [`BoundExpr`] with a fully
//! resolved type. It is a dispatcher: each variant has an owner function, listed here so the
//! worker of THIS file only writes the "simple" arms and calls the others (their signatures are
//! frozen in the other modules).
//!
//! | `Expr` variant | handled by |
//! |---|---|
//! | `Identifier`, `CompoundIdentifier` | [`bind_column_ref`] (this file) |
//! | `Value` | `literal::bind_value` (placeholders -> `params::bind_param`) |
//! | `TypedString` | `literal::bind_typed_string` |
//! | `Nested(e)` | `bind_expr(e)` |
//! | `Cast{kind, expr, data_type, format}` / `Convert` | [`bind_cast`] (this file) |
//! | `IsNull`/`IsNotNull`/`IsTrue`/`IsNotTrue`/`IsFalse`/`IsNotFalse`/`IsUnknown`/`IsNotUnknown` | `expr_ops::bind_is_test` |
//! | `IsDistinctFrom`/`IsNotDistinctFrom` | `expr_ops::bind_distinct_from` |
//! | `BinaryOp`, `UnaryOp`, `Between`, `InList`, `Like`/`ILike`/`SimilarTo`/`RLike`, `AnyOp`/`AllOp`, `AtTimeZone` | `expr_ops::*` |
//! | `Function`, `Extract`, `Ceil`, `Floor`, `Position`, `Substring`, `Trim`, `Overlay` | `expr_func::*` |
//! | `Case`, `Array`, `Tuple`, `Collate`, `CompoundFieldAccess`/subscripts, `Interval` | `expr_misc::*` |
//! | `Exists`, `Subquery`, `InSubquery`, `InUnnest` | `expr_sublink::*` |
//! | `Wildcard`/`QualifiedWildcard` | only legal as `count(*)`/target list: 42601 `syntax error` here |
//! | `GroupingSets`/`Cube`/`Rollup` | only legal in GROUP BY: 42601 |
//! | `IsNormalized` | `expr_func::bind_special_syntax` |
//! | `IsJson` | internal error (rewritten by the parser) |
//! | all other variants (`JsonAccess`, `Prefixed`, `InUnnest`, `Struct`, `Named`, `Dictionary`, `Map`, `MatchAgainst`, `OuterJoin`, `Prior`, `Lambda`, `MemberOf`) | 42601 `syntax error at or near ...` via `diag::syntax_error_near` |
//!
//! ## Cross-cutting duties of `bind_expr`
//! * `b.enter(bytes)` / `b.leave(bytes)` around recursion (54001).
//! * Enforce `ExprCtx`: with `!ec.columns_ok`: DEFAULT expressions raise 42P10 `cannot use column reference in
//!   DEFAULT expression` at the column (oracle); LIMIT/OFFSET/VALUES bind with an EMPTY namespace, so
//!   `select 1 limit a` is the ordinary 42703 `column "a" does not exist` (oracle). Build the DEFAULT error
//!   with `PgError::new(SqlState::INVALID_COLUMN_REFERENCE, "cannot use column reference in DEFAULT expression")`.
//! * Sub-links when `!ec.sublinks_ok` -> 0A000 `cannot use subquery in {clause}`.
//!
//! ## Column references ([`bind_column_ref`])
//! `parts` = identifier parts (folded with `Binder::ident`):
//! 1. Candidate resolutions in PG order (`transformColumnRef`): 1 part `c`: column, else range-entry
//!    name (whole-row reference) ; 2 parts `a.b`: column `b` of table `a`; else column `a` then field
//!    `b` of its composite type (`ParseComplexProjection`); else whole-row `a` then field `b`;
//!    3 parts `s.t.c`; 4 parts `db.s.t.c` (db must equal the current database, else 0A000
//!    `cross-database references are not implemented`). Uses `scope::resolve_column`.
//! 2. A column reference found in a scope `levels_up > 0` is a correlated reference: the result is
//!    `Column{levels_up}`; mark the query level `has_sublinks` handling is not needed here.
//! 3. The Column node is created with `BoundExpr::column_at(.., pos)` (position kept for the
//!    grouping error).
//!
//! ## Casts ([`bind_cast`])
//! `expr::type` / `CAST(expr AS type)`: resolve the type (`types::resolve_data_type`), bind the
//! operand, and apply explicit coercion.
//! Special cases: `'literal'::type` converts the literal immediately; `NULL::type` is a typed NULL;
//! `$1::type` pins the parameter type to `type`; `expr::regclass` on a string constant resolves the
//! relation NOW to an OID (`'t'::regclass` -> 42P01 `relation "t" does not exist`); casts to array
//! types; `CAST(... FORMAT ...)`/`TRY_CAST`/`SAFE_CAST` -> 42601/0A000.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use sqlparser::ast::{BinaryOperator, CastKind, DataType, Expr, Ident, Spanned, UnaryOperator};

use super::context::{Binder, BoundArg, ExprCtx};
use super::{coerce, expr_func, expr_misc, expr_ops, expr_sublink, literal, scope, types};
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, CoercionForm, ExprKind, SqlValueOp};
use crate::source::SourceMap;

/// Bind an expression (dispatch table in the module docs).
pub fn bind_expr(b: &mut Binder, mut e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    // Redundant parentheses are not nesting: they do not count against the depth limit.
    while let Expr::Nested(inner) = e {
        e = inner;
    }
    let frame = frame_bytes(e);
    b.enter(frame)?;
    let result = dispatch(b, e, ec);
    b.leave(frame);
    result
}

/// Stack PG 18.6 uses for one level of this expression in the deepest of its passes, measured as
/// `max_stack_depth` / the nesting it accepts.
fn frame_bytes(e: &Expr) -> u32 {
    match e {
        // PG's grammar drops parentheses.
        Expr::Nested(_) => 0,
        Expr::UnaryOp { op: UnaryOperator::Not, .. } => 288,
        Expr::IsNull(_) | Expr::IsNotNull(_) | Expr::IsTrue(_) | Expr::IsNotTrue(_) | Expr::IsFalse(_)
        | Expr::IsNotFalse(_) | Expr::IsUnknown(_) | Expr::IsNotUnknown(_) | Expr::Collate { .. } => 224,
        // A cast to the type the operand has leaves nothing behind.
        Expr::Cast { expr, data_type, .. } => match &**expr {
            Expr::Cast { data_type: inner, .. } if inner == data_type => 176,
            _ => 512,
        },
        // These stop at the grammar's 10000 open symbols (`YYMAXDEPTH`) before the stack runs out.
        Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, .. } => 208,
        Expr::Exists { .. } => 272,
        Expr::InList { .. } => 304,
        Expr::Between { .. } => 416,
        Expr::Function(f) if f.name.0.len() == 1 && f.name.to_string().eq_ignore_ascii_case("row") => 416,
        _ => 512,
    }
}

/// Unquoted reserved keywords (PG `c_expr` cannot start with them): a bare one is a syntax error at
/// the keyword, not a column reference (DEFAULT alone has its own message, below).
const RESERVED_BARE_WORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "both", "case", "cast", "check",
    "collate", "column", "constraint", "create", "current_catalog", "current_date", "current_role", "current_time",
    "current_timestamp", "current_user", "default", "deferrable", "desc", "distinct", "do", "else", "end", "except",
    "false", "fetch", "for", "foreign", "from", "grant", "group", "having", "in", "initially", "intersect", "into",
    "lateral", "leading", "limit", "localtime", "localtimestamp", "not", "null", "offset", "on", "only", "or",
    "order", "placing", "primary", "references", "returning", "select", "session_user", "some", "symmetric",
    "system_user", "table", "then", "to", "trailing", "true", "union", "unique", "user", "using", "variadic", "when",
    "where", "window", "with",
];

/// Whether an identifier can name a column or relation rather than a bare SQL value keyword.
pub(super) fn is_column_identifier(id: &Ident) -> bool {
    if id.quote_style.is_some() {
        return true;
    }
    let name = id.value.to_ascii_lowercase();
    name != "current_schema" && !RESERVED_BARE_WORDS.contains(&name.as_str())
}

/// The dispatch table itself; `bind_expr` wraps it in `enter`/`leave`.
fn dispatch(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(e);
    match e {
        Expr::Identifier(id) => {
            let p = b.pos_span(id.span);
            // `CURRENT_ROLE` and `CURRENT_SCHEMA` are bare SQL value functions (the parser only knows the
            // other value keywords), so an unquoted use is never a column reference.
            if id.quote_style.is_none() {
                let op = match id.value.to_ascii_lowercase().as_str() {
                    "current_role" => Some(SqlValueOp::CurrentRole),
                    "current_schema" => Some(SqlValueOp::CurrentSchema),
                    _ => None,
                };
                if let Some(op) = op {
                    return expr_func::bind_sql_value_function(b, op, None, p);
                }
                // gram.y makes `SYSTEM_USER` a call of `pg_catalog.system_user()`.
                if id.value.eq_ignore_ascii_case("system_user") {
                    let name = "system_user";
                    return expr_func::resolve_and_build_call(b, None, name, Vec::new(), Vec::new(), false, p, ec);
                }
            }
            if id.quote_style.is_none() && RESERVED_BARE_WORDS.contains(&id.value.to_ascii_lowercase().as_str()) {
                // gram.y makes DEFAULT an `a_expr`; parse analysis rejects it outside VALUES/SET.
                if id.value.eq_ignore_ascii_case("default") {
                    return Err(diag::syntax("DEFAULT is not allowed in this context", p));
                }
                return Err(diag::syntax_error_near(&id.value, p));
            }
            bind_column_ref(b, std::slice::from_ref(id), p, ec)
        }
        Expr::CompoundIdentifier(parts) => {
            let p = parts.first().and_then(|id| b.pos_span(id.span));
            bind_column_ref(b, parts, p, ec)
        }
        Expr::Value(v) => literal::bind_value(b, v, false),
        Expr::TypedString(ts) => literal::bind_typed_string(b, &ts.data_type, &ts.value),
        Expr::Nested(inner) => bind_expr(b, inner, ec),
        Expr::Cast { kind, expr, data_type, format } => match kind {
            CastKind::Cast | CastKind::DoubleColon => {
                if format.is_some() {
                    return Err(diag::syntax_error_near("FORMAT", pos));
                }
                bind_cast(b, kind, expr, data_type, pos, ec)
            }
            CastKind::TryCast => Err(diag::syntax_error_near("TRY_CAST", pos)),
            CastKind::SafeCast => Err(diag::syntax_error_near("SAFE_CAST", pos)),
        },
        Expr::Convert { is_try, expr, data_type, charset, styles, .. } => match data_type {
            Some(dt) if !*is_try && charset.is_none() && styles.is_empty() => {
                bind_cast(b, &CastKind::Cast, expr, dt, pos, ec)
            }
            _ => Err(diag::syntax_error_near(if *is_try { "TRY_CONVERT" } else { "CONVERT" }, pos)),
        },
        Expr::IsNull(x) => expr_ops::bind_is_test(b, x, "null", false, ec),
        Expr::IsNotNull(x) => expr_ops::bind_is_test(b, x, "null", true, ec),
        Expr::IsTrue(x) => expr_ops::bind_is_test(b, x, "true", false, ec),
        Expr::IsNotTrue(x) => expr_ops::bind_is_test(b, x, "true", true, ec),
        Expr::IsFalse(x) => expr_ops::bind_is_test(b, x, "false", false, ec),
        Expr::IsNotFalse(x) => expr_ops::bind_is_test(b, x, "false", true, ec),
        Expr::IsUnknown(x) => expr_ops::bind_is_test(b, x, "unknown", false, ec),
        Expr::IsNotUnknown(x) => expr_ops::bind_is_test(b, x, "unknown", true, ec),
        Expr::IsDistinctFrom(l, r) => {
            let op_pos = binary_op_pos(b.src, l);
            // PG `transformAExprDistinct`: against a bare NULL this is a scalar NULL test.
            if is_null_literal(r) {
                return expr_ops::bind_scalar_null_test(b, l, false, ec);
            }
            if is_null_literal(l) {
                return expr_ops::bind_scalar_null_test(b, r, false, ec);
            }
            expr_ops::bind_distinct_from(b, l, r, false, op_pos, ec)
        }
        Expr::IsNotDistinctFrom(l, r) => {
            let op_pos = binary_op_pos(b.src, l);
            // PG `transformAExprDistinct`: against a bare NULL this is a scalar NULL test.
            if is_null_literal(r) {
                return expr_ops::bind_scalar_null_test(b, l, true, ec);
            }
            if is_null_literal(l) {
                return expr_ops::bind_scalar_null_test(b, r, true, ec);
            }
            expr_ops::bind_distinct_from(b, l, r, true, op_pos, ec)
        }
        Expr::InList { expr, list, negated } => {
            if let Some(e) = super::expr_sqljson::bind_is_json(b, expr, list, ec)? {
                return Ok(e);
            }
            if let Some(e) = super::expr_xml::bind_is_document(b, expr, list, ec)? {
                return Ok(e);
            }
            expr_ops::bind_in_list(b, expr, list, *negated, ec)
        }
        Expr::InSubquery { expr, subquery, negated } => {
            check_sublink(ec, in_keyword_pos(b.src, expr, *negated).or(pos))?;
            let op_pos = binary_op_pos(b.src, expr);
            expr_sublink::bind_in_subquery(b, expr, subquery, *negated, op_pos, ec)
        }
        Expr::Between { expr, negated, low, high } => expr_ops::bind_between(b, expr, *negated, low, high, ec),
        Expr::BinaryOp { left, op, right } => {
            let op_pos = binary_op_pos(b.src, left);
            check_nonassoc_comparison(b, left, op, op_pos)?;
            if b.ctx.transform_null_equals && matches!(op, BinaryOperator::Eq) {
                // Parentheses are transparent to the grammar, so `(NULL)` counts as a literal too.
                if is_null_literal(left) {
                    return expr_ops::bind_is_test(b, right, "null", false, ec);
                }
                if is_null_literal(right) {
                    return expr_ops::bind_is_test(b, left, "null", false, ec);
                }
            }
            expr_ops::bind_binary_op(b, left, op, right, op_pos, ec)
        }
        Expr::Like { negated, any, expr, pattern, escape_char } => {
            if *any {
                // gram.y: `x LIKE ANY (..)` is `x ~~ ANY (..)`, and takes no ESCAPE.
                if escape_char.is_some() {
                    return Err(diag::syntax_error_near("ESCAPE", pos));
                }
                let op = if *negated { BinaryOperator::PGNotLikeMatch } else { BinaryOperator::PGLikeMatch };
                return bind_any_all(b, expr, &op, pattern, false, ec);
            }
            if let Some(array) = all_operand(pattern) {
                if escape_char.is_some() {
                    return Err(diag::syntax_error_near("ESCAPE", pos));
                }
                let op = if *negated { BinaryOperator::PGNotLikeMatch } else { BinaryOperator::PGLikeMatch };
                return bind_any_all(b, expr, &op, &array, true, ec);
            }
            expr_ops::bind_like(b, 0, *negated, expr, pattern, escape_char.as_deref(), ec)
        }
        Expr::ILike { negated, any, expr, pattern, escape_char } => {
            if *any {
                // gram.y: `x ILIKE ANY (..)` is `x ~~* ANY (..)`, and takes no ESCAPE.
                if escape_char.is_some() {
                    return Err(diag::syntax_error_near("ESCAPE", pos));
                }
                let op = if *negated { BinaryOperator::PGNotILikeMatch } else { BinaryOperator::PGILikeMatch };
                return bind_any_all(b, expr, &op, pattern, false, ec);
            }
            if let Some(array) = all_operand(pattern) {
                if escape_char.is_some() {
                    return Err(diag::syntax_error_near("ESCAPE", pos));
                }
                let op = if *negated { BinaryOperator::PGNotILikeMatch } else { BinaryOperator::PGILikeMatch };
                return bind_any_all(b, expr, &op, &array, true, ec);
            }
            expr_ops::bind_like(b, 1, *negated, expr, pattern, escape_char.as_deref(), ec)
        }
        Expr::SimilarTo { negated, expr, pattern, escape_char } => {
            expr_ops::bind_like(b, 2, *negated, expr, pattern, escape_char.as_deref(), ec)
        }
        Expr::RLike { regexp, .. } => Err(diag::syntax_error_near(if *regexp { "REGEXP" } else { "RLIKE" }, pos)),
        Expr::AnyOp { left, compare_op, right, .. } => bind_any_all(b, left, compare_op, right, false, ec),
        Expr::AllOp { left, compare_op, right } => bind_any_all(b, left, compare_op, right, true, ec),
        Expr::UnaryOp { op, expr } => match qualified_prefix_operator(b.src, expr) {
            // `OPERATOR(schema.op) x` (the parser stands a plain prefix token in for it).
            Some((name, kw_pos)) => expr_ops::bind_named_prefix_op(b, &name, expr, kw_pos, ec),
            None => match custom_prefix_operator(b.src, op, expr) {
                // A user prefix operator spelled by several tokens (`parser::spell_operator_runs`).
                Some((name, op_pos)) => expr_ops::bind_named_prefix_op(b, &name, expr, op_pos, ec),
                None => match sign_below_exponent(*op, expr) {
                    Some(rotated) => bind_expr(b, &rotated, ec),
                    None => {
                        let op_pos = unary_op_pos(b.src, expr);
                        expr_ops::bind_unary_op(b, op, expr, op_pos, ec)
                    }
                },
            },
        },
        Expr::AtTimeZone { timestamp, time_zone } => expr_ops::bind_at_time_zone(b, timestamp, time_zone, ec),
        Expr::Extract { .. }
        | Expr::Ceil { .. }
        | Expr::Floor { .. }
        | Expr::Position { .. }
        | Expr::Substring { .. }
        | Expr::Trim { .. }
        | Expr::Overlay { .. } => expr_func::bind_special_syntax(b, e, ec),
        Expr::Collate { .. } => expr_misc::bind_collate(b, e, ec),
        Expr::Function(f) => expr_func::bind_function_call(b, f, ec),
        Expr::Case { .. } => expr_misc::bind_case(b, e, ec),
        Expr::Exists { subquery, negated } => {
            check_sublink(ec, pos)?;
            expr_sublink::bind_exists(b, subquery, *negated, ec)
        }
        Expr::Subquery(q) => {
            // PG `SubLink.location` is the opening parenthesis of the sub-select.
            check_sublink(ec, expr_sublink::open_paren_pos(b, b.pos(&**q)))?;
            expr_sublink::bind_scalar_subquery(b, q, ec)
        }
        Expr::Tuple(elems) => expr_misc::bind_row(b, elems, ec),
        Expr::Array(arr) => {
            if !arr.named {
                return Err(diag::syntax_error_near("[", pos));
            }
            expr_misc::bind_array(b, &arr.elem, pos, ec)
        }
        Expr::Interval(_) => expr_misc::bind_interval(b, e, ec),
        Expr::CompoundFieldAccess { .. } => expr_misc::bind_field_access(b, e, ec),
        Expr::JsonAccess { .. } => Err(diag::syntax_error_near(":", pos)),
        Expr::IsJson { .. } => Err(PgError::internal("unexpected unrewritten IS [NOT] JSON node")),
        Expr::IsNormalized { .. } => expr_func::bind_special_syntax(b, e, ec),
        Expr::Prefixed { value, .. } => {
            let near = match &**value {
                Expr::Value(v) => match &v.value {
                    sqlparser::ast::Value::SingleQuotedString(s) => format!("'{}'", s.replace('\'', "''")),
                    other => other.to_string(),
                },
                other => other.to_string(),
            };
            Err(diag::syntax_error_near(&near, b.pos(&**value)))
        }
        Expr::InUnnest { .. } => Err(diag::syntax_error_near("UNNEST", pos)),
        Expr::GroupingSets(_) => Err(diag::syntax_error_near("GROUPING SETS", pos)),
        Expr::Cube(_) => Err(diag::syntax_error_near("CUBE", pos)),
        Expr::Rollup(_) => Err(diag::syntax_error_near("ROLLUP", pos)),
        Expr::Wildcard(_) => Err(diag::syntax_error_near("*", pos)),
        // `t.*` as an operand is the whole row, as `t` is.
        Expr::QualifiedWildcard(name, _) => expr_func::whole_row_arg(b, name).map(|row| row.expr),
        Expr::Struct { .. } => Err(diag::syntax_error_near("STRUCT", pos)),
        Expr::Named { .. } => Err(diag::syntax_error_near("=>", pos)),
        Expr::Dictionary(_) => Err(diag::syntax_error_near("{", pos)),
        Expr::Map(_) => Err(diag::syntax_error_near("MAP", pos)),
        Expr::MatchAgainst { .. } => Err(diag::syntax_error_near("MATCH", pos)),
        Expr::OuterJoin(_) => Err(diag::syntax_error_near("(+)", pos)),
        Expr::Prior(_) => Err(diag::syntax_error_near("PRIOR", pos)),
        Expr::Lambda(_) => Err(diag::syntax_error_near("->", pos)),
        Expr::MemberOf(_) => Err(diag::syntax_error_near("MEMBER", pos)),
    }
}

/// Bind and keep the source position (`Spanned::span()` start of `e`; for `Nested` use the inner
/// expression's position, for `BinaryOp` PG uses the OPERATOR position for operator errors, which
/// `expr_ops` computes itself).
pub fn bind_arg(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundArg> {
    let pos = arg_pos(b, e);
    let expr = bind_expr(b, e, ec)?;
    Ok(BoundArg::new(expr, pos))
}

/// Bind and coerce to boolean for clause `what` (`WHERE`, `HAVING`, `JOIN/ON`, `FILTER`, ...):
/// `bind_expr` + `coerce::coerce_to_boolean`.
pub fn bind_boolean(b: &mut Binder, e: &Expr, ec: ExprCtx, what: &str) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    coerce::coerce_to_boolean(b, &arg, what)
}

/// The SQL value function a lone identifier stands for. `current_catalog` and `current_schema` are
/// keywords in PostgreSQL: unquoted, they are the value functions (no parentheses), never a column
/// reference.
pub(super) fn bare_value_function(id: &Ident) -> Option<SqlValueOp> {
    if id.quote_style.is_some() {
        return None;
    }
    match id.value.to_ascii_lowercase().as_str() {
        "current_catalog" => Some(SqlValueOp::CurrentCatalog),
        "current_schema" => Some(SqlValueOp::CurrentSchema),
        _ => None,
    }
}

/// Column reference (module docs). `pos` is the position of the first identifier.
///
/// Candidate order follows PG `transformColumnRef`: `c` is a column (any level) or a whole-row
/// reference to a range entry; `a.b` is column `b` of range entry `a`; `s.t.c` is column `c` of
/// `s.t`; `db.s.t.c` checks the database name first. Every probe uses `want_error = false`; when
/// nothing matches, the same lookup is repeated with `want_error = true` so that the error is the
/// one of the whole-name interpretation (42703 / 42P01 / 42702 as produced by `scope`).
pub fn bind_column_ref(b: &mut Binder, parts: &[Ident], pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    if let [part] = parts
        && let Some(op) = bare_value_function(part) {
            return expr_func::bind_sql_value_function(b, op, None, pos);
        }
    // PG parse_expr.c: the column-reference check of the expression kind, before any name is looked up.
    if !ec.columns_ok {
        let kind = match ec.clause {
            ExprClause::ColumnDefault => Some("DEFAULT expression"),
            ExprClause::Other("partition bound") => Some("partition bound expression"),
            _ => None,
        };
        if let Some(kind) = kind {
            return Err(diag::with_position(
                PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot use column reference in {kind}")),
                pos,
            ));
        }
    }
    let mut names: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        let name = b.ident(part);
        names.push(name);
    }
    let resolved = match names.len() {
        1 => resolve_name(b, &names[..0], &names[0], pos),
        2 => resolve_name(b, &names[..1], &names[1], pos),
        3 => resolve_name(b, &names[..2], &names[2], pos),
        4 => {
            if names[0] != b.ctx.session.database {
                return Err(diag::cross_database(&names.join("."), pos));
            }
            resolve_name(b, &names[1..3], &names[3], pos)
        }
        0 => Err(PgError::internal("binder: empty column reference")),
        _ => Err(diag::syntax(
            format!("improper qualified name (too many dotted names): {}", names.join(".")),
            pos,
        )),
    };
    let resolved = match resolved {
        Err(e) if e.sqlstate == SqlState::UNDEFINED_COLUMN && matches!(names.len(), 2 | 3) => {
            attribute_as_function(b, &names, ec).ok_or(e)
        }
        other => other,
    };
    resolved.and_then(|e| reject_stored_system_column(ec, e, pos))
}

/// System columns other than `tableoid` are readable in queries. PG refuses them in CHECK constraints,
/// generation expressions and MERGE WHEN conditions (`scanNSItemForColumn`). The other clauses DDL stores or evaluates apart from a
/// scan have no row version here: 0A000, which callers with a PG error of their own replace.
fn reject_stored_system_column(ec: ExprCtx, e: BoundExpr, pos: Option<u32>) -> Result<BoundExpr> {
    let name = match &e.kind {
        ExprKind::Column(c) => super::scope::system_name(c.attnum).filter(|name| *name != "tableoid"),
        _ => None,
    };
    let Some(name) = name else { return Ok(e) };
    let error = match ec.clause {
        ExprClause::CheckConstraint => PgError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            format!("system column \"{name}\" reference in check constraint is invalid"),
        ),
        ExprClause::GeneratedColumn => PgError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            format!("cannot use system column \"{name}\" in column generation expression"),
        ),
        ExprClause::Other(super::merge::WHEN_CONDITIONS) => PgError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            format!("cannot use system column \"{name}\" in MERGE WHEN condition"),
        ),
        ExprClause::DomainCheck
        | ExprClause::IndexExpression
        | ExprClause::IndexPredicate
        | ExprClause::StatisticsExpression
        | ExprClause::CopyWhere
        | ExprClause::ConflictTarget
        | ExprClause::AlterColumnType => PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("system column \"{name}\" is not supported by PGArbor yet"),
        ),
        _ => return Ok(e),
    };
    Err(diag::with_position(error, pos))
}

/// PG `ParseFuncOrColumn` on a missing column: `rel.f` is `f(rel.*)` when such a function exists
/// (a computed field). `None` when it does not resolve, so the caller reports the missing column.
fn attribute_as_function(b: &mut Binder, names: &[String], ec: ExprCtx) -> Option<BoundExpr> {
    let quote = |s: &String| format!("\"{}\"", s.replace('"', "\"\""));
    let (name, qualifier) = names.split_last()?;
    let row = qualifier.iter().map(quote).collect::<Vec<_>>().join(".");
    let call = crate::parser::parse_expr_text(&format!("{}({row}.*)", quote(name))).ok()?;
    bind_arg(b, &call, ec).ok().map(|arg| arg.expr)
}

/// Resolve `qualifier.name` with the probe-then-final-error protocol described on
/// [`bind_column_ref`].
fn resolve_name(b: &mut Binder, qualifier: &[String], name: &str, pos: Option<u32>) -> Result<BoundExpr> {
    if super::plhook::hook_active(b.src) {
        let src = b.src;
        let found = super::plhook::resolve_with_hook(src, qualifier, name, pos, || {
            if b.scopes.is_empty() {
                return Ok(None);
            }
            Ok(scope::resolve_column(b, qualifier, name, pos, false)?.map(|f| f.expr))
        })?;
        if let Some(e) = found {
            return Ok(e);
        }
        if let Some(param) = super::plhook::composite_param(src, qualifier)?
            && let Some(field) = expr_misc::named_field(b, param, name) {
                return Ok(field);
            }
    } else if let Some(found) = scope::resolve_column(b, qualifier, name, pos, false)? {
        return Ok(found.expr);
    }
    match scope::resolve_column(b, qualifier, name, pos, true) {
        Ok(Some(found)) => Ok(found.expr),
        Ok(None) => Err(lateral_target_ref_error(b, qualifier, name, pos)
            .unwrap_or_else(|| diag::undefined_column(qualifier.last().map(|q| q.as_str()), name, pos))),
        Err(e) if e.sqlstate == SqlState::UNDEFINED_COLUMN || e.sqlstate == SqlState::UNDEFINED_TABLE => {
            Err(lateral_target_ref_error(b, qualifier, name, pos).unwrap_or(e))
        }
        Err(e) => Err(e),
    }
}

/// PG `check_lateral_ref_ok` for an UPDATE/DELETE target referenced inside a `LATERAL` subquery
/// of its own FROM/USING clause.
fn lateral_target_ref_error(b: &Binder, qualifier: &[String], name: &str, pos: Option<u32>) -> Option<PgError> {
    if !b.expanding_views.is_empty() || !b.expanding_policies.is_empty() {
        return None;
    }
    let active = b.scratch.get(super::from::LATERAL_ACTIVE_SCOPES)?;
    let mut active_levels: Vec<usize> = active.split(',').filter_map(|s| s.parse().ok()).collect();
    active_levels.sort_unstable();
    for level in active_levels.into_iter().rev() {
        let Some(scope) = b.scopes.get(level) else { continue };
        if !matches!(scope.kind, scope::ScopeKind::Update | scope::ScopeKind::Delete) {
            continue;
        }
        for item in &scope.namespace {
            if item.rt_index != Some(1) || !item.lateral_only || item.lateral_ok {
                continue;
            }
            let Some(alias) = item.alias.as_deref() else { continue };
            let matches_ref = match qualifier {
                [] => {
                    item.cols_visible
                        && (item.columns.iter().any(|c| !c.dropped && c.name == name)
                            || (scope::system_attnum(name).is_some()
                                && scope
                                    .range_table
                                    .first()
                                    .is_some_and(|e| matches!(e.kind, crate::ir::RangeKind::Relation { pseudo: None, .. }))))
                }
                [table] => item.rel_visible && alias == table.as_str(),
                [schema, table] => {
                    if !item.rel_visible {
                        false
                    } else if let Some(entry) = scope.range_table.first() {
                        if entry.written_alias {
                            false
                        } else {
                            let target_oid = item.view.map(|v| v.oid).or_else(|| entry.relation_oid());
                            let named_oid = b.env.lookup_class(Some(schema), table).ok().flatten().and_then(|c| match c {
                                pgarbor_catalog::snapshot::ClassRef::Relation(oid)
                                | pgarbor_catalog::snapshot::ClassRef::Sequence(oid) => Some(oid),
                                _ => None,
                            });
                            target_oid.is_some() && target_oid == named_oid
                        }
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if matches_ref {
                return Some(diag::with_position(
                    PgError::new(
                        SqlState::INVALID_COLUMN_REFERENCE,
                        format!("invalid reference to FROM-clause entry for table \"{alias}\""),
                    )
                    .with_hint(format!(
                        "There is an entry for table \"{alias}\", but it cannot be referenced from this part of the query."
                    )),
                    pos,
                ));
            }
        }
    }
    None
}

/// A sign binds tighter than `^` in PostgreSQL (`-2 ^ 2` is 4), but sqlparser reads `-(2 ^ 2)`.
/// Move the sign down to the leftmost operand of the `^` chain; written parentheses stay a
/// `Nested` node and are left alone.
fn sign_below_exponent(op: UnaryOperator, operand: &Expr) -> Option<Expr> {
    if !matches!(op, UnaryOperator::Minus | UnaryOperator::Plus) {
        return None;
    }
    let Expr::BinaryOp { left, op: BinaryOperator::PGExp, right } = operand else {
        return None;
    };
    let signed = sign_below_exponent(op, left)
        .unwrap_or_else(|| Expr::UnaryOp { op, expr: left.clone() });
    Some(Expr::BinaryOp { left: Box::new(signed), op: BinaryOperator::PGExp, right: right.clone() })
}

/// `CAST(e AS t)` / `e::t` (module docs). The operand is bound first (as PG `transformTypeCast`
/// does), then the type is resolved, then the explicit coercion is applied.
pub fn bind_cast(
    b: &mut Binder,
    kind: &CastKind,
    operand: &Expr,
    data_type: &DataType,
    pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    // `ARRAY[]::T[]`: the empty array takes the cast's type (see `expr_misc::cast_empty_array`).
    // Parentheses around the constructor change nothing.
    let mut bare = operand;
    while let Expr::Nested(inner) = bare {
        bare = inner;
    }
    if let Expr::Array(arr) = bare
        && arr.named && arr.elem.is_empty() {
            let type_pos = type_pos_after(b.src, operand).or(pos);
            let target = types::resolve_data_type(b, data_type, type_pos)?.id;
            if let Some(empty) = expr_misc::cast_empty_array(b, target) {
                // `check_valid_oidvector`: a vector type has exactly one dimension, which an empty
                // array lacks.
                if let Some(name) = match target.oid {
                    pgarbor_types::oids::OIDVECTOR => Some("oidvector"),
                    pgarbor_types::oids::INT2VECTOR => Some("int2vector"),
                    _ => None,
                } {
                    let msg = format!("array is not a valid {name}");
                    return Err(PgError::new(SqlState::DATATYPE_MISMATCH, msg));
                }
                return Ok(empty);
            }
        }
    // `ARRAY[..]::T[]` (PG transformTypeCast): each element is coerced to `T` on its own, with no common
    // type of the elements first; the cast to the named type (a domain, a typmod) follows. Not through
    // parentheses: stored text prints a cast of a whole array value as `(ARRAY[..])::T[]`, and reading
    // it back must not move the cast into the elements. Elements of a composite type are the exception:
    // `record[]` has no cast to an array of them, so only the elements can be converted.
    let mut array_operand = None;
    if let Expr::Array(arr) = bare
        && arr.named && !arr.elem.is_empty() {
            let type_pos = type_pos_after(b.src, operand).or(pos);
            let target = types::resolve_data_type(b, data_type, type_pos)?.id;
            let env = b.env as &dyn pgarbor_types::TypeEnv;
            let (base, typmod) = pgarbor_types::registry::base_type_and_typmod(env, target.oid, target.typmod);
            let element = pgarbor_types::registry::element_type_of(env, base).filter(|element| {
                let under = pgarbor_types::registry::base_type_and_typmod(env, *element, -1).0;
                matches!(operand, Expr::Array(_)) || env.type_info(under).is_some_and(|t| t.typtype == b'c')
            });
            if let Some(element) = element {
                let element = pgarbor_types::TypeId::new(element, typmod);
                let base = pgarbor_types::TypeId::new(base, typmod);
                array_operand = Some(expr_misc::bind_array_as(b, &arr.elem, base, element, arg_pos(b, operand), ec)?);
            }
        }
    // A row constructor cast to a composite type keeps its unknown literals unknown, so each is read
    // as its field's type.
    let row_fields = match array_operand {
        Some(_) => None,
        None => expr_misc::row_literal_elems(operand),
    };
    let operand_expr = match row_fields {
        Some(fields) => {
            let target = types::resolve_data_type(b, data_type, type_pos_after(b.src, operand).or(pos))?.id;
            if pgarbor_types::TypeEnv::composite_fields(b.env, target.oid).is_some() {
                expr_misc::bind_row_literal_as(b, &fields, target, ec)?
            } else {
                bind_expr(b, operand, ec)?
            }
        }
        None => match array_operand {
            Some(array) => array,
            None => bind_expr(b, operand, ec)?,
        },
    };
    let arg = BoundArg::new(operand_expr, arg_pos(b, operand));
    let separator = cast_separator_after(b.src, operand);
    let type_pos = separator.map(|i| cast_target_position(b.src, i)).or(pos);
    let resolved = types::resolve_data_type(b, data_type, type_pos)?;
    if resolved.id.oid == pgarbor_types::oids::TRIGGER
        && arg.is_unknown()
        && matches!(arg.expr.kind, ExprKind::Const(_))
    {
        return Err(diag::with_position(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot accept a value of type trigger"),
            arg.pos,
        ));
    }
    // A missing cast pathway is reported at the cast itself. Input errors during an available cast still
    // use the operand location carried by BoundArg.
    // Not even an untyped constant has a path to `internal`.
    let coerced = if resolved.id.oid == pgarbor_types::oids::INTERNAL && arg.is_unknown() {
        None
    } else {
        coerce::try_coerce(b, &arg, resolved.id, CastContext::Explicit, CoercionForm::Explicit)?
    };
    // PG `coerce_type_typmod`: a cast naming no type modifier still forgets the operand's one, with a
    // `RelabelType`, so `numeric(18,3)` cast to `numeric` is a plain `numeric`. The typmod of a
    // `record` names its column types, which a cast to `record` keeps.
    if resolved.id.typmod < 0 && resolved.id.oid != pgarbor_types::oids::RECORD && !arg.is_unknown() && arg.ty().oid == resolved.id.oid && arg.ty().typmod >= 0
        && let Some(e) = coerced.as_ref().filter(|e| e.ty == arg.ty()) {
            let env = b.env as &dyn pgarbor_types::TypeEnv;
            let plan = pgarbor_types::cast::plan_cast(env, e.ty, resolved.id, CastContext::Explicit)?;
            return Ok(coerce::make_cast_node(e.clone(), plan, CoercionForm::Explicit));
        }
    coerced.ok_or_else(|| {
            // `CAST(x AS t)` is reported at CAST, `x::t` at the `::`.
            let cast_pos = match kind {
                CastKind::DoubleColon => separator
                    .filter(|&i| b.src.text()[i..].starts_with("::"))
                    .map(|i| b.src.pos_of_byte(i))
                    .or(arg.pos),
                _ => cast_keyword_pos(b.src, operand).or(arg.pos),
            };
            diag::cannot_cast(&b.type_name(arg.ty()), &b.type_name(resolved.id), cast_pos)
    })
}

/// Sub-links are forbidden in some clauses (`cannot use subquery in {clause}`, 0A000).
fn check_sublink(ec: ExprCtx, pos: Option<u32>) -> Result<()> {
    // `expr_sublink` words the clause as PG `transformSubLink` does (`index predicate`, `check constraint`).
    expr_sublink::check_sublinks_allowed(ec, pos)
}

/// The operand of `x LIKE ALL (..)`. The parser reads it as a call of `all`, which is a reserved
/// word and so can name no function.
fn all_operand(pattern: &Expr) -> Option<Expr> {
    let Expr::Function(f) = pattern else { return None };
    let [sqlparser::ast::ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else { return None };
    if name.quote_style.is_some() || !name.value.eq_ignore_ascii_case("all") {
        return None;
    }
    match &f.args {
        sqlparser::ast::FunctionArguments::Subquery(q) => Some(Expr::Subquery(q.clone())),
        sqlparser::ast::FunctionArguments::List(list) => match list.args.as_slice() {
            [sqlparser::ast::FunctionArg::Unnamed(sqlparser::ast::FunctionArgExpr::Expr(e))] => Some(e.clone()),
            _ => None,
        },
        sqlparser::ast::FunctionArguments::None => None,
    }
}

/// `left op ANY (..)` / `left op ALL (..)`: a subquery right side goes to `expr_sublink`, anything
/// else to the array form in `expr_ops`.
fn bind_any_all(
    b: &mut Binder,
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    is_all: bool,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let op_pos = binary_op_pos(b.src, left);
    let marked = expr_ops::marked_quantifier(op, right);
    let operand = match marked {
        Some((_, _, [operand])) => {
            let mut operand = operand;
            // `ANY ((SELECT ..))` is a sub-query too.
            while let Expr::Nested(inner) = operand {
                operand = inner;
            }
            operand
        }
        _ => right,
    };
    if let Expr::Subquery(q) = operand {
        let name = marked.map(|(name, ..)| name);
        return expr_sublink::bind_any_all_subquery(b, left, op, name, q, is_all, op_pos, ec);
    }
    expr_ops::bind_any_all_array(b, left, op, right, is_all, op_pos, ec)
}

/// Position of the first character of `e`, looking through parentheses.
fn arg_pos(b: &Binder, e: &Expr) -> Option<u32> {
    let mut inner = e;
    while let Expr::Nested(x) = inner {
        inner = &**x;
    }
    // The span of `ARRAY[..]` begins after its keyword.
    if matches!(inner, Expr::Array(array) if array.named) {
        return operand_start(b.src, inner).map(|at| b.src.pos_of_byte(at));
    }
    b.pos(inner)
}

fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// Byte index of the character just after the (inclusive) end of the span of `e`.
fn byte_after_end(src: &SourceMap, e: &Expr) -> Option<usize> {
    let off = src.byte_offset(e.span().end)?;
    let text = src.text();
    Some(match text.get(off..).and_then(|rest| rest.chars().next()) {
        // Some spans end just before the operand's last character and others just after it. An operator character
        // at `off` is the operator itself, so it is not stepped over.
        Some(c) if !matches!(c, '+' | '-' | '*' | '/' | '<' | '>' | '=' | '~' | '!' | '@' | '#' | '%' | '^' | '&' | '|' | '?') => {
            off + c.len_utf8()
        }
        _ => off,
    })
}

/// Skip blanks and closing parentheses starting at byte index `i` (ASCII only, so `i` stays on a
/// character boundary).
fn skip_blank(text: &str, mut i: usize) -> usize {
    let bytes = text.as_bytes();
    while i < bytes.len() && (is_blank(bytes[i]) || bytes[i] == b')') {
        i += 1;
    }
    i
}

/// A bare `NULL` literal, looking through parentheses.
pub(super) fn is_null_literal(e: &Expr) -> bool {
    let mut inner = e;
    while let Expr::Nested(x) = inner {
        inner = x;
    }
    matches!(inner, Expr::Value(v) if matches!(v.value, sqlparser::ast::Value::Null))
}

/// Comparison operators are `%nonassoc` in the grammar, so an unparenthesized comparison may not
/// take another comparison as its left operand (`1 < 2 < 3`): the second operator is a syntax error.
fn check_nonassoc_comparison(
    b: &Binder,
    left: &Expr,
    op: &BinaryOperator,
    op_pos: Option<u32>,
) -> Result<()> {
    fn is_comparison(op: &BinaryOperator) -> bool {
        matches!(
            op,
            BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        )
    }
    let Expr::BinaryOp { op: inner, .. } = left else {
        return Ok(());
    };
    if !is_comparison(op) || !is_comparison(inner) {
        return Ok(());
    }
    // The operator's own spelling: `<>` and `!=` both bind as `NotEq`, so read the source.
    let spelled = binary_op_byte(b.src, left).map(|i| {
        let rest = &b.src.text()[i..];
        &rest[..rest.bytes().take_while(|c| matches!(c, b'<' | b'>' | b'=' | b'!')).count()]
    });
    let token = match (spelled, op) {
        (Some(t), _) if !t.is_empty() => t,
        (_, BinaryOperator::Eq) => "=",
        (_, BinaryOperator::Lt) => "<",
        (_, BinaryOperator::LtEq) => "<=",
        (_, BinaryOperator::Gt) => ">",
        (_, BinaryOperator::GtEq) => ">=",
        _ => "<>",
    };
    Err(diag::syntax_error_near(token, op_pos))
}

/// Position of a binary operator token: the first token after the left operand's text.
pub(super) fn binary_op_pos(src: &SourceMap, left: &Expr) -> Option<u32> {
    binary_op_byte(src, left).map(|i| src.pos_of_byte(i))
}

/// Byte index of the binary operator token that follows the left operand `left`.
fn binary_op_byte(src: &SourceMap, left: &Expr) -> Option<usize> {
    let text = src.text();
    let bytes = text.as_bytes();
    let mut i = skip_blank(text, byte_after_end(src, left)?);
    // sqlparser's span of `x::type` ends at `x`, so the cast suffix (`::type`, possibly chained)
    // still precedes the operator: step over it. A type name never contains an operator character
    // outside parentheses, so the first such character at depth 0 starts the operator.
    // `byte_after_end` may have stepped one character past the span end (it assumes an inclusive
    // end), so also accept a cast whose first colon is the character just before `i`.
    if i > 0 && bytes.get(i - 1) == Some(&b':') && bytes.get(i) == Some(&b':') {
        i -= 1;
    }
    while text.get(i..).is_some_and(|r| r.starts_with("::")) {
        i += 2;
        let mut depth = 0i32;
        while i < bytes.len() {
            let c = bytes[i];
            if depth <= 0 && keyword_operator_at(text, i) {
                break;
            }
            match c {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'+' | b'-' | b'*' | b'/' | b'<' | b'>' | b'=' | b'~' | b'!' | b'@' | b'#' | b'%' | b'^' | b'&'
                | b'|' | b'?'
                    if depth <= 0 =>
                {
                    break;
                }
                _ => {}
            }
            i += 1;
        }
    }
    Some(i)
}

/// Does a word that can only be an operator (never part of a type name) start at byte `i`?
fn keyword_operator_at(text: &str, i: usize) -> bool {
    const WORDS: [&str; 12] =
        ["IN", "NOT", "LIKE", "ILIKE", "SIMILAR", "BETWEEN", "IS", "ISNULL", "NOTNULL", "AND", "OR", "OPERATOR"];
    let is_word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'"' | b'.') || c >= 0x80;
    let bytes = text.as_bytes();
    if i == 0 || is_word(bytes[i - 1]) {
        return false;
    }
    let len = bytes[i..].iter().take_while(|&&c| is_word(c)).count();
    text.get(i..i + len).is_some_and(|word| WORDS.iter().any(|w| w.eq_ignore_ascii_case(word)))
}

/// Position of the `IN` keyword of `left IN (subquery)` (PG `SubLink.location` for IN is the keyword;
/// `NOT IN` reports the `NOT` token). Scans the text after the left operand, outside parentheses, for
/// the first whole word `in`, so a cast suffix on the operand is stepped over. `None` when not found.
fn in_keyword_pos(src: &SourceMap, left: &Expr, negated: bool) -> Option<u32> {
    let bytes = src.text().as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = byte_after_end(src, left)?;
    let mut depth = 0i32;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'i' | b'I'
                if depth == 0
                    && matches!(bytes[i + 1], b'n' | b'N')
                    && (i == 0 || !is_word(bytes[i - 1]))
                    && bytes.get(i + 2).is_none_or(|c| !is_word(*c)) =>
            {
                let mut at = i;
                if negated {
                    let mut j = i;
                    while j > 0 && is_blank(bytes[j - 1]) {
                        j -= 1;
                    }
                    if j >= 3
                        && bytes[j - 3..j].eq_ignore_ascii_case(b"not")
                        && (j == 3 || !is_word(bytes[j - 4]))
                    {
                        at = j - 3;
                    }
                }
                return Some(src.pos_of_byte(at));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Byte offset where `operand` starts in the source, including its own prefix operators and opening
/// parentheses: sqlparser's spans of `UnaryOp` and `Nested` cover only the expression inside.
fn operand_start(src: &SourceMap, operand: &Expr) -> Option<usize> {
    use sqlparser::ast::UnaryOperator as U;
    let bytes = src.text().as_bytes();
    let (inner, parens) = match operand {
        Expr::Nested(inner) => (inner, true),
        Expr::UnaryOp { op, expr } if !matches!(op, U::Not) => (expr, false),
        // The span of `ARRAY[..]` may begin at the bracket or at an element.
        Expr::Array(array) if array.named => {
            let at = src.byte_offset(operand.span().start)?.min(bytes.len());
            let mut before = bytes[..at].windows(5).rposition(|w| w.eq_ignore_ascii_case(b"array"));
            // Each array written as the first element has its own keyword, nearer than the outer one.
            let mut first = array.elem.first();
            while let Some(element) = first {
                first = match element {
                    Expr::Array(inner) if inner.named => {
                        before = before.and_then(|near| bytes[..near].windows(5).rposition(|w| w.eq_ignore_ascii_case(b"array")));
                        inner.elem.first()
                    }
                    Expr::Cast { expr, .. } => Some(expr),
                    _ => None,
                };
            }
            return Some(before.filter(|_| !bytes[at..].get(..5).is_some_and(|w| w.eq_ignore_ascii_case(b"array"))).unwrap_or(at));
        }
        _ => return Some(src.byte_offset(operand.span().start)?.min(bytes.len())),
    };
    let mut i = operand_start(src, inner)?;
    while i > 0 && is_blank(bytes[i - 1]) {
        i -= 1;
    }
    if parens {
        return Some(if i > 0 && bytes[i - 1] == b'(' { i - 1 } else { i });
    }
    let end = i;
    while i > 0 && "+-*/<>=~!@#%^&|`?".contains(bytes[i - 1] as char) {
        i -= 1;
    }
    Some(i + last_operator_piece(src.text().get(i..end)?))
}

/// Byte offset, within a run of operator characters, of the last operator PG's scan.l lexes from it
/// (trailing `+`/`-` are trimmed from multi-character operators without any of `~!@#^&|`?%`).
fn last_operator_piece(run: &str) -> usize {
    let mut start = 0usize;
    let mut last = 0usize;
    while start < run.len() {
        let rest = &run[start..];
        let mut len = rest.len();
        if len > 1 && !rest.chars().any(|c| "~!@#^&|`?%".contains(c)) {
            while len > 1 && (rest.as_bytes()[len - 1] == b'+' || rest.as_bytes()[len - 1] == b'-') {
                len -= 1;
            }
        }
        last = start;
        start += len;
    }
    last
}

/// Position of a prefix operator token: the run of non-blank text that ends just before the
/// operand (skipping blanks and opening parentheses).
fn unary_op_pos(src: &SourceMap, operand: &Expr) -> Option<u32> {
    let bytes = src.text().as_bytes();
    let mut i = operand_start(src, operand)?;
    while i > 0 && (is_blank(bytes[i - 1]) || bytes[i - 1] == b'(') {
        i -= 1;
    }
    let end = i;
    while i > 0 && !(is_blank(bytes[i - 1]) || bytes[i - 1] == b'(') {
        i -= 1;
    }
    if i == end {
        None
    } else {
        Some(src.pos_of_byte(i))
    }
}

/// The prefix operator written as `OPERATOR([schema.]op)` straight before `operand`, as the operator name the
/// resolver looks up (`op` for `pg_catalog` or no schema, else `schema.op`, which no built-in operator has)
/// and the position of the `OPERATOR` keyword. `parser::prefix_qualified_operators` replaces such a spelling by
/// one plain prefix token, so the AST operator is not used.
fn qualified_prefix_operator(src: &SourceMap, operand: &Expr) -> Option<(String, Option<u32>)> {
    let text = src.text();
    let bytes = text.as_bytes();
    let mut i = operand_start(src, operand)?;
    while i > 0 && is_blank(bytes[i - 1]) {
        i -= 1;
    }
    if i == 0 || bytes[i - 1] != b')' {
        return None;
    }
    let close = i - 1;
    let open = text.get(..close)?.rfind('(')?;
    let before = text.get(..open)?.trim_end();
    let kw_len = "OPERATOR".len();
    if before.len() < kw_len || !before.is_char_boundary(before.len() - kw_len) {
        return None;
    }
    let kw_start = before.len() - kw_len;
    if !before[kw_start..].eq_ignore_ascii_case("OPERATOR") {
        return None;
    }
    if before[..kw_start].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let body = text.get(open + 1..close)?.trim();
    let (schema, op) = match body.rfind('.') {
        Some(dot) => (body[..dot].trim(), body[dot + 1..].trim()),
        None => ("", body),
    };
    if op.is_empty() || !op.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c)) {
        return None;
    }
    let name = if schema.is_empty() || schema.eq_ignore_ascii_case("pg_catalog") {
        op.to_string()
    } else {
        format!("{schema}.{op}")
    };
    Some((name, Some(src.pos_of_byte(kw_start))))
}

/// The name and position of a user prefix operator that the parser replaced by a plain `-` token
/// (`parser::spell_operator_runs`): the operator characters right before the operand, when they are
/// not a plain minus (amendment pgarbor-sql-05).
fn custom_prefix_operator(src: &SourceMap, op: &sqlparser::ast::UnaryOperator, operand: &Expr) -> Option<(String, Option<u32>)> {
    if !matches!(op, sqlparser::ast::UnaryOperator::Minus) {
        return None;
    }
    let text = src.text();
    let bytes = text.as_bytes();
    let mut i = operand_start(src, operand)?;
    while i > 0 && is_blank(bytes[i - 1]) {
        i -= 1;
    }
    let end = i;
    while i > 0 && "+-*/<>=~!@#%^&|`?".contains(bytes[i - 1] as char) {
        i -= 1;
    }
    let run = text.get(i..end)?;
    if run.is_empty() || run.contains("*/") || run.contains("--") {
        return None;
    }
    // The last operator lexed from the run applies to the operand.
    let last = last_operator_piece(run);
    let name = &run[last..];
    if name.len() < 2 && matches!(name, "-" | "+" | "~" | "@" | "#" | "!") {
        return None;
    }
    if matches!(name, "|/" | "||/" | "!!" | "@-@" | "?-" | "?|") {
        return None;
    }
    Some((name.to_string(), Some(src.pos_of_byte(i + last))))
}

/// Position of the `COLLATE` keyword of `operand COLLATE name`: the first token after the operand's
/// text (PG reports collation conflicts at the COLLATE clause, `CollateClause.location`).
pub(super) fn collate_keyword_pos(src: &SourceMap, operand: &Expr) -> Option<u32> {
    let text = src.text();
    let i = skip_blank(text, byte_after_end(src, operand)?);
    let tok = text.get(i..i + "COLLATE".len())?;
    if tok.eq_ignore_ascii_case("COLLATE") {
        Some(src.pos_of_byte(i))
    } else {
        None
    }
}

/// Position of the `COLLATE` keyword written directly before the collation name `name` (a column
/// definition `col type COLLATE name`; PG reports column collation errors at `CollateClause.location`).
pub(super) fn collate_keyword_before(src: &SourceMap, name: &sqlparser::ast::ObjectName) -> Option<u32> {
    let start = src.byte_offset(name.0.first()?.as_ident()?.span.start)?;
    let head = src.text().get(..start)?.trim_end();
    let kw = head.len().checked_sub("COLLATE".len())?;
    let tok = head.get(kw..)?;
    tok.eq_ignore_ascii_case("COLLATE").then(|| src.pos_of_byte(kw))
}

/// Position of the type name of a cast: after `::`, or after `AS` in `CAST(e AS t)`.
fn type_pos_after(src: &SourceMap, operand: &Expr) -> Option<u32> {
    cast_separator_after(src, operand).map(|i| cast_target_position(src, i))
}

/// Position of the `CAST` keyword of `CAST(operand AS t)`. The operand's span starts at its innermost
/// first token, so the parentheses and `CAST`s that open the operand itself are stepped over.
fn cast_keyword_pos(src: &SourceMap, operand: &Expr) -> Option<u32> {
    fn leading_casts(e: &Expr) -> usize {
        match e {
            Expr::Cast { kind: CastKind::DoubleColon, expr, .. } | Expr::Nested(expr) => leading_casts(expr),
            Expr::Cast { expr, .. } => 1 + leading_casts(expr),
            Expr::BinaryOp { left, .. } => leading_casts(left),
            _ => 0,
        }
    }
    // A typed literal (`point '(1,2)'`, `time with time zone '01:02-08'`) has a span that starts at its
    // string, so the type name written before that string is stepped over as well, whatever its
    // number of words; an `INTERVAL` literal has the one word `interval`.
    let mut type_words = match operand {
        Expr::TypedString { .. } => usize::MAX,
        Expr::Interval(_) => 1,
        _ => 0,
    };
    let bytes = src.text().as_bytes();
    let mut own = leading_casts(operand);
    let mut i = src.byte_offset(operand.span().start)?.min(bytes.len());
    loop {
        while i > 0 && (is_blank(bytes[i - 1]) || bytes[i - 1] == b'(') {
            i -= 1;
        }
        let end = i;
        while i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            i -= 1;
        }
        let word = src.text().get(i..end)?;
        if word.is_empty() {
            return None;
        }
        if word.eq_ignore_ascii_case("CAST") {
            if own == 0 {
                return Some(src.pos_of_byte(i));
            }
            own -= 1;
            type_words = 0;
        } else if word.eq_ignore_ascii_case("ROW") {
            type_words = 0;
        } else if type_words > 0 {
            type_words -= 1;
        } else {
            return None;
        }
    }
}

fn cast_target_position(src: &SourceMap, separator: usize) -> u32 {
    src.pos_of_byte(skip_blank(src.text(), separator + 2))
}

fn cast_separator_after(src: &SourceMap, operand: &Expr) -> Option<usize> {
    let text = src.text();
    // sqlparser's span of `x::t` ends at `x`, so the separator of an enclosing cast is the next one
    // after the inner cast's (a type name never contains `::` or the word AS).
    if let Expr::Cast { kind: CastKind::DoubleColon, expr, .. } = operand {
        let inner = cast_separator_after(src, expr)? + 2;
        let rest = text.get(inner..)?.as_bytes();
        let word = |b: Option<&u8>| b.is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
        return (0..rest.len()).map(|i| (i, &rest[i..])).find_map(|(i, tail)| {
            let is_as = tail.len() >= 2
                && tail[..2].eq_ignore_ascii_case(b"AS")
                && i > 0
                && !word(rest.get(i - 1))
                && !word(tail.get(2));
            (tail.starts_with(b"::") || is_as).then_some(inner + i)
        });
    }
    let span_end = src.byte_offset(operand.span().end)?;
    [Some(span_end), byte_after_end(src, operand)]
        .into_iter()
        .flatten()
        .map(|i| skip_blank(text, i))
        .find(|&i| text.get(i..i + 2).is_some_and(|tok| tok == "::" || tok.eq_ignore_ascii_case("AS")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::oids;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn parse(sql: &str) -> Expr {
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .and_then(|mut p| p.parse_expr())
            .expect("test expression parses")
    }

    /// Run `f` with a binder over an empty bootstrapped catalog; `f` gets the parsed `sql`.
    fn with_binder<T>(sql: &str, f: impl FnOnce(&mut Binder, &Expr) -> T) -> T {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(sql);
        let expr = parse(sql);
        let mut b = Binder::new(&ctx, &src);
        f(&mut b, &expr)
    }

    #[test]
    fn failed_cast_of_a_typed_literal_points_at_cast() {
        // PG reports 42846 at the CAST keyword, whatever the operand's type name looks like.
        for sql in ["CAST(time with time zone '01:02-08' AS interval)", "CAST(interval '02:03' AS time with time zone)"] {
            with_binder(sql, |b, expr| {
                let err = bind_expr(b, expr, ExprCtx::select_list()).err().expect("no cast pathway");
                assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE, "{sql}");
                assert_eq!(err.position, Some(1), "{sql}");
            });
        }
    }

    #[test]
    fn unsupported_variants_are_rejected() {
        with_binder("1", |b, _| {
            let prior = Expr::Prior(Box::new(parse("a")));
            let err = bind_expr(b, &prior, ExprCtx::select_list()).err().expect("PRIOR is rejected");
            assert!(err.sqlstate == SqlState::SYNTAX_ERROR);

            let named = Expr::Named { expr: Box::new(parse("1")), name: Ident::new("x") };
            let err = bind_expr(b, &named, ExprCtx::select_list()).err().expect("named arg is rejected");
            assert!(err.sqlstate == SqlState::SYNTAX_ERROR);

            let sets = Expr::GroupingSets(Vec::new());
            let err = bind_expr(b, &sets, ExprCtx::select_list()).err().expect("grouping sets are rejected");
            assert!(err.sqlstate == SqlState::SYNTAX_ERROR);
        });
    }

    #[test]
    fn system_column_clause_errors_match_pg() {
        use pgarbor_types::TypeId;
        let xmin = || BoundExpr::column(0, 1, super::super::scope::system_attnum("xmin").unwrap(), TypeId::of(pgarbor_types::oids::XID));
        let check = reject_stored_system_column(ExprCtx::check(), xmin(), Some(32)).unwrap_err();
        assert!(check.sqlstate == SqlState::INVALID_COLUMN_REFERENCE);
        assert_eq!(check.message, "system column \"xmin\" reference in check constraint is invalid");
        assert_eq!(check.position, Some(32));
        let generated = reject_stored_system_column(ExprCtx::generated(), xmin(), Some(54)).unwrap_err();
        assert!(generated.sqlstate == SqlState::INVALID_COLUMN_REFERENCE);
        assert_eq!(generated.message, "cannot use system column \"xmin\" in column generation expression");
        assert_eq!(generated.position, Some(54));
        assert!(reject_stored_system_column(ExprCtx::where_(), xmin(), Some(8)).is_ok());
    }

    #[test]
    fn column_reference_in_default_is_rejected() {
        with_binder("a", |b, _| {
            let parts = [Ident::new("a")];
            let err = bind_column_ref(b, &parts, Some(1), ExprCtx::column_default()).err().expect("rejected");
            assert!(err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
            assert_eq!(err.message, "cannot use column reference in DEFAULT expression");
        });
    }

    #[test]
    fn operator_positions_follow_source_text() {
        let src = SourceMap::new("a + b");
        match parse("a + b") {
            Expr::BinaryOp { left, .. } => assert_eq!(binary_op_pos(&src, &left), Some(3)),
            _ => unreachable!("test input is a binary operation"),
        }

        let src = SourceMap::new("(a)+b");
        match parse("(a)+b") {
            Expr::BinaryOp { left, .. } => assert_eq!(binary_op_pos(&src, &left), Some(4)),
            _ => unreachable!("test input is a binary operation"),
        }

        let src = SourceMap::new("NOT x");
        match parse("NOT x") {
            Expr::UnaryOp { expr, .. } => assert_eq!(unary_op_pos(&src, &expr), Some(1)),
            _ => unreachable!("test input is a unary operation"),
        }
    }

    #[test]
    fn in_subquery_position_is_the_in_keyword() {
        for (sql, want) in [("id IN (SELECT 1)", 4), ("id NOT IN (SELECT 1)", 4), ("id::int IN (SELECT 1)", 9)] {
            let src = SourceMap::new(sql);
            match parse(sql) {
                Expr::InSubquery { expr, negated, .. } => {
                    assert_eq!(in_keyword_pos(&src, &expr, negated), Some(want), "{sql}")
                }
                _ => unreachable!("test input is an IN subquery"),
            }
        }
    }

    #[test]
    fn uuid_cast_and_operator_diagnostics_use_postgres_positions() {
        for (sql, code, position) in [
            ("123::uuid", "42846", 4),
            ("(123)\n ::uuid", "42846", 8),
            ("'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid = 1", "42883", 46),
            ("'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid + 1", "42883", 46),
            ("'nope'::uuid", "22P02", 1),
        ] {
            with_binder(sql, |b, e| {
                let err = bind_expr(b, e, ExprCtx::select_list()).unwrap_err();
                assert_eq!(err.sqlstate.code(), code, "{sql}");
                assert_eq!(err.position, Some(position), "{sql}");
            });
        }
    }

    #[test]
    fn cast_type_position_follows_double_colon() {
        let src = SourceMap::new("1 :: int");
        match parse("1 :: int") {
            Expr::Cast { expr, .. } => assert_eq!(type_pos_after(&src, &expr), Some(6)),
            _ => unreachable!("test input is a cast"),
        }
    }

    #[test]
    fn nested_literal_is_int4() {
        with_binder("(1)", |b, e| {
            let out = bind_expr(b, e, ExprCtx::select_list()).expect("binds");
            assert_eq!(out.ty.oid, oids::INT4);
        });
    }

    #[test]
    fn unknown_literal_cast_to_bigint() {
        with_binder("('1')::bigint", |b, e| {
            let out = bind_expr(b, e, ExprCtx::select_list()).expect("binds");
            assert_eq!(out.ty.oid, oids::INT8);
        });
    }

    #[test]
    fn unknown_cast_type_is_42704() {
        with_binder("1::notatype", |b, e| {
            let err = bind_expr(b, e, ExprCtx::select_list()).err().expect("rejected");
            assert!(err.sqlstate == SqlState::UNDEFINED_OBJECT);
        });
    }

    #[test]
    fn three_part_name_without_relation_is_42p01() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let statement = crate::parser::parse_one("select a.b.c").expect("parses");
        let err = crate::binder::dispatch::bind_statement(&statement, &ctx).err().expect("rejected");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_TABLE);
        assert_eq!(err.message, "missing FROM-clause entry for table \"b\"");
    }

    #[test]
    fn update_delete_lateral_target_reference_matches_pg18() {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::relation::Persistence;
        use pgarbor_catalog::model::RelKind;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "xx1".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("x1", TypeId::INT4), ColumnSpec::new("x2", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            })?;
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "int4_tbl".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("f1", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            })?;
            Ok(())
        })
        .expect("tables created");

        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };

        for (sql, alias) in [
            ("update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = x1) ss", "xx1"),
            ("update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = xx1.x1) ss", "xx1"),
            ("update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = (select x1)) ss", "xx1"),
            ("update xx1 set x2 = f1 from lateral (select * from (select x1) s) ss", "xx1"),
            ("update xx1 as u set x2 = f1 from lateral (select * from int4_tbl where f1 = x1) ss", "u"),
            ("delete from xx1 using lateral (select * from int4_tbl where f1 = x1) ss", "xx1"),
            ("delete from xx1 using lateral (select * from int4_tbl where f1 = xx1.x1) ss", "xx1"),
        ] {
            let stmt = crate::parser::parse_one(sql).expect("parses");
            let err = crate::binder::dispatch::bind_statement(&stmt, &ctx).expect_err("must fail");
            assert_eq!(err.sqlstate, SqlState::INVALID_COLUMN_REFERENCE, "{sql}: {err:?}");
            assert_eq!(
                err.message,
                format!("invalid reference to FROM-clause entry for table \"{alias}\""),
                "{sql}"
            );
            assert_eq!(
                err.hint.as_deref(),
                Some(format!("There is an entry for table \"{alias}\", but it cannot be referenced from this part of the query.").as_str()),
                "{sql}"
            );
            assert!(err.detail.is_none(), "{sql}: unexpected detail {:?}", err.detail);
            assert!(err.position.is_some(), "{sql}: expected position");
        }

        // Non-LATERAL subqueries keep PG's DETAIL message instead of LATERAL's HINT.
        let non_lat = crate::parser::parse_one("update xx1 set x2 = f1 from (select * from int4_tbl where f1 = x1) ss").expect("parses");
        let err = crate::binder::dispatch::bind_statement(&non_lat, &ctx).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(err.message, "column \"x1\" does not exist");
        assert_eq!(
            err.detail.as_deref(),
            Some("There is a column named \"x1\" in table \"xx1\", but it cannot be referenced from this part of the query.")
        );
        assert!(err.hint.is_none());

        let non_lat_qual = crate::parser::parse_one("update xx1 set x2 = f1 from (select * from int4_tbl where f1 = xx1.x1) ss").expect("parses");
        let err = crate::binder::dispatch::bind_statement(&non_lat_qual, &ctx).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_TABLE);
        assert_eq!(err.message, "invalid reference to FROM-clause entry for table \"xx1\"");
        assert_eq!(
            err.detail.as_deref(),
            Some("There is an entry for table \"xx1\", but it cannot be referenced from this part of the query.")
        );
        assert!(err.hint.is_none());

        // Nested LATERAL inside non-LATERAL must NOT leak target lateral visibility.
        let nested_non_lat = crate::parser::parse_one("update xx1 set x2 = f1 from (select * from int4_tbl, lateral (select x1) s) ss").expect("parses");
        let err = crate::binder::dispatch::bind_statement(&nested_non_lat, &ctx).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(err.message, "column \"x1\" does not exist");
    }

    #[test]
    fn prefixed_string_escapes_embedded_single_quotes() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = crate::source::SourceMap::new("");
        let mut b = Binder::new(&ctx, &src);
        let prefixed = Expr::Prefixed {
            prefix: Ident::new("z"),
            value: Box::new(Expr::Value(sqlparser::ast::Value::SingleQuotedString("it's".to_string()).into())),
        };
        let err = bind_expr(&mut b, &prefixed, ExprCtx::select_list()).expect_err("must reject prefixed string");
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "syntax error at or near \"'it''s'\"");
    }
}
