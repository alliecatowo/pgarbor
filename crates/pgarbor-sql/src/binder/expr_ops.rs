//! Operators and operator-like expression forms (SQL-11).
//! PG references: `parse_oper.c` (`make_op`, `oper`, `right_oper`/`left_oper`, `op_error`),
//! `parse_expr.c` (`transformAExprOp`, `transformAExprOpAny/All`, `transformAExprDistinct`,
//! `transformAExprNullIf`, `transformAExprIn`, `transformAExprBetween`, `transformAExprSimilar`,
//! `make_row_comparison_op`, `make_row_distinct_op`, `transformBoolExpr`), `parse_func.c`.
//!
//! ## Operator resolution core: [`make_op`]
//! 1. Candidates: `ops::builtin_operator_candidates(name)` (+ user operators once the catalog has
//!    them) ; call `pgarbor_types::ops::resolve_operator(env, name, left_oid, right_oid, &cands)`
//!    with `unknown` for untyped literals/params. Errors come from there with the PG text
//!    (`operator does not exist: integer + text` 42883 + HINT `No operator matches the given name and
//!    argument types. You might need to add explicit type casts.`; `operator is not unique:
//!    unknown + unknown` 42725). Attach `pos` = the operator token position to errors lacking one.
//! 2. Coerce each argument to the resolved operand types with `coerce::try_coerce(.., Implicit)`
//!    (an `unknown` literal converts via input, so `1 + 'x'` fails with 22P02 at the literal).
//! 3. Result: `ExprKind::Op(OpExpr{op: OpRef{..}, args})` typed `ResolvedOperator::result` (for
//!    polymorphic operators the actual result type). `OpRef.strict/volatility` come from
//!    `catalog_data::builtin_proc(proc)`.
//! 4. Set-returning operands are not allowed (0A000 `set-returning functions are not allowed in X`).
//!
//! ## Operator spelling
//! `sqlparser::ast::BinaryOperator` -> PG operator name: Plus `+`, Minus `-`, Multiply `*`,
//! Divide `/`, Modulo `%`, StringConcat `||`, Gt `>`, Lt `<`, GtEq `>=`, LtEq `<=`, Eq `=`, NotEq
//! `<>`, BitwiseOr `|`, BitwiseAnd `&`, BitwiseXor `#`, PGBitwiseXor `#`, PGBitwiseShiftLeft `<<`,
//! PGBitwiseShiftRight `>>`, PGExp `^`, PGOverlap `&&`, PGRegexMatch `~`, PGRegexIMatch `~*`,
//! PGRegexNotMatch `!~`, PGRegexNotIMatch `!~*`, PGLikeMatch `~~`, PGILikeMatch `~~*`,
//! PGNotLikeMatch `!~~`, PGNotILikeMatch `!~~*`, PGStartsWith `^@`, Arrow `->`, LongArrow `->>`,
//! HashArrow `#>`, HashLongArrow `#>>`, AtAt `@@`, AtArrow `@>`, ArrowAt `<@`, Question `?`,
//! QuestionAnd `?&`, QuestionPipe `?|`, HashMinus `#-`, AtQuestion `@?`, DoubleHash `##`,
//! LtDashGt `<->`, AndLt `&<`, AndGt `&>`, QuestionDashPipe `?-|`, QuestionDoublePipe `?||`,
//! `PGCustomBinaryOperator(parts)` -> the joined text (user-defined operators; 42883 if absent),
//! `Spaceship`/`DuckIntegerDivide`/`MyIntegerDivide`/`Xor`/`Overlaps`/`Assignment`/... -> 42601
//! (other dialects) except `Overlaps` (`(a,b) OVERLAPS (c,d)` -> function `overlaps`).
//! `And`/`Or` -> `BoolExpr` (flatten LEFT-nested same-op chains only, like `makeAndExpr`/`makeOrExpr`: `a AND b AND c`
//! is one node, but a BETWEEN expansion or a parenthesized AND on the right stays nested (oracle viewdef
//! `((a) AND (b) AND ((c >= 1) AND (c <= 3)))`); operands via
//! `coerce::coerce_to_boolean` with `what` = `AND`/`OR`). Unary: Plus `+`, Minus `-` (a literal
//! operand is folded by `literal`), Not -> `BoolExpr(Not)` (what = `NOT`), PGBitwiseNot `~`,
//! PGSquareRoot `|/`, PGCubeRoot `||/`, PGPostfixFactorial `!` (removed in PG14: 42601),
//! PGPrefixFactorial `!!` (removed), PGAbs `@`.
//!
//! ## Comparison of rows
//! `(a,b) = (c,d)` -> AND of pairwise `=`; `<>` -> OR of pairwise `<>`; `<`,`<=`,`>`,`>=` ->
//! `ExprKind::RowCompare`; unequal arity -> 42601 `unequal number of entries in row expressions`
//! (`diag::unequal_row_entries`); `IS [NOT] DISTINCT FROM` on rows expands to AND/OR of
//! `DistinctFrom`.
//!
//! ## `x IN (list)` -> `ScalarArrayOp{use_or: true, op "="}` over an `ArrayExpr` of the coerced list
//! (common type via `coerce_to_common`, context `IN`); `NOT IN` -> `use_or: false, op "<>"`
//! (oracle EXPLAIN: `(a <> ALL ('{1,2}'::integer[]))`, i.e. `<> ALL`, not `NOT (= ANY)`). A single-element list becomes plain `x = e` / `x <> e`.
//! Row-valued left side with a list -> OR of row equalities.
//!
//! ## `BETWEEN`: `x BETWEEN a AND b` -> `x >= a AND x <= b` (the left operand is bound once and
//! cloned; volatile left operand is evaluated twice exactly like PG); `NOT BETWEEN` ->
//! `x < a OR x > b`; `BETWEEN SYMMETRIC` -> `(x>=a AND x<=b) OR (x>=b AND x<=a)`.
//!
//! ## `LIKE`/`ILIKE`/`SIMILAR TO`/`RLIKE`
//! `a LIKE b` -> operator `~~` (`NOT LIKE` -> `!~~`); `ILIKE` -> `~~*`/`!~~*`; `SIMILAR TO` ->
//! function call `similar_to_escape(b[, esc])` then operator `~` (negated `!~`) exactly as
//! `transformAExprSimilar`; `LIKE ... ESCAPE c` -> function `like_escape(pattern, escape)` on the
//! pattern; `RLIKE`/`REGEXP` are MySQL: 42601. Operand types: text-ish; `bytea LIKE bytea`
//! resolves to `~~` over bytea; unknown literals become text.
//!
//! ## `= ANY (array)` / `<op> ALL (array)` (`AnyOp`/`AllOp` with a non-subquery right side)
//! -> `ScalarArrayOp`. Right operand must be an array: else 42809 `op ANY/ALL (array) requires
//! array on right side` (`diag::any_all_needs_array`). The operator is resolved with left type and
//! the ARRAY ELEMENT type. Subquery right sides are `expr_sublink`.
//!
//! ## `IS [NOT] NULL` -> `NullTest` (`row_semantics` true when the argument is a composite/row);
//! `IS [NOT] TRUE|FALSE|UNKNOWN` -> `BooleanTest` with the argument coerced to boolean.
//! ## `AT TIME ZONE` -> function `timezone(zone, value)` (arguments swapped!): resolve via
//! `expr_func::call_function_by_name("timezone", ..)`.
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_catalog::index_am::row_equality_operator;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::anon_record::result_type;
use pgarbor_types::catalog_data::{self, CastContext};
use pgarbor_types::ops::{self, ResolvedOperator};
use pgarbor_types::resolve::coerce::{select_common_type, verify_common_type};
use pgarbor_types::{oids, registry, Datum, TypeEnv, TypeId};
use sqlparser::ast::{BinaryOperator, Expr, UnaryOperator, Value};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::{bind_arg, binary_op_pos, collate_keyword_pos, is_null_literal};
use super::expr_misc;
use super::expr_func;
use super::expr_sublink;
use super::literal;
use crate::diag;
use crate::ir::{
    ArrayExpr, BoolExpr, BoolOp, BoolTestKind, BooleanTest, BoundExpr, CoercionForm, DistinctFrom,
    ExprKind, FuncCallExpr, NullTest, OpExpr, OpRef, RowCompare, RowCompareKind, ScalarArrayOp,
};

/// PG operator name for a binary operator that is a plain `make_op` call (`None` for the forms
/// handled separately: AND/OR, OVERLAPS, user-defined and dialect-only operators).
fn binary_op_name(op: &BinaryOperator) -> Option<&'static str> {
    use BinaryOperator as B;
    Some(match op {
        B::Plus => "+",
        B::Minus => "-",
        B::Multiply => "*",
        B::Divide => "/",
        B::Modulo => "%",
        B::StringConcat => "||",
        B::Gt => ">",
        B::Lt => "<",
        B::GtEq => ">=",
        B::LtEq => "<=",
        B::Eq => "=",
        B::NotEq => "<>",
        B::BitwiseOr => "|",
        B::BitwiseAnd => "&",
        B::BitwiseXor | B::PGBitwiseXor => "#",
        B::PGBitwiseShiftLeft => "<<",
        B::PGBitwiseShiftRight => ">>",
        B::PGExp => "^",
        B::PGOverlap => "&&",
        B::PGRegexMatch => "~",
        B::PGRegexIMatch => "~*",
        B::PGRegexNotMatch => "!~",
        B::PGRegexNotIMatch => "!~*",
        B::PGLikeMatch => "~~",
        B::PGILikeMatch => "~~*",
        B::PGNotLikeMatch => "!~~",
        B::PGNotILikeMatch => "!~~*",
        B::PGStartsWith => "^@",
        B::Arrow => "->",
        B::LongArrow => "->>",
        B::HashArrow => "#>",
        B::HashLongArrow => "#>>",
        B::AtAt => "@@",
        B::AtArrow => "@>",
        B::ArrowAt => "<@",
        B::HashMinus => "#-",
        B::AtQuestion => "@?",
        B::Question => "?",
        B::QuestionAnd => "?&",
        B::QuestionPipe => "?|",
        B::DoubleHash => "##",
        B::LtDashGt => "<->",
        B::AndLt => "&<",
        B::AndGt => "&>",
        B::LtLtPipe => "<<|",
        B::PipeGtGt => "|>>",
        B::AndLtPipe => "&<|",
        B::PipeAndGt => "|&>",
        B::LtCaret => "<^",
        B::GtCaret => ">^",
        B::QuestionHash => "?#",
        B::QuestionDash => "?-",
        B::QuestionDashPipe => "?-|",
        B::QuestionDoublePipe => "?||",
        B::At => "@",
        B::TildeEq => "~=",
        _ => return None,
    })
}

/// PG operator name for a prefix operator handled by `make_op` (`None` for NOT, `-` of a literal
/// and the removed factorial operators).
fn unary_op_name(op: &UnaryOperator) -> Option<&'static str> {
    use UnaryOperator as U;
    Some(match op {
        U::Plus => "+",
        U::Minus => "-",
        U::BitwiseNot => "~",
        U::PGSquareRoot => "|/",
        U::PGCubeRoot => "||/",
        U::PGAbs => "@",
        U::AtDashAt => "@-@",
        U::DoubleAt => "@@",
        U::Hash => "#",
        U::QuestionDash => "?-",
        U::QuestionPipe => "?|",
        _ => return None,
    })
}

/// Operator name of `OPERATOR(schema.op)`; `pg_catalog` qualification is transparent.
fn custom_operator_name(parts: &[String]) -> String {
    if parts.len() == 2 && parts[0] == "pg_catalog" {
        parts[1].clone()
    } else {
        parts.join(".")
    }
}

/// Operator name of `ORDER BY ... USING [OPERATOR(schema.)]op`, with its schema kept.
pub(super) fn using_operator_name(name: &sqlparser::ast::ObjectName) -> String {
    let parts: Vec<String> = name
        .0
        .iter()
        .map(|p| p.as_ident().map_or_else(|| p.to_string(), |id| id.value.clone()))
        .collect();
    custom_operator_name(&parts)
}

/// Peel parentheses (`Expr::Nested`) off an AST node.
fn strip_nested(e: &Expr) -> &Expr {
    match e {
        Expr::Nested(inner) => strip_nested(inner),
        other => other,
    }
}

/// Positional items of a row constructor `(a, b)` written at the AST level.
fn tuple_items(e: &Expr) -> Option<&[Expr]> {
    match strip_nested(e) {
        Expr::Tuple(v) => Some(v.as_slice()),
        _ => None,
    }
}

/// A `ROW(..)` operand compared field by field. A row coerced to a composite type (`ROW(..)::t`)
/// is a composite value instead: PG compares it with the record operators, not row-wise.
fn is_row(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::Row(_)) && e.ty.oid == oids::RECORD
}

/// Convert an operand to the resolved operand type (`try_coerce(.., Implicit)`; the no-path case is
/// reported by `coerce_strict`).
fn coerce_operand(b: &mut Binder, arg: BoundArg, target: Oid) -> Result<BoundExpr> {
    if arg.ty().oid == target {
        return Ok(arg.expr);
    }
    coerce::coerce_strict(
        b,
        &arg,
        TypeId::of(target),
        CastContext::Implicit,
        CoercionForm::Implicit,
    )
}

/// Bind an operand expression and reject a set-returning call where the context forbids it.
fn bind_operand(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundArg> {
    let arg = bind_arg(b, e, ec)?;
    if !ec.srf_ok
        && let ExprKind::FuncCall(f) = &arg.expr.kind
            && f.retset {
                return Err(diag::srf_not_allowed(ec.clause, arg.pos));
            }
    Ok(arg)
}

/// Operand of a comparison: a row constructor written in the statement is compared field by field.
#[derive(Clone)]
pub(super) enum CmpOperand {
    /// Fields of `(a, b)` / `ROW(a, b)`. Unknown-typed fields stay unknown so that they resolve against
    /// the other side's fields (`ROW(NULL) = ROW(1)`).
    Row(Vec<BoundArg>, Option<u32>),
    Scalar(BoundArg),
}

impl CmpOperand {
    /// The operand as one value (unknown fields of a row resolve to text like a plain `ROW`).
    fn into_arg(self, b: &mut Binder) -> Result<BoundArg> {
        match self {
            CmpOperand::Row(fields, pos) => Ok(BoundArg::new(expr_misc::row_from_args(b, fields)?, pos)),
            CmpOperand::Scalar(arg) => Ok(arg),
        }
    }
}

pub(super) fn bind_cmp_operand(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<CmpOperand> {
    let inner = strip_nested(e);
    match expr_func::bind_row_fields(b, inner, ec)? {
        Some(fields) => Ok(CmpOperand::Row(fields, b.pos(inner))),
        None => Ok(CmpOperand::Scalar(bind_operand(b, e, ec)?)),
    }
}

/// Resolve `name` for the given operand types (`left` `None` for prefix operators) and coerce both
/// operands to the resolved types. Returns the resolution and the coerced operands (left first).
fn resolve_coerce(
    b: &mut Binder,
    name: &str,
    left: Option<BoundArg>,
    right: BoundArg,
    pos: Option<u32>,
) -> Result<(ResolvedOperator, Vec<BoundExpr>)> {
    let (bare, cands) = operator_candidates(b, name, pos)?;
    let env: &dyn TypeEnv = b.env;
    let lt = left.as_ref().map(|l| l.ty().oid);
    let resolved = ops::resolve_operator_spelled(env, name, &bare, lt, right.ty().oid, &cands)
        .map_err(|e| diag::with_position(e, pos))?;
    let mut args = Vec::with_capacity(2);
    if let Some(l) = left {
        let target = resolved.left.ok_or_else(|| {
            PgError::internal("binder: binary operator resolved without a left operand type")
        })?;
        args.push(coerce_operand(b, l, target)?);
    }
    args.push(coerce_operand(b, right, resolved.right)?);
    Ok((resolved, args))
}

/// Resolve a binary operator name to its OID for the given operands (PG `compatible_oper_opid`).
pub(super) fn resolve_binary_op(b: &mut Binder, name: &str, left: BoundArg, right: BoundArg, pos: Option<u32>) -> Result<Oid> {
    resolve_coerce(b, name, Some(left), right, pos).map(|(resolved, _)| resolved.oid)
}

/// Resolve an operator for a pair of operand types (no expressions needed).
fn resolve_full(
    b: &Binder,
    name: &str,
    left: Option<Oid>,
    right: Oid,
    pos: Option<u32>,
) -> Result<(ResolvedOperator, OpRef)> {
    let (bare, cands) = operator_candidates(b, name, pos)?;
    let env: &dyn TypeEnv = b.env;
    let resolved = ops::resolve_operator_spelled(env, name, &bare, left, right, &cands)
        .map_err(|e| diag::with_position(e, pos))?;
    let op = op_ref(b, resolved.oid)?;
    Ok((resolved, op))
}

/// Candidate operators for a possibly schema-qualified operator name (`schema.===` from
/// `OPERATOR(schema.===)`): builtin and user operators along the search path (amendment
/// pgarbor-sql-05). Returns the bare operator name and the candidates.
pub fn operator_candidates(b: &Binder, name: &str, pos: Option<u32>) -> Result<(String, Vec<ops::OperCandidate>)> {
    let op_start = name
        .char_indices()
        .rev()
        .take_while(|(_, c)| "~!@#^&|`?+-*/%<>=".contains(*c))
        .last()
        .map(|(i, _)| i)
        .unwrap_or(name.len());
    let (schema, op) = if op_start > 1 && name[..op_start].ends_with('.') {
        (Some(&name[..op_start - 1]), &name[op_start..])
    } else {
        (None, name)
    };
    let cands = b.env.operator_candidates(schema, op).map_err(|e| diag::with_position(e, pos))?;
    Ok((op.to_string(), cands))
}

/// Resolve and build one operator application (`left` is `None` for prefix operators). `name` is the
/// PG operator name. `pos` is the position of the operator token (falls back to the left operand's).
pub fn make_op(
    b: &mut Binder,
    name: &str,
    left: Option<BoundArg>,
    right: BoundArg,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let pos = pos.or_else(|| left.as_ref().and_then(|l| l.pos));
    let (resolved, args) = resolve_coerce(b, name, left, right, pos)?;
    let op = op_ref(b, resolved.oid)?;
    let result = if resolved.oid < FIRST_NORMAL_OID {
        result_type(resolved.result, args.iter().map(|a| a.ty))
    } else {
        resolved.result
    };
    let retset = match catalog_data::builtin_proc(op.proc) {
        Some(p) => p.retset,
        None => b.env.snapshot().function(op.proc).is_some_and(|f| f.retset),
    };
    if retset {
        // Only a call runs a function that returns a set, so the operator is bound as the call it stands for.
        b.last_srf_pos = pos;
        let call = FuncCallExpr {
            func: op.proc,
            name: op.name.clone(),
            args,
            variadic: false,
            retset,
            volatility: op.volatility,
            strict: op.strict,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            input_collation: 0,
            packed_arg: false,
            identity_next: false, written_args: None,
        };
        return Ok(BoundExpr::new(ExprKind::FuncCall(Box::new(call)), result));
    }
    Ok(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args })), result))
}

/// Build an [`OpRef`] for an operator OID found by resolution: name from `catalog_data`, strictness
/// and volatility from the implementing proc. 42883 never (OID is valid by construction); XX000 if
/// the OID is unknown.
pub fn op_ref(b: &Binder, op_oid: Oid) -> Result<OpRef> {
    if catalog_data::builtin_operator(op_oid).is_none() {
        // User operator (amendment pgarbor-sql-rewrite-rls-merge): strictness/volatility of its user or builtin proc.
        let info = b
            .env
            .operator_info(op_oid)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for operator {op_oid}")))?;
        let (volatility, strict) = match catalog_data::builtin_proc(info.proc) {
            Some(p) => (p.volatility, p.strict),
            None => match b.env.snapshot().function(info.proc) {
                Some(f) => (f.volatility.to_types(), f.strict),
                None => {
                    return Err(PgError::internal(format!("cache lookup failed for function {}", info.proc)));
                }
            },
        };
        return Ok(OpRef { op: op_oid, proc: info.proc, name: info.name, volatility, strict, collation: 0 });
    }
    let op = catalog_data::builtin_operator(op_oid)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for operator {op_oid}")))?;
    let proc = catalog_data::builtin_proc(op.proc).ok_or_else(|| {
        PgError::internal(format!("cache lookup failed for function {}", op.proc))
    })?;
    Ok(OpRef {
        op: op_oid,
        proc: op.proc,
        name: op.name.to_string(),
        volatility: proc.volatility,
        strict: proc.strict,
        collation: 0,
    })
}

/// Resolve the `=` / `<` ... operator for a given operand type pair (planner-independent helper for
/// IN lists, row comparison, NULLIF, DISTINCT, ANY/ALL, GROUP BY, IN-subquery).
pub fn resolve_named_op(
    b: &mut Binder,
    name: &str,
    left: pgarbor_types::TypeId,
    right: pgarbor_types::TypeId,
    pos: Option<u32>,
) -> Result<OpRef> {
    resolve_full(b, name, Some(left.oid), right.oid, pos).map(|(_, op)| op)
}

/// The `=` a row comparison by the ordering operator `op` tests its leading columns with. For a user
/// operator it comes from the btree family of `op`, not from the name `=`, which can mean another one.
pub(super) fn row_equality_op(b: &mut Binder, op: &OpRef, left: TypeId, right: TypeId, pos: Option<u32>) -> Result<OpRef> {
    if op.op < FIRST_NORMAL_OID {
        return resolve_named_op(b, "=", left, right, pos);
    }
    let eq = row_equality_operator(b.env, op.op)
        .or_else(|| extension_equality(b, op.op, left, right))
        .ok_or_else(|| diag::row_operator_uninterpretable(&op.name, pos))?;
    op_ref(b, eq)
}

/// The contrib extensions here create their operators without the btree operator class PostgreSQL's
/// scripts also create, so the `=` of that class is the extension's `=` beside the ordering operator.
fn extension_equality(b: &Binder, op: pgarbor_common::Oid, left: TypeId, right: TypeId) -> Option<pgarbor_common::Oid> {
    let snap = b.env.snapshot();
    let extension_of = |oid| snap.extension_member_of(&ObjectAddress { class: ObjClass::Operator, oid, sub_id: 0 });
    let extension = extension_of(op)?;
    let namespace = snap.user_operator(op)?.namespace;
    snap.user_operators()
        .find(|o| {
            o.name == "=" && o.namespace == namespace && o.left == left.oid && o.right == right.oid
                && extension_of(o.oid) == Some(extension)
        })
        .map(|o| o.oid)
}

/// `BinaryOp` (arithmetic, comparison, string, JSON, AND/OR, ...). See "Operator spelling".
pub fn bind_binary_op(
    b: &mut Binder,
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    match op {
        BinaryOperator::And => bind_connective(b, left, right, BoolOp::And, ec),
        BinaryOperator::Or => bind_connective(b, left, right, BoolOp::Or, ec),
        BinaryOperator::Overlaps => bind_overlaps(b, left, right, op_pos, ec),
        BinaryOperator::PGCustomBinaryOperator(parts) => {
            let name = custom_operator_name(parts);
            bind_plain_binary(b, &name, left, right, op_pos, ec)
        }
        // An unqualified user operator token such as `===` (see `parser::spell_operator_runs`).
        BinaryOperator::Custom(name) => bind_plain_binary(b, name.as_str(), left, right, op_pos, ec),
        other => match binary_op_name(other) {
            Some(name) => bind_plain_binary(b, name, left, right, op_pos, ec),
            None => Err(diag::syntax_error_near(&other.to_string(), op_pos)),
        },
    }
}

/// `a AND b AND c` / `a OR b OR c`: one node with every operand, bound and checked left to right. PG's
/// grammar makes the same list out of the left-nested chain (`makeAndExpr` / `makeOrExpr`).
fn bind_connective(b: &mut Binder, left: &Expr, right: &Expr, op: BoolOp, ec: ExprCtx) -> Result<BoundExpr> {
    let what = if op == BoolOp::And { "AND" } else { "OR" };
    let operands = connective_operands(left, right, op);
    let mut args = Vec::with_capacity(operands.len());
    for e in operands {
        let arg = bind_operand(b, e, ec)?;
        args.push(coerce::coerce_to_boolean(b, &arg, what)?);
    }
    Ok(BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL))
}

/// The operands of a chain, in order. As in PG, the first operand continues the chain if it is one of
/// the same kind, with or without parentheses, and a later operand in parentheses is one operand.
/// Without them a right operand of the same kind is part of a long chain as `nesting` regroups it.
fn connective_operands<'e>(left: &'e Expr, right: &'e Expr, op: BoolOp) -> Vec<&'e Expr> {
    let mut operands = Vec::new();
    // Operands still to take apart, the next one last, and whether the chain starts with them.
    let mut pending = vec![(right, false), (left, true)];
    while let Some((e, is_first)) = pending.pop() {
        match connective(if is_first { strip_nested(e) } else { e }) {
            Some((kind, left, right)) if kind == op => pending.extend([(right, false), (left, is_first)]),
            _ => operands.push(e),
        }
    }
    operands
}

/// `e` as `left AND right` or `left OR right`.
fn connective(e: &Expr) -> Option<(BoolOp, &Expr, &Expr)> {
    match e {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => Some((BoolOp::And, left, right)),
        Expr::BinaryOp { left, op: BinaryOperator::Or, right } => Some((BoolOp::Or, left, right)),
        _ => None,
    }
}

/// Binary operator with both operands bound; rows take the row-comparison forms.
fn bind_plain_binary(
    b: &mut Binder,
    name: &str,
    left: &Expr,
    right: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let l = bind_cmp_operand(b, left, ec)?;
    let mut row_link = None;
    let r = match (&l, strip_nested(right)) {
        (CmpOperand::Row(fields, _), Expr::Subquery(q)) => {
            // PG `transformAExprOp`: a row constructor beside a sub-select is `ROWCOMPARE_SUBLINK`.
            let row = expr_sublink::bind_row_operand_subquery(b, q, fields.len(), op_pos, ec)?;
            row_link = row.first().and_then(expr_sublink::selected_row_link);
            CmpOperand::Row(row.into_iter().map(|x| BoundArg::new(x, op_pos)).collect(), op_pos)
        }
        _ => bind_cmp_operand(b, right, ec)?,
    };
    let (l, r) = match (l, r) {
        (CmpOperand::Row(l, _), CmpOperand::Row(r, _)) => {
            let compared = row_comparison(b, name, l, r, op_pos)?;
            return Ok(match row_link {
                Some(link) => expr_sublink::row_compare_link(link, compared),
                None => compared,
            });
        }
        (l, r) => (l.into_arg(b)?, r.into_arg(b)?),
    };
    check_operator_collations(b, &l, &r, right)?;
    check_implicit_collation_conflict(b, name, &l, &r)?;
    make_op(b, name, Some(l), r, op_pos)
}



/// `IS [NOT] NULL|TRUE|FALSE|UNKNOWN`. `test`: "null", "true", "false", "unknown".
/// `e IS NULL` (`is_null`) or `e IS NOT NULL` without row semantics, also for a composite value.
pub fn bind_scalar_null_test(b: &mut Binder, e: &Expr, is_null: bool, ec: ExprCtx) -> Result<BoundExpr> {
    let a = bind_operand(b, e, ec)?;
    let test = NullTest { arg: a.expr, is_null, row_semantics: false };
    Ok(BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL))
}

pub fn bind_is_test(
    b: &mut Binder,
    e: &Expr,
    test: &str,
    negated: bool,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let a = bind_operand(b, e, ec)?;
    match test {
        "null" => {
            // PG `argisrow`: a domain over a composite is a row too (`type_is_rowtype`).
            let base = registry::base_type(b.env, a.ty().oid);
            let row_semantics = is_row(&a.expr)
                || base == oids::RECORD
                || registry::type_info(b.env, base)
                    .map(|t| t.is_composite())
                    .unwrap_or(false);
            Ok(BoundExpr::new(
                ExprKind::NullTest(Box::new(NullTest {
                    arg: a.expr,
                    is_null: !negated,
                    row_semantics,
                })),
                TypeId::BOOL,
            ))
        }
        "true" | "false" | "unknown" => {
            let (clause, kind) = match (test, negated) {
                ("true", false) => ("IS TRUE", BoolTestKind::IsTrue),
                ("true", true) => ("IS NOT TRUE", BoolTestKind::IsNotTrue),
                ("false", false) => ("IS FALSE", BoolTestKind::IsFalse),
                ("false", true) => ("IS NOT FALSE", BoolTestKind::IsNotFalse),
                (_, false) => ("IS UNKNOWN", BoolTestKind::IsUnknown),
                (_, true) => ("IS NOT UNKNOWN", BoolTestKind::IsNotUnknown),
            };
            let arg = coerce::coerce_to_boolean(b, &a, clause)?;
            Ok(BoundExpr::new(
                ExprKind::BooleanTest(Box::new(BooleanTest { arg, test: kind })),
                TypeId::BOOL,
            ))
        }
        _ => Err(PgError::internal(format!("binder: unknown IS test {test}"))),
    }
}

/// Position of the last `AT TIME ZONE` written before the zone expression at `zone_pos`.
fn at_time_zone_pos(src: &crate::source::SourceMap, zone_pos: Option<u32>) -> Option<u32> {
    let end = (zone_pos? as usize).checked_sub(1)?;
    let text = src.text();
    let end = text.char_indices().nth(end).map_or(text.len(), |(byte, _)| byte);
    let before = text[..end].to_ascii_lowercase();
    let ats: Vec<usize> = before.match_indices("at").map(|(i, _)| i).collect();
    let at = ats.into_iter().rev().find(|&i| {
        before[..i].ends_with(|c: char| !c.is_alphanumeric() && c != '_')
            && before[i..].split_whitespace().take(3).eq(["at", "time", "zone"])
    })?;
    Some(src.pos_of_byte(at))
}

/// Whether the source text at the 1-based character position `pos` starts with the keyword `kw`
/// (ASCII case-insensitive) as a whole word.
fn keyword_at(src: &crate::source::SourceMap, pos: Option<u32>, kw: &str) -> bool {
    let Some(start) = pos.and_then(|p| (p as usize).checked_sub(1)) else { return false };
    let Some((byte, _)) = src.text().char_indices().nth(start) else { return false };
    let rest = &src.text()[byte..];
    rest.get(..kw.len()).is_some_and(|word| word.eq_ignore_ascii_case(kw))
        && !rest[kw.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
}

/// Marks a `timezone` call written as `ts AT TIME ZONE zone` (PG `COERCE_SQL_SYNTAX`).
fn mark_sql_at_time_zone(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_at_time_zone = true;
    }
    e
}

/// Marks a one-argument `timezone` call written as `ts AT LOCAL` (PG `COERCE_SQL_SYNTAX`).
fn mark_sql_at_local(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_at_local = true;
    }
    e
}

/// `AtTimeZone { timestamp, time_zone }` is `timezone(time_zone, timestamp)`; `ts AT LOCAL` (which the
/// parser writes as `ts AT TIME ZONE current_setting('TimeZone')` with the zone at the `LOCAL` keyword)
/// is the one-argument `timezone(ts)`.
pub fn bind_at_time_zone(
    b: &mut Binder,
    timestamp: &Expr,
    time_zone: &Expr,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    // The grammar locates the call at the `AT` keyword.
    let pos = at_time_zone_pos(b.src, b.pos(time_zone)).or_else(|| b.pos(timestamp));
    // Only the parser's own `current_setting` call: a column may be named `local` too.
    let written_by_parser = matches!(time_zone, Expr::Function(f) if f.name.to_string() == "current_setting");
    if written_by_parser && keyword_at(b.src, b.pos(time_zone), "local") {
        let ts = bind_operand(b, timestamp, ec)?;
        return expr_func::call_function_by_name(b, "timezone", vec![ts], pos, ec).map(mark_sql_at_local);
    }
    let zone = bind_operand(b, time_zone, ec)?;
    let ts = bind_operand(b, timestamp, ec)?;
    expr_func::call_function_by_name(b, "timezone", vec![zone, ts], pos, ec).map(mark_sql_at_time_zone)
}

#[path = "expr_ops_cmp.rs"]
mod expr_ops_cmp;
pub use self::expr_ops_cmp::{
    bind_any_all_array, bind_between, bind_distinct_from, bind_in_list, bind_like, bind_unary_op,
};
pub(super) use self::expr_ops_cmp::{bind_named_prefix_op, marked_quantifier, row_pair_op};
use self::expr_ops_cmp::{
    bind_overlaps, check_implicit_collation_conflict, check_operator_collations, row_comparison,
};

#[cfg(test)]
#[path = "expr_ops_tests.rs"]
mod tests;
