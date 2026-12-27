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
    if !ec.srf_ok {
        if let ExprKind::FuncCall(f) = &arg.expr.kind {
            if f.retset {
                return Err(diag::srf_not_allowed(ec.clause, arg.pos));
            }
        }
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

/// Implicit (column) collation of a bare column operand of the current query level: `Some(oid)` for
/// a collatable table column whose collation is not the default one. Any other shape is not
/// modelled and yields `None`, which can only hide a conflict, never invent one.
fn column_implicit_collation(b: &Binder, e: &BoundExpr) -> Option<Oid> {
    let ExprKind::Column(cr) = &e.kind else {
        return None;
    };
    if cr.levels_up != 0 || cr.attnum <= 0 {
        return None;
    }
    let scope = b.scope().ok()?;
    let entry = scope.range_table.get((cr.rt_index as usize).checked_sub(1)?)?;
    let crate::ir::RangeKind::Relation { oid, .. } = &entry.table().kind else {
        return None;
    };
    let col = b.env.snapshot().relation(*oid)?.columns.get((cr.attnum as usize) - 1)?;
    if col.collation == 0 || col.collation == oids::DEFAULT_COLLATION {
        return None;
    }
    Some(col.collation)
}

/// PG `assign_collations`: two operands of an ordering comparison with different implicit
/// collations have no determinable collation; the comparison fails with 42P22 (PG raises it when
/// the comparison function runs).
fn check_implicit_collation_conflict(
    b: &Binder,
    name: &str,
    l: &BoundArg,
    r: &BoundArg,
) -> Result<()> {
    if !matches!(name, "<" | "<=" | ">" | ">=") {
        return Ok(());
    }
    let (Some(lc), Some(rc)) = (column_implicit_collation(b, &l.expr), column_implicit_collation(b, &r.expr)) else {
        return Ok(());
    };
    if lc == rc {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::INDETERMINATE_COLLATION,
        "could not determine which collation to use for string comparison",
    )
    .with_hint("Use the COLLATE clause to set the collation explicitly."))
}

/// PG `assign_collations` for a binary operator: two different explicit collations on the operands
/// conflict (42P21 `collation mismatch between explicit collations "a" and "b"`), reported at the
/// `COLLATE` clause of the right operand. Only operands written `x COLLATE c` carry an explicit
/// collation here.
fn check_operator_collations(b: &Binder, l: &BoundArg, r: &BoundArg, right: &Expr) -> Result<()> {
    let (ExprKind::Collate(lc), ExprKind::Collate(rc)) = (&l.expr.kind, &r.expr.kind) else {
        return Ok(());
    };
    if lc.collation == rc.collation {
        return Ok(());
    }
    let msg = format!(
        "collation mismatch between explicit collations \"{}\" and \"{}\"",
        expr_func::collation_name(b, lc.collation)?,
        expr_func::collation_name(b, rc.collation)?
    );
    let pos = match strip_nested(right) {
        Expr::Collate { expr, .. } => collate_keyword_pos(b.src, expr),
        _ => None,
    }
    .or(r.pos);
    Err(diag::with_position(PgError::new(SqlState::COLLATION_MISMATCH, msg), pos))
}

/// A comparison operator applied to two bound operands; two row constructors compare field by field.
fn compare(b: &mut Binder, name: &str, l: CmpOperand, r: CmpOperand, pos: Option<u32>) -> Result<BoundExpr> {
    match (l, r) {
        (CmpOperand::Row(l, _), CmpOperand::Row(r, _)) => row_comparison(b, name, l, r, pos),
        (l, r) => {
            let (l, r) = (l.into_arg(b)?, r.into_arg(b)?);
            make_op(b, name, Some(l), r, pos)
        }
    }
}

/// `(a1,..,an) op (b1,..,bn)` (PG `make_row_comparison_op`): `=` is the AND of the pairwise operators,
/// `<>` their OR, and the `<` family `ExprKind::RowCompare` with that operator and `=` per column pair.
fn row_comparison(
    b: &mut Binder,
    name: &str,
    l: Vec<BoundArg>,
    r: Vec<BoundArg>,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let mut pairs = Vec::with_capacity(l.len());
    check_row_widths(&l, &r, pos)?;
    for (x, y) in l.into_iter().zip(r) {
        pairs.push(row_pair_op(b, name, x, y, pos)?);
    }
    if pairs.len() == 1 {
        if let Some(only) = pairs.pop() {
            return Ok(only);
        }
    }
    let Some(op) = pairs.first().and_then(pair_operator).map(|op| op.name.clone()) else {
        return Err(PgError::internal("binder: row comparison without an operator"));
    };
    let kind = match op.as_str() {
        "=" => return Ok(BoundExpr::and_all(pairs)),
        "<>" => return Ok(BoundExpr::or_all(pairs)),
        "<" => RowCompareKind::Lt,
        "<=" => RowCompareKind::Le,
        ">" => RowCompareKind::Gt,
        ">=" => RowCompareKind::Ge,
        // PG `make_row_comparison_op`: another operator means what its btree strategy says (`~<=~` is the
        // `<=` of text_pattern_ops). Strategy 3 is equality, which the names above already cover.
        other => {
            let strategy = pairs.first().and_then(pair_operator).and_then(|o| pgarbor_catalog::index_am::btree_strategy(o.op));
            match strategy {
                Some(1) => RowCompareKind::Lt,
                Some(2) => RowCompareKind::Le,
                Some(4) => RowCompareKind::Ge,
                Some(5) => RowCompareKind::Gt,
                _ => return Err(diag::row_operator_uninterpretable(other, pos)),
            }
        }
    };
    let mut node = RowCompare { kind, left: Vec::new(), right: Vec::new(), ops: Vec::new(), eq_ops: Vec::new() };
    for pair in pairs {
        let ExprKind::Op(op) = pair.kind else {
            return Err(PgError::internal("binder: row comparison without an operator"));
        };
        let OpExpr { op, args } = *op;
        let mut it = args.into_iter();
        let (Some(ll), Some(rr), None) = (it.next(), it.next(), it.next()) else {
            return Err(PgError::internal("binder: row comparison operand missing"));
        };
        node.eq_ops.push(row_equality_op(b, &op, ll.ty, rr.ty, pos)?);
        node.ops.push(op);
        node.left.push(ll);
        node.right.push(rr);
    }
    Ok(BoundExpr::new(ExprKind::RowCompare(Box::new(node)), TypeId::BOOL))
}

fn pair_operator(e: &BoundExpr) -> Option<&OpRef> {
    match &e.kind {
        ExprKind::Op(op) => Some(&op.op),
        _ => None,
    }
}

/// Two row constructors must have the same, non-zero number of fields.
fn check_row_widths(l: &[BoundArg], r: &[BoundArg], pos: Option<u32>) -> Result<()> {
    if l.len() != r.len() {
        return Err(diag::unequal_row_entries(pos));
    }
    if l.is_empty() {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot compare rows of zero length");
        return Err(diag::with_position(e, pos));
    }
    Ok(())
}

/// The operator of one column of a row comparison; it must yield boolean.
pub(super) fn row_pair_op(b: &mut Binder, name: &str, l: BoundArg, r: BoundArg, pos: Option<u32>) -> Result<BoundExpr> {
    let e = make_op(b, name, Some(l), r, pos)?;
    if e.ty.oid != oids::BOOL {
        let msg = format!("row comparison operator must yield type boolean, not type {}", b.type_name(e.ty));
        return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
    }
    Ok(e)
}

/// `(a, b) OVERLAPS (c, d)` is the function call `overlaps(a, b, c, d)`.
fn bind_overlaps(
    b: &mut Binder,
    left: &Expr,
    right: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let lhs = match tuple_items(left) {
        Some(v) if v.len() == 2 => v,
        _ => {
            return Err(diag::syntax(
                "wrong number of parameters on left side of OVERLAPS expression",
                op_pos,
            ))
        }
    };
    let rhs = match tuple_items(right) {
        Some(v) if v.len() == 2 => v,
        _ => {
            return Err(diag::syntax(
                "wrong number of parameters on right side of OVERLAPS expression",
                op_pos,
            ))
        }
    };
    let mut args = Vec::with_capacity(4);
    for e in lhs.iter().chain(rhs.iter()) {
        args.push(bind_operand(b, e, ec)?);
    }
    let mut call = expr_func::call_function_by_name(b, "overlaps", args, op_pos, ec)?;
    if let ExprKind::FuncCall(f) = &mut call.kind {
        f.sql_normalize = true;
    }
    Ok(call)
}

/// `UnaryOp` including `NOT`.
pub fn bind_unary_op(
    b: &mut Binder,
    op: &UnaryOperator,
    operand: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    match op {
        UnaryOperator::Not => {
            let a = bind_operand(b, operand, ec)?;
            let arg = coerce::coerce_to_boolean(b, &a, "NOT")?;
            Ok(BoundExpr::not(arg))
        }
        UnaryOperator::Minus => {
            // `-5` is a negative constant (PG `doNegate`), not a call to the prefix `-` operator.
            if let Expr::Value(v) = strip_nested(operand) {
                let numeric = match &v.value {
                    Value::Number(..) => true,
                    Value::HexStringLiteral(_) => literal::is_hex_integer(b.src, v),
                    _ => false,
                };
                if numeric {
                    return literal::bind_value(b, v, true);
                }
            }
            prefix_op(b, "-", operand, op_pos, ec)
        }
        UnaryOperator::BangNot | UnaryOperator::PGPostfixFactorial => {
            Err(diag::syntax_error_near("!", op_pos))
        }
        UnaryOperator::PGPrefixFactorial => prefix_op(b, "!!", operand, op_pos, ec),
        other => match unary_op_name(other) {
            Some(name) => prefix_op(b, name, operand, op_pos, ec),
            None => Err(diag::syntax_error_near(&other.to_string(), op_pos)),
        },
    }
}

/// `OPERATOR([schema.]op) operand`: a prefix operator applied by name (see `expr::qualified_prefix_operator`).
pub(super) fn bind_named_prefix_op(
    b: &mut Binder,
    name: &str,
    operand: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    prefix_op(b, name, operand, op_pos, ec)
}

fn prefix_op(
    b: &mut Binder,
    name: &str,
    operand: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let a = bind_operand(b, operand, ec)?;
    let pos = op_pos.or_else(|| b.pos(operand));
    let bound = make_op(b, name, None, a, pos)?;
    if !ec.srf_ok && matches!(&bound.kind, ExprKind::FuncCall(f) if f.retset) {
        return Err(diag::srf_not_allowed(ec.clause, pos));
    }
    Ok(bound)
}

/// The lower bound of `x BETWEEN SYMMETRIC low AND high`: `parser::mark_between_symmetric` wraps it in a call of
/// [`crate::parser::SYMMETRIC_MARKER`] because sqlparser 0.63 has no SYMMETRIC flag. `None` for a plain bound.
fn symmetric_low(low: &Expr) -> Option<&Expr> {
    use sqlparser::ast::{FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart};
    let Expr::Function(f) = low else { return None };
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return None };
    if id.quote_style != Some('"') || id.value != crate::parser::SYMMETRIC_MARKER {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))] => Some(inner),
        _ => None,
    }
}

/// `Between { expr, negated, low, high }`: `x >= a AND x <= b`, `NOT BETWEEN` is `x < a OR x > b`.
/// The left operand is bound once and cloned. (sqlparser 0.63 has no SYMMETRIC flag.)
pub fn bind_between(
    b: &mut Binder,
    e: &Expr,
    negated: bool,
    low: &Expr,
    high: &Expr,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let pos = infix_pos(b, e);
    let symmetric = symmetric_low(low);
    let x = bind_cmp_operand(b, e, ec)?;
    let lo = bind_cmp_operand(b, symmetric.unwrap_or(low), ec)?;
    let hi = bind_cmp_operand(b, high, ec)?;
    // `x BETWEEN a AND b` is `x >= a AND x <= b`, its negation `x < a OR x > b`.
    let (lo_op, hi_op) = if negated { ("<", ">") } else { (">=", "<=") };
    let within = |parts| if negated { BoundExpr::or_all(parts) } else { BoundExpr::and_all(parts) };
    let first = vec![
        compare(b, lo_op, x.clone(), lo.clone(), pos)?,
        compare(b, hi_op, x.clone(), hi.clone(), pos)?,
    ];
    if symmetric.is_none() {
        return Ok(within(first));
    }
    // PG `transformAExprBetween`: SYMMETRIC also accepts the bounds the other way round.
    let second = vec![compare(b, lo_op, x.clone(), hi, pos)?, compare(b, hi_op, x, lo, pos)?];
    let both = vec![within(first), within(second)];
    Ok(if negated { BoundExpr::and_all(both) } else { BoundExpr::or_all(both) })
}

/// Position of the operator or keyword written after the operand `left` (PG locates an `A_Expr` there).
fn infix_pos(b: &Binder, left: &Expr) -> Option<u32> {
    binary_op_pos(b.src, left).or_else(|| b.pos(left))
}

/// `InList { expr, list, negated }`.
pub fn bind_in_list(
    b: &mut Binder,
    e: &Expr,
    list: &[Expr],
    negated: bool,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let pos = infix_pos(b, e);
    let x = bind_cmp_operand(b, e, ec)?;
    if list.is_empty() {
        return Err(diag::syntax_error_near(")", pos));
    }
    let mut items = Vec::with_capacity(list.len());
    for it in list {
        items.push(bind_cmp_operand(b, it, ec)?);
    }
    bind_in_items(b, x, items, negated, pos)
}

/// `x IN (items)` (`negated`: `x NOT IN (items)`, operator `<>` combined with AND).
///
/// Mirrors PG `transformAExprIn`: two or more items without columns of this query become a
/// `ScalarArrayOp` over an `ArrayExpr` of the common type (`x = ANY (ARRAY[..])`) when the left side and
/// those items have a common type with an array type. Every other item is its own comparison.
fn bind_in_items(
    b: &mut Binder,
    x: CmpOperand,
    items: Vec<CmpOperand>,
    negated: bool,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let name = if negated { "<>" } else { "=" };
    let mut parts = Vec::with_capacity(items.len());
    let mut separate = items;
    if let CmpOperand::Scalar(left) = &x {
        let mut elements: Vec<BoundArg> = Vec::with_capacity(separate.len());
        let mut others: Vec<CmpOperand> = Vec::new();
        for item in &separate {
            match item {
                CmpOperand::Scalar(arg) if !has_local_column(&arg.expr) => elements.push(arg.clone()),
                other => others.push(other.clone()),
            }
        }
        if elements.len() > 1 {
            if let Some(test) = in_array_test(b, name, left, elements, negated, pos)? {
                parts.push(test);
                separate = others;
            }
        }
    }
    for item in separate {
        let (l, r) = match (row_fields_of(&x), row_fields_of(&item)) {
            (Some(l), Some(r)) => (CmpOperand::Row(l, pos), CmpOperand::Row(r, pos)),
            _ => (x.clone(), item),
        };
        parts.push(compare(b, name, l, r, pos)?);
    }
    Ok(if negated {
        BoundExpr::and_all(parts)
    } else {
        BoundExpr::or_all(parts)
    })
}

/// The fields of a row operand as PG's `transformAExprIn` and `transformAExprDistinct` see it: both test the
/// transformed operands for `RowExpr`. A `ROW(...)` is one, and so is a composite cast of a row constructor
/// (`ROW(1,NULL)::ct1`, bound as a row with coerced fields). The `=` operator tests raw syntax, so it does not.
fn row_fields_of(op: &CmpOperand) -> Option<Vec<BoundArg>> {
    match op {
        CmpOperand::Row(fields, _) => Some(fields.clone()),
        CmpOperand::Scalar(arg) => match &arg.expr.kind {
            ExprKind::Row(row) => Some(row.args.iter().map(|e| BoundArg::new(e.clone(), arg.pos)).collect()),
            _ => None,
        },
    }
}

/// Does the expression use a column of the query being bound (PG `contain_vars_of_level(.., 0)`)?
fn has_local_column(e: &BoundExpr) -> bool {
    let mut cols = Vec::new();
    e.collect_columns(0, &mut cols);
    !cols.is_empty()
}

/// `left = ANY (ARRAY[elements])` (`<> ALL` when negated); `None` when the operands have no common type
/// or that type has no array type.
fn in_array_test(
    b: &mut Binder,
    name: &str,
    left: &BoundArg,
    elements: Vec<BoundArg>,
    negated: bool,
    pos: Option<u32>,
) -> Result<Option<BoundExpr>> {
    let env: &dyn TypeEnv = b.env;
    let mut types: Vec<Oid> = vec![left.ty().oid];
    types.extend(elements.iter().map(|a| a.ty().oid));
    let Ok(common) = select_common_type(env, &types, "IN") else { return Ok(None) };
    if common == oids::RECORD
        || verify_common_type(env, &types, common, "IN").is_err()
        || registry::array_type_of(env, common).is_none()
    {
        return Ok(None);
    }
    let (name, cands) = operator_candidates(b, name, pos)?;
    let resolved = ops::resolve_operator(env, &name, Some(left.ty().oid), common, &cands)
        .map_err(|e| diag::with_position(e, pos))?;
    let Some(array_type) = registry::array_type_of(env, resolved.right) else { return Ok(None) };
    let op = op_ref(b, resolved.oid)?;
    let left_expr = coerce_operand(b, left.clone(), resolved.left.unwrap_or(left.ty().oid))?;
    let mut coerced = Vec::with_capacity(elements.len());
    // As in PG, the items take the common type before the operator's input type: `varchar_col IN ($1, $2)`
    // types the parameters as varchar even though the operator that compares them takes text.
    for element in elements {
        let pos = element.pos;
        let expr = coerce_operand(b, element, common)?;
        coerced.push(expr);
    }
    let Some(common_array) = registry::array_type_of(b.env, common) else { return Ok(None) };
    let mut array = BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements: coerced, elem_type: common, multidims: false })),
        TypeId::of(common_array),
    );
    // PG `coerce_to_target_type`: coercing a specific composite array type to record[] is a no-op
    // (returns the original node unchanged, without wrapping in a cast or relabel).
    let complex_to_record_array = array_type == oids::RECORD_ARRAY
        && b.env.type_info(common).is_some_and(|t| t.is_composite());
    if common_array != array_type && !complex_to_record_array {
        array = coerce_operand(b, BoundArg::new(array, pos), array_type)?;
    }
    let test = ScalarArrayOp { op, use_or: !negated, left: left_expr, right: array };
    Ok(Some(BoundExpr::new(ExprKind::ScalarArrayOp(Box::new(test)), TypeId::BOOL)))
}

/// `Like`/`ILike`/`SimilarTo` (module docs). `kind`: 0 = LIKE, 1 = ILIKE, 2 = SIMILAR TO.
///
/// `escape` is a literal ESCAPE character (the only form the signature can carry).
pub fn bind_like(
    b: &mut Binder,
    kind: u8,
    negated: bool,
    e: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let pos = infix_pos(b, e);
    let subject = bind_operand(b, e, ec)?;
    let pat = bind_operand(b, pattern, ec)?;
    let esc = if let Some(e) = escape {
        let arg = bind_operand(b, e, ec)?;
        // The escape helper merges its own input collations before the operator
        // merges the helper's result collation with the subject's.
        check_operator_collations(b, &pat, &arg, e)?;
        check_operator_collations(b, &subject, &arg, e)?;
        Some(arg)
    } else {
        None
    };
    check_operator_collations(b, &subject, &pat, pattern)?;
    let (opname, pattern_arg) = match kind {
        0 | 1 => {
            let name = match (kind, negated) {
                (0, false) => "~~",
                (0, true) => "!~~",
                (_, false) => "~~*",
                (_, true) => "!~~*",
            };
            let p = match esc {
                Some(x) => {
                    let f =
                        expr_func::call_function_by_name(b, "like_escape", vec![pat, x], pos, ec)?;
                    BoundArg::new(f, pos)
                }
                None => pat,
            };
            (name, p)
        }
        2 => {
            let mut args = vec![pat];
            if let Some(x) = esc {
                args.push(x);
            }
            let f = expr_func::call_function_by_name(b, "similar_to_escape", args, pos, ec)?;
            (if negated { "!~" } else { "~" }, BoundArg::new(f, pos))
        }
        _ => return Err(PgError::internal("binder: unknown LIKE kind")),
    };
    make_op(b, opname, Some(subject), pattern_arg, pos)
}

/// The operator name, its token and the right operand of `AnyOp`/`AllOp` when the parser carries an
/// operator sqlparser cannot quantify in a marked tuple.
pub(super) fn marked_quantifier<'a>(compare_op: &BinaryOperator, right: &'a Expr) -> Option<(&'a str, &'a Expr, &'a [Expr])> {
    let (BinaryOperator::PGRegexMatch, Expr::Tuple(items)) = (compare_op, right) else { return None };
    let marker = items.first()?;
    let Expr::Identifier(id) = marker else { return None };
    let name = id.value.strip_prefix(crate::parser::QUANTIFIED_OPERATOR_MARKER)?;
    Some((name, marker, items.get(1..)?))
}

/// `AnyOp`/`AllOp` against an array expression (`compare_op`, `right`, `is_some`).
///
/// The operator is resolved for (left type, array element type). An `unknown` right side (a string
/// literal such as `'{1,2}'`) is converted to the array type of the left operand.
pub fn bind_any_all_array(
    b: &mut Binder,
    left: &Expr,
    compare_op: &BinaryOperator,
    right: &Expr,
    is_all: bool,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let (name, right, op_pos) = match marked_quantifier(compare_op, right) {
        Some((name, marker, [operand])) => (name, operand, b.pos(marker).or(op_pos)),
        Some(_) => return Err(diag::syntax_error_near(",", op_pos)),
        None => match binary_op_name(compare_op) {
            Some(name) => (name, right, op_pos),
            None => return Err(diag::syntax_error_near(&compare_op.to_string(), op_pos)),
        },
    };
    let l = bind_operand(b, left, ec)?;
    let r = bind_operand(b, right, ec)?;
    let pos = op_pos.or(l.pos);
    let rpos = r.pos;
    // `make_scalar_array_op`: an array of unknown type takes its element type from the operator, which is
    // chosen as for one unknown operand.
    let untyped = r.ty().oid == oids::UNKNOWN;
    let env: &dyn TypeEnv = b.env;
    let elem = if untyped {
        oids::UNKNOWN
    } else {
        registry::element_type_of(env, r.ty().oid).ok_or_else(|| diag::any_all_needs_array(pos))?
    };
    let (bare, cands) = operator_candidates(b, name, pos)?;
    let resolved = ops::resolve_operator_spelled(env, name, &bare, Some(l.ty().oid), elem, &cands)
        .map_err(|e| diag::with_position(e, pos))?;
    if resolved.result.oid != oids::BOOL {
        return Err(diag::with_position(
            PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "op ANY/ALL (array) requires operator to yield boolean",
            ),
            pos,
        ));
    }
    let lt = resolved.left.unwrap_or(l.ty().oid);
    let op = op_ref(b, resolved.oid)?;
    let left_expr = coerce_operand(b, l, lt)?;
    let right_expr = if elem == resolved.right
        || (resolved.right == oids::RECORD && env.type_info(elem).is_some_and(|t| t.typtype == b'c'))
    {
        r.expr
    } else {
        let env: &dyn TypeEnv = b.env;
        let arr = registry::array_type_of(env, resolved.right).ok_or_else(|| diag::any_all_needs_array(pos))?;
        coerce_operand(b, BoundArg::new(r.expr, rpos), arr)?
    };
    Ok(BoundExpr::new(
        ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
            op,
            use_or: !is_all,
            left: left_expr,
            right: right_expr,
        })),
        TypeId::BOOL,
    ))
}

/// `IS [NOT] DISTINCT FROM`.
pub fn bind_distinct_from(
    b: &mut Binder,
    left: &Expr,
    right: &Expr,
    negated: bool,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    // PG `make_nulltest_from_distinct`: against a plain NULL this is a null test, which needs no `=` operator.
    if is_null_literal(left) || is_null_literal(right) {
        let other = if is_null_literal(right) { left } else { right };
        let arg = bind_operand(b, other, ec)?.expr;
        let test = NullTest { arg, is_null: negated, row_semantics: false };
        return Ok(BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL));
    }
    let l = bind_cmp_operand(b, left, ec)?;
    let r = bind_cmp_operand(b, right, ec)?;
    // PG locates the A_Expr at the `IS` token.
    let pos = op_pos.or_else(|| b.pos(left));
    let (l, r) = match (row_fields_of(&l), row_fields_of(&r)) {
        (Some(lf), Some(rf)) => (CmpOperand::Row(lf, pos), CmpOperand::Row(rf, pos)),
        _ => (l, r),
    };
    match (l, r) {
        (CmpOperand::Row(l, _), CmpOperand::Row(r, _)) => {
            // PG `make_row_distinct_op`: zero-length rows are not distinct.
            if l.len() != r.len() {
                return Err(diag::unequal_row_entries(pos));
            }
            if l.is_empty() {
                return Ok(BoundExpr::constant(Datum::Bool(negated), TypeId::BOOL));
            }
            let mut parts = Vec::with_capacity(l.len());
            for (x, y) in l.into_iter().zip(r) {
                parts.push(distinct_pair(b, x, y, negated, pos)?);
            }
            Ok(if negated { BoundExpr::and_all(parts) } else { BoundExpr::or_all(parts) })
        }
        (l, r) => {
            let (l, r) = (l.into_arg(b)?, r.into_arg(b)?);
            distinct_pair(b, l, r, negated, pos)
        }
    }
}

fn distinct_pair(
    b: &mut Binder,
    l: BoundArg,
    r: BoundArg,
    negated: bool,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let (resolved, args) = resolve_coerce(b, "=", Some(l), r, pos)?;
    if resolved.result.oid != oids::BOOL {
        return Err(diag::with_position(
            PgError::new(
                SqlState::DATATYPE_MISMATCH,
                "IS DISTINCT FROM requires = operator to yield boolean",
            ),
            pos,
        ));
    }
    let eq = op_ref(b, resolved.oid)?;
    let mut it = args.into_iter();
    let left = it
        .next()
        .ok_or_else(|| PgError::internal("binder: DISTINCT operand missing"))?;
    let right = it
        .next()
        .ok_or_else(|| PgError::internal("binder: DISTINCT operand missing"))?;
    Ok(BoundExpr::new(
        ExprKind::DistinctFrom(Box::new(DistinctFrom {
            left,
            right,
            eq,
            negated,
        })),
        TypeId::BOOL,
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantified_multiplication_reports_wrong_object_type() -> Result<()> {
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
        for (sql, message) in [
            ("SELECT 33 * ANY ('{1,2,3}')", "op ANY/ALL (array) requires operator to yield boolean"),
            ("SELECT 33 * ALL (ARRAY[1])", "op ANY/ALL (array) requires operator to yield boolean"),
            ("SELECT 33 * ANY (44)", "op ANY/ALL (array) requires array on right side"),
        ] {
            let raw = crate::parse_one(sql)?;
            let err = crate::bind(&raw, &ctx).err().expect("quantified multiplication must fail");
            assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE, "{sql}");
            assert_eq!(err.message, message, "{sql}");
            assert_eq!(err.position, Some(11), "{sql}");
        }
        Ok(())
    }

    #[test]
    fn pattern_escape_expressions_and_collations() -> Result<()> {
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
        for sql in [
            "SELECT 'a_c'::bytea LIKE 'a$__'::bytea ESCAPE '$'::bytea",
            "SELECT 'a_c' NOT ILIKE 'A#_C' ESCAPE lower('#'::text)",
            "SELECT 'a' SIMILAR TO 'a' ESCAPE NULL::text",
            "SELECT substring('Thomas' FOR 2::bigint)",
        ] {
            crate::bind(&crate::parse_one(sql)?, &ctx)?;
        }
        for sql in [
            r#"SELECT 'a' COLLATE "C" LIKE 'a' COLLATE "POSIX""#,
            r#"SELECT 'a' COLLATE "C" LIKE 'a' ESCAPE ('#' COLLATE "POSIX")"#,
            r#"SELECT 'a' SIMILAR TO ('a' COLLATE "C") ESCAPE ('#' COLLATE "POSIX")"#,
        ] {
            let raw = crate::parse_one(sql)?;
            let err = crate::bind(&raw, &ctx).err().expect("conflicting collations");
            assert_eq!(err.sqlstate, SqlState::COLLATION_MISMATCH, "{sql}");
        }
        Ok(())
    }

    #[test]
    fn binary_spelling_common_operators() {
        assert_eq!(binary_op_name(&BinaryOperator::Plus), Some("+"));
        assert_eq!(binary_op_name(&BinaryOperator::NotEq), Some("<>"));
        assert_eq!(binary_op_name(&BinaryOperator::PGLikeMatch), Some("~~"));
        assert_eq!(binary_op_name(&BinaryOperator::PGILikeMatch), Some("~~*"));
        assert_eq!(binary_op_name(&BinaryOperator::PGNotLikeMatch), Some("!~~"));
        assert_eq!(
            binary_op_name(&BinaryOperator::PGNotILikeMatch),
            Some("!~~*")
        );
        assert_eq!(binary_op_name(&BinaryOperator::Spaceship), None);
        assert_eq!(binary_op_name(&BinaryOperator::Xor), None);
    }

    #[test]
    fn unary_spelling() {
        assert_eq!(unary_op_name(&UnaryOperator::Minus), Some("-"));
        assert_eq!(unary_op_name(&UnaryOperator::PGSquareRoot), Some("|/"));
        assert_eq!(unary_op_name(&UnaryOperator::PGPostfixFactorial), None);
        assert_eq!(unary_op_name(&UnaryOperator::Not), None);
    }

    #[test]
    fn custom_operator_names() {
        assert_eq!(
            custom_operator_name(&["pg_catalog".to_string(), "+".to_string()]),
            "+"
        );
        assert_eq!(
            custom_operator_name(&["myschema".to_string(), "+".to_string()]),
            "myschema.+"
        );
    }

    /// The operands of the AND/OR chain `sql` parses to, as text.
    fn operands(sql: &str, op: BoolOp) -> Vec<String> {
        let e = crate::parser::parse_expr_text(sql).expect("parses");
        let (_, left, right) = connective(&e).expect("a chain");
        connective_operands(left, right, op).iter().map(|e| e.to_string()).collect()
    }

    #[test]
    fn chains_flatten_on_the_left_only() {
        assert_eq!(operands("a and b and c", BoolOp::And), ["a", "b", "c"]);
        assert_eq!(operands("((a and b)) and c", BoolOp::And), ["a", "b", "c"]);
        assert_eq!(operands("a and (b and c)", BoolOp::And), ["a", "(b AND c)"]);
        assert_eq!(operands("a and b or c and d or e", BoolOp::Or), ["a AND b", "c AND d", "e"]);
    }

    #[test]
    fn long_chains_keep_their_operands_in_order() {
        let names: Vec<String> = (0..1000).map(|i| format!("c{i}")).collect();
        assert_eq!(operands(&names.join(" or "), BoolOp::Or), names);
        assert_eq!(operands(&format!("({}) and x", names.join(" and ")), BoolOp::And).len(), 1001);
        assert_eq!(operands(&format!("x and ({})", names.join(" and ")), BoolOp::And).len(), 2);
        // An operand in parentheses stays one, wherever regrouping puts it, unless it is the first.
        for at in [0, 1, 2, 3, 4, 31, 32, 63, 64, 98, 99] {
            let mut names = names[..100].to_vec();
            names[at] = "(x AND y)".into();
            let found = operands(&names.join(" and "), BoolOp::And);
            if at == 0 {
                assert_eq!((found.len(), found[0].as_str(), found[1].as_str()), (101, "x", "y"));
            } else {
                assert_eq!(found, names, "{at}");
            }
        }
    }
}
