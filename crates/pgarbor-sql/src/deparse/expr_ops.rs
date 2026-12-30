//! Operator, function, type naming, argument formatting, and parenthesis helpers for expression deparsing.

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::ext::ExtObject;
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data;
use pgarbor_types::names;
use pgarbor_types::resolve::func::{resolve_function, FuncCall};
use pgarbor_types::resolve::oper::resolve_operator;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeId;

use super::{coercion, expr, is_two_step, DeparseCtx};
use crate::ir::{BoolOp, BoundExpr, CastExpr, CoercionForm, ExprKind, OpExpr, OpRef, SortExpr};

/// `generate_function_name`: the quoted name of function `func` as called with `args`, schema-qualified when
/// the bare name would call something else there.
pub(super) fn function_display_name(
    ctx: &DeparseCtx,
    func: Oid,
    name: &str,
    args: &[BoundExpr],
    variadic: bool,
) -> Result<String> {
    let quoted = quote_identifier(name)?;
    if !ctx.opts.qualify_non_visible || calls_by_bare_name(ctx, func, name, args, variadic)? {
        return Ok(quoted);
    }
    let ns = match catalog_data::builtin_proc(func) {
        Some(p) => p.namespace,
        None => match ctx.catalog.snapshot().function(func) {
            Some(f) => f.namespace,
            None => return Err(pgarbor_catalog::errors::cache_lookup_failed("function", func)),
        },
    };
    let ns_name = match ctx.catalog.snapshot().namespace(ns) {
        Some(n) => ctx.catalog.namespace_name_or_temp(ns, &n.name),
        None => return Err(pgarbor_catalog::errors::cache_lookup_failed("namespace", ns)),
    };
    Ok(format!("{}.{}", quote_identifier(&ns_name)?, quoted))
}

fn calls_by_bare_name(ctx: &DeparseCtx, func: Oid, name: &str, args: &[BoundExpr], variadic: bool) -> Result<bool> {
    if !ctx.catalog.function_is_visible(func)? {
        return Ok(false);
    }
    // Only a user overload can take a call the binder resolved to `func` away from it.
    let others = ctx.catalog.snapshot().data().functions.values().any(|f| f.name == name && f.oid != func);
    if !others {
        return Ok(true);
    }
    let call = FuncCall {
        name: name.to_string(),
        arg_types: args.iter().map(|a| a.ty.oid).collect(),
        arg_names: vec![None; args.len()],
        variadic_keyword: variadic,
    };
    let candidates = ctx.catalog.function_candidates(None, name)?;
    Ok(resolve_function(ctx.env, &call, &candidates).is_ok_and(|found| found.oid == func))
}

/// `generate_qualified_type_name`/`format_type_with_typemod` for casts: `character varying(10)`,
/// `integer[]`, `public.mood` when not visible.
pub fn type_display_name(ctx: &DeparseCtx, ty: TypeId) -> Result<String> {
    if ctx.env.type_info(ty.oid).is_none() {
        return Err(pgarbor_catalog::errors::cache_lookup_failed("type", ty.oid));
    }
    // `format_type` qualifies every type that the search path does not resolve to itself.
    names::format_type(ctx.env, ty.oid, ty.typmod)
}

/// PG `generate_operator_name`: the operator's name when it finds that operator for operands of these types
/// (`left` absent for a prefix operator), else `OPERATOR(schema.name)`.
pub(super) fn op_name(ctx: &DeparseCtx, op: &OpRef, left: Option<Oid>, right: Oid) -> Result<String> {
    let builtin = op.op < FIRST_NORMAL_OID;
    let user_overloads = || ctx.catalog.snapshot().data().ext.values().any(|o| matches!(o, ExtObject::Operator(o) if o.name == op.name));
    if builtin && (!ctx.opts.qualify_non_visible || !user_overloads()) {
        return Ok(op.name.clone());
    }
    let Some(info) = ctx.catalog.operator_info(op.op) else {
        return Err(pgarbor_catalog::errors::cache_lookup_failed("operator", op.op));
    };
    let candidates = ctx.catalog.operator_candidates(None, &info.name)?;
    let found = resolve_operator(ctx.env, &info.name, left, right, &candidates);
    if !ctx.opts.qualify_non_visible || found.is_ok_and(|found| found.oid == op.op) {
        return Ok(info.name);
    }
    let Some(ns) = ctx.catalog.snapshot().namespace(info.namespace).map(|n| ctx.catalog.namespace_name_or_temp(info.namespace, &n.name)) else {
        return Err(pgarbor_catalog::errors::cache_lookup_failed("namespace", info.namespace));
    };
    Ok(format!("OPERATOR({}.{})", quote_identifier(&ns)?, info.name))
}

/// The type a comparison with a sub-select tests first.
pub(super) fn tested_type(test: &BoundExpr) -> Oid {
    match &test.kind {
        ExprKind::Row(row) => row.args.first().map_or(test.ty.oid, |f| f.ty.oid),
        _ => test.ty.oid,
    }
}

/// [`op_name`] for the operands of an operator expression.
pub(super) fn op_name_for(ctx: &DeparseCtx, op: &OpRef, args: &[BoundExpr]) -> Result<String> {
    match args {
        [right] => op_name(ctx, op, None, right.ty.oid),
        [left, right] => op_name(ctx, op, Some(left.ty.oid), right.ty.oid),
        _ => Err(PgError::internal("operator without operands")),
    }
}

/// Comma-separated list (`, `), with `VARIADIC ` in front of the last argument when `variadic`.
pub(super) fn push_args(ctx: &DeparseCtx, args: &[BoundExpr], variadic: bool, out: &mut String) -> Result<()> {
    let last = args.len().saturating_sub(1);
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if variadic && i == last {
            out.push_str("VARIADIC ");
        }
        argument(ctx, a, out)?;
    }
    Ok(())
}

/// The arguments of a call written with `name => value`; the defaults it left out stay out.
pub(super) fn named_args(
    ctx: &DeparseCtx,
    written: &(usize, Vec<(usize, String)>),
    args: &[BoundExpr],
    variadic: bool,
    out: &mut String,
) -> Result<()> {
    let (positional, named) = written;
    let order = (0..*positional).map(|at| (at, None)).chain(named.iter().map(|(at, name)| (*at, Some(name))));
    for (i, (at, name)) in order.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if variadic && at + 1 == args.len() {
            out.push_str("VARIADIC ");
        }
        if let Some(name) = name {
            out.push_str(&pgarbor_types::text::format::quote_identifier(name)?);
            out.push_str(" => ");
        }
        let arg = args.get(at).ok_or_else(|| PgError::internal("named argument without a parameter"))?;
        argument(ctx, arg, out)?;
    }
    Ok(())
}

/// The operand under the domain coercions that a domain-typed column needs to read as its base type.
/// PG reads such a Var directly, so no coercion is written around it.
pub(super) fn implicit_coercion_operand(e: &BoundExpr) -> &BoundExpr {
    match &e.kind {
        ExprKind::CoerceToDomain(c) => implicit_coercion_operand(&c.arg),
        ExprKind::Cast(c) if c.form == CoercionForm::Implicit => implicit_coercion_operand(&c.arg),
        _ => e,
    }
}

/// An operand of an operator or an argument of a function or list construct. PG deparses these with
/// `showimplicit`, so an implicit conversion to another type is written out (`(0)::numeric`,
/// `(name)::text`); elsewhere only the converted expression shows.
pub(super) fn argument(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    let (arg, two_step) = match &e.kind {
        ExprKind::Cast(c) if c.form == CoercionForm::Implicit => (&c.arg, is_two_step(c, e.ty)),
        ExprKind::CoerceToDomain(c) if c.form == CoercionForm::Implicit => (&c.arg, false),
        _ => return expr(ctx, e, out),
    };
    if arg.ty.oid == e.ty.oid {
        return expr(ctx, e, out);
    }
    coercion(ctx, arg, e.ty, two_step, out)
}

/// What an operand sits under, for the parenthesis rules of `PRETTY_PAREN`.
#[derive(Clone, Copy)]
pub(in crate::deparse) enum Parent {
    /// An operator; `rank` is set for a binary arithmetic operator, `first` for its left operand.
    Op { rank: Option<ArithRank>, first: bool },
    Bool(BoolOp),
    /// Any other construct that puts a keyword or `::type` next to its operand.
    Other,
}

/// Binding strength of the binary arithmetic operators, the only ones whose nesting is written without
/// parentheses.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::deparse) enum ArithRank {
    Additive,
    Multiplicative,
}

/// The rank goes by the name as printed (PG `get_simple_binary_op_name`): `OPERATOR(s.*)` is not `*`.
pub(super) fn arith_rank(ctx: &DeparseCtx, op: &OpExpr) -> Option<ArithRank> {
    if op.args.len() != 2 {
        return None;
    }
    match op_name_for(ctx, &op.op, &op.args).ok()?.as_str() {
        "+" | "-" => Some(ArithRank::Additive),
        "*" | "/" | "%" => Some(ArithRank::Multiplicative),
        _ => None,
    }
}

/// How a cast looks to the parenthesis rules: PG has one node per conversion, and only those that are
/// not function calls inherit the shape of their operand.
fn cast_is_call(c: &CastExpr, target: TypeId) -> bool {
    matches!(c.plan.steps.first(), Some(CastStep::Func { .. })) || casts_length(c, target)
}

/// The cast ends in a length coercion function (`::varchar(3)`).
pub(super) fn casts_length(c: &CastExpr, target: TypeId) -> bool {
    target.typmod >= 0 && (c.arg.ty.oid != target.oid || c.arg.ty.typmod != target.typmod)
}

/// Whether `PRETTY_PAREN` parenthesizes `e` below a conversion that is not written out.
pub(crate) fn wrapped_under_conversion(ctx: &DeparseCtx, e: &BoundExpr) -> bool {
    ctx.opts.pretty_paren && !is_simple(ctx, e, Parent::Other)
}

/// `e` reads unambiguously under `parent` without parentheses (PG `isSimpleNode`).
pub(super) fn is_simple(ctx: &DeparseCtx, e: &BoundExpr, parent: Parent) -> bool {
    let under_bool = matches!(parent, Parent::Bool(_));
    match &e.kind {
        ExprKind::Op(op) => match parent {
            Parent::Op { rank: Some(outer), first } => {
                arith_rank(ctx, op).is_some_and(|inner| inner > outer || (inner == outer && first))
            }
            _ => under_bool,
        },
        ExprKind::DistinctFrom(d) if d.negated => bool_is_simple(BoolOp::Not, parent),
        ExprKind::IsJson(j) if j.negated => bool_is_simple(BoolOp::Not, parent),
        ExprKind::Xml(x) if matches!(x.op, crate::ir::XmlOp::IsDocument { negated: true }) => bool_is_simple(BoolOp::Not, parent),
        // PG: a postfix test like `IS NULL`, unlike the other XML constructs.
        ExprKind::Xml(x) if matches!(x.op, crate::ir::XmlOp::IsDocument { .. }) => under_bool,
        ExprKind::SubLink(_)
        | ExprKind::NullTest(_)
        | ExprKind::BooleanTest(_)
        | ExprKind::DistinctFrom(_)
        | ExprKind::IsJson(_) => under_bool,
        ExprKind::Bool(b) => bool_is_simple(b.op, parent),
        ExprKind::ScalarArrayOp(_) | ExprKind::RowCompare(_) | ExprKind::Collate(_) | ExprKind::SubPlan(_) => false,
        ExprKind::Cast(c) => cast_is_call(c, e.ty) || is_simple(ctx, &c.arg, Parent::Other),
        ExprKind::CoerceToDomain(c) => is_simple(ctx, &c.arg, Parent::Other),
        _ => true,
    }
}

fn bool_is_simple(op: BoolOp, parent: Parent) -> bool {
    match parent {
        Parent::Bool(BoolOp::And) => op != BoolOp::Or,
        Parent::Bool(BoolOp::Or) => true,
        _ => false,
    }
}

/// An operand with the parentheses `PRETTY_PAREN` needs around it; without that flag every construct
/// brings its own. `convert` writes an implicit conversion out (see [`argument`]).
pub(in crate::deparse) fn operand(ctx: &DeparseCtx, e: &BoundExpr, parent: Parent, convert: bool, out: &mut String) -> Result<()> {
    let parens = ctx.opts.pretty_paren && !is_simple(ctx, e, parent);
    if parens {
        out.push('(');
    }
    if convert {
        argument(ctx, e, out)?;
    } else {
        expr(ctx, e, out)?;
    }
    if parens {
        out.push(')');
    }
    Ok(())
}

/// The parentheses an operator-like construct prints around itself, which `PRETTY_PAREN` drops.
pub(in crate::deparse) fn own_paren(ctx: &DeparseCtx, paren: char, out: &mut String) {
    if !ctx.opts.pretty_paren {
        out.push(paren);
    }
}

/// A sort, group or partition key that is not a plain column (PG `get_rule_sortgroupclause`): whatever
/// does not bring its own parentheses gets them.
pub(in crate::deparse) fn sort_key(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    if !matches!(e.kind, ExprKind::Column(_) | ExprKind::Const(_))
        && let Some(name) = ctx.namer.merged_column(e) {
            out.push_str(&name);
            return Ok(());
        }
    let parens = match &e.kind {
        ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::OuterRef(_) | ExprKind::Const(_) => false,
        ExprKind::Cast(c) if !ctx.opts.pretty_paren => matches!(c.plan.steps.first(), Some(CastStep::Func { .. })),
        ExprKind::FuncCall(_)
        | ExprKind::Aggref(_)
        | ExprKind::WindowFunc(_)
        | ExprKind::JsonCtor(_)
        | ExprKind::SqlJson(_) => true,
        _ => ctx.opts.pretty_paren,
    };
    if parens {
        out.push('(');
    }
    expr(ctx, e, out)?;
    if parens {
        out.push(')');
    }
    Ok(())
}

/// The fields of a `ROW(..)`.
pub(super) fn row_fields(ctx: &DeparseCtx, fields: &[BoundExpr], out: &mut String) -> Result<()> {
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        expr(ctx, field, out)?;
        // PG `get_rule_expr_toplevel`: a bare `t.*` in a row would expand to the columns of `t`.
        if matches!(&field.kind, ExprKind::Column(c) if c.attnum == 0) {
            out.push_str("::");
            out.push_str(&type_display_name(ctx, field.ty)?);
        }
    }
    Ok(())
}

/// `ORDER BY` / `WITHIN GROUP` keys (PG `get_rule_orderby`): `DESC` and non-default NULLS placement.
pub(super) fn sort_list(ctx: &DeparseCtx, items: &[SortExpr], out: &mut String) -> Result<()> {
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        sort_key(ctx, &s.expr, out)?;
        // The type's own `<` and `>`, however the order was written, print as nothing and `DESC`.
        let is = |o: &OpRef, desc| match index_am::user_sort_operator(ctx.catalog, s.expr.ty.oid, desc) {
            Some(operator) => o.op == operator,
            None => o.name == if desc { ">" } else { "<" },
        };
        let descending = match s.using_op.as_ref() {
            Some(o) if is(o, true) => Ok(true),
            Some(o) if is(o, false) => Ok(false),
            Some(o) => Err(o),
            None => Ok(s.descending),
        };
        match descending {
            Err(op) => {
                // PG: a USING operator always names the NULLS placement, "to eliminate ambiguity".
                out.push_str(" USING ");
                out.push_str(&op_name(ctx, op, Some(s.expr.ty.oid), s.expr.ty.oid)?);
                out.push_str(if s.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
            }
            Ok(descending) => {
                if descending {
                    out.push_str(" DESC");
                }
                if descending && !s.nulls_first {
                    out.push_str(" NULLS LAST");
                } else if !descending && s.nulls_first {
                    out.push_str(" NULLS FIRST");
                }
            }
        }
    }
    Ok(())
}
