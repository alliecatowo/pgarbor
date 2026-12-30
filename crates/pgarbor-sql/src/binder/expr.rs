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
use sqlparser::ast::{BinaryOperator, CastKind, Expr, Ident, UnaryOperator};

use super::context::{Binder, BoundArg, ExprCtx};
use super::{coerce, expr_func, expr_misc, expr_ops, expr_sublink, literal, scope};
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, ExprKind, SqlValueOp};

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
                    return expr_func::resolve_and_build_call(
                        b,
                        expr_func::CallSpec {
                            schema: None,
                            name,
                            args: Vec::new(),
                            arg_names: Vec::new(),
                            variadic_kw: false,
                            pos: p,
                        },
                        ec,
                    );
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


#[path = "expr_pos.rs"]
mod expr_pos;
pub use self::expr_pos::bind_cast;
pub(super) use self::expr_pos::{binary_op_pos, collate_keyword_before, collate_keyword_pos, is_null_literal};
use self::expr_pos::{
    all_operand, arg_pos, bind_any_all, check_nonassoc_comparison, check_sublink,
    custom_prefix_operator, in_keyword_pos, qualified_prefix_operator, unary_op_pos,
};
#[cfg(test)]
use self::expr_pos::type_pos_after;

#[cfg(test)]
#[path = "expr_tests.rs"]
mod tests;
