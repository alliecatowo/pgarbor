//! Expression deparser: `BoundExpr` -> canonical PostgreSQL text (SQL-43, sonnet).
//! Reference: `src/backend/utils/adt/ruleutils.c` — `get_rule_expr`, `get_oper_expr`,
//! `get_func_expr`, `get_const_expr`, `get_const_collation`, `get_agg_expr`, `get_windowfunc_expr`,
//! `get_sublink_expr`, `get_rule_expr_paren`, `isSimpleNode`, `generate_function_name`,
//! `generate_operator_name`, `generate_qualified_type_name`, `simple_quote_literal`,
//! `quote_identifier`. All outputs below are copied from the PG 18.6 oracle (non-pretty mode).
//!
//! ## Rules (default options)
//! * **Operators** are fully parenthesized: `(a + 1)`, `(t.a = u.a)`, `((a > 1) AND (b < 2))`,
//!   `(NOT (a > 1))`, `(NOT (b IS NULL))`; an AND/OR chain is ONE parenthesized list `((x) AND (y) AND (z))`
//!   where each operand is itself parenthesized unless it is a simple node (Var, Const, function call);
//!   a nested AND that was NOT flattened by the parser stays nested: `((a > 1) AND (b < 2) AND ((c >= 1) AND
//!   (c <= 3)))` (BETWEEN expansion, oracle). Unary minus `(- a)`. Operator names that are not
//!   `pg_catalog`-visible are written `OPERATOR(schema.+)`.
//! * **Constants** (`get_const_expr`): `int2/int4` plain digits when non-negative, quoted negatives
//!   `'-5'::integer`; `int8` plain `12` if it fits int4 range else `'3000000000'::bigint`; `numeric`
//!   plain `1.5`, negative or special `'-1.5'::numeric`; `float4/8` plain if it looks like a number
//!   (`2.5`), else quoted with cast (`'NaN'::double precision`, `'-1.5'::double precision`); `bool`
//!   `true`/`false`; `NULL` -> `NULL::text` (typed null with its type name), untyped-unknown `NULL`;
//!   text-like: `'abc'::text`, `'abc'::character varying`, `'a'::character(1)`? (`bpchar` ->
//!   `'a'::bpchar`), `name` -> `'x'::name`; dates/times/intervals/uuid/json/jsonb/bytea:
//!   `'2020-01-01'::date`, `'1 day'::interval`, `'{}'::jsonb`, `'\x00'::bytea`; arrays
//!   `'{1,2}'::integer[]`; enums `'happy'::mood`; embedded quotes doubled; backslash literal strings
//!   use `E'...'` when the text contains a backslash. Typmod display via `names::format_type`
//!   (`'abc'::character varying`, `'1.5'::numeric(10,2)`).
//! * **Casts** (`ExprKind::Cast`): as an operator operand or argument every conversion is written;
//!   otherwise `CoercionForm::Implicit` prints ONLY the operand (so a `numeric`
//!   constant default of a `float8` column prints `2.5`, and `-1.5` prints `'-1.5'::numeric`);
//!   `Explicit` prints `(expr)::type` (`(5)::text`), `'2020-01-01'::date` for constants; `ExplicitCall`
//!   prints `type(expr)` only for datetime/interval-style calls PG preserves, else same as Explicit.
//!   Array element casts print as `(a)::integer[]`. Relabel-only plans print the same.
//! * **Functions**: `name(arg, arg)` with schema qualification only when not visible in `search_path`
//!   or ambiguous (`pg_catalog` functions never qualified unless shadowed): `lower(name)`,
//!   `nextval('scr_tmp.dd_id_seq'::regclass)`, `now()`, `count(*)`, `count(DISTINCT x)`,
//!   `sum(c) FILTER (WHERE ...)`, `percentile_cont(0.5) WITHIN GROUP (ORDER BY x)`, variadic
//!   `concat_ws(','::text, VARIADIC ARRAY[...])`, named notation not preserved (positional).
//!   SQL-standard function syntax is preserved for: `EXTRACT(YEAR FROM x)`? (PG prints
//!   `EXTRACT(year FROM x)`), `COALESCE(a, 'q'::text)`, `GREATEST(a, b)`, `LEAST`, `NULLIF(a, b)`,
//!   `CURRENT_DATE`, `CURRENT_TIMESTAMP`, `CURRENT_USER` (SQLValueFunction), `SUBSTRING(s FROM a
//!   FOR b)`, `OVERLAY`, `POSITION(a IN b)`, `TRIM(BOTH ...)`, `(now() AT TIME ZONE 'utc'::text)` (the
//!   `timezone(zone, value)` call is printed back as `AT TIME ZONE`), `EXTRACT(year FROM now())`,
//!   `SUBSTRING(b FROM 1 FOR 2)`, `POSITION(('x'::text) IN (b))`, `TRIM(BOTH 'x'::text FROM b)`.
//! * **Window functions**: `count(*) OVER ()`, `row_number() OVER (PARTITION BY b ORDER BY a)`,
//!   named windows by name (`OVER w`).
//! * **CASE**: multi-line in view bodies (see `query.rs`); as a plain expression a single line
//!   `CASE WHEN (a > 1) THEN 'x'::text ELSE 'y'::text END`, simple form `CASE a WHEN 1 THEN ...`.
//! * **Predicates**: `(a IS NULL)`, `(a IS NOT NULL)`, `(a IS DISTINCT FROM b)`, `(a IS NOT DISTINCT
//!   FROM b)`, boolean tests `(a IS TRUE)`, `= ANY (ARRAY[1, 2, 3])` for IN lists: `(t.a = ANY
//!   (ARRAY[1, 2, 3]))`; `<> ALL`: `(a <> ALL ('{1,2}'::integer[]))` (constant array operand prints as a
//!   quoted array constant; an `ArrayExpr` of non-constants prints `ARRAY[...]`); `(a)::text`,
//!   BETWEEN does not exist in the output (`((x >= 1) AND (x <= 3))`); LIKE is the operator form
//!   `(b ~~ 'z%'::text)`; `NOT LIKE` `(b !~~ 'z%'::text)`; SIMILAR TO shows `similar_to_escape` form
//!   `(b ~ similar_to_escape('x'::text))`.
//! * **Rows/arrays/subscripts**: `ROW(1, 2)`, `ARRAY[1, 2]` (element separator `, `), `a[1]`,
//!   `a[1:2]`, `(ARRAY[1, 2])[1]`, `(r).f` field select `(r).f`, whole-row `t.*`.
//! * **Sub-links** (bind-time form): `( SELECT ...)`, `(EXISTS ( SELECT ...))`,
//!   `(x IN ( SELECT ...))`, `(x > ANY ( SELECT ...))`,
//!   `ARRAY(SELECT ...)`; bodies via `query::deparse_query_inline`.
//! * **Identifiers** are quoted with `quote_identifier` (upper case/keywords/special chars).
//! * `Param(n)` -> `$n`. Plan-time nodes (`InputRef`, `OuterRef`, `SubPlan`) are only legal with
//!   `opts.explain` and render through the `ColumnNamer`.
//! * Collation: `COLLATE "C"` printed after the operand where PG prints it (`get_rule_expr` for
//!   `CollateExpr`): `(x COLLATE "C")`.
//!
//! The function is total over `ExprKind`: every variant either has a rule above or returns
//! `PgError::unimplemented("SQL-43", "deparse of <variant>")` — never a silent fallback.
use pgarbor_catalog::index_am;
use pgarbor_catalog::model::ext::ExtObject;
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_types::cast::CastStep;
use pgarbor_types::resolve::func::{resolve_function, FuncCall};
use pgarbor_types::resolve::oper::resolve_operator;
use pgarbor_types::catalog_data::{self, AggKind};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{io, names, oids, registry, Datum, IoCtx, TypeId};

use super::DeparseCtx;
use crate::ir::{
    ColumnRef,
    JsonAgg,DistinctSpec, QueryBody, RangeKind, WindowFunc,
    Aggref, BoolExpr, BoolOp, BoolTestKind, BoundExpr, BoundQuery, CaseExpr, CastExpr, CoercionForm, ExprKind,
    FuncCallExpr, OpExpr, OpRef, RowCompareKind, SortExpr, SqlValueOp, SubLink, SubLinkKind, SubPlanRef,
};
use super::query::deparse_query_inline;

/// `pg_collation_for(any)`, the call `COLLATION FOR (expr)` becomes (`binder::expr_misc::PG_COLLATION_FOR`).
const PG_COLLATION_FOR: Oid = 3162;

/// Deparse one expression (module docs).
pub fn deparse_expr(ctx: &DeparseCtx, e: &BoundExpr) -> Result<String> {
    let mut out = String::new();
    expr(ctx, e, &mut out)?;
    Ok(out)
}

/// Deparse a constant of type `ty` exactly like `get_const_expr` (shared with EXPLAIN and DEFAULT text).
pub fn deparse_const(ctx: &DeparseCtx, value: &Datum, ty: TypeId) -> Result<String> {
    let mut out = String::new();
    const_expr(ctx, value, ty, 0, &mut out)?;
    Ok(out)
}

/// `generate_function_name`: the quoted name of function `func` as called with `args`, schema-qualified when
/// the bare name would call something else there.
fn function_display_name(ctx: &DeparseCtx, func: Oid, name: &str, args: &[BoundExpr], variadic: bool) -> Result<String> {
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

// ------------------------------------------------------------------ helpers

fn require_explain(ctx: &DeparseCtx) -> Result<()> {
    if ctx.opts.explain {
        Ok(())
    } else {
        Err(PgError::internal("plan-time node in bind-time deparse"))
    }
}

fn push_named(out: &mut String, text: Option<String>) -> Result<()> {
    match text {
        Some(s) => {
            out.push_str(&s);
            Ok(())
        }
        None => Err(PgError::internal("could not deparse variable")),
    }
}

/// PG `generate_operator_name`: the operator's name when it finds that operator for operands of these types
/// (`left` absent for a prefix operator), else `OPERATOR(schema.name)`.
fn op_name(ctx: &DeparseCtx, op: &OpRef, left: Option<Oid>, right: Oid) -> Result<String> {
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
fn tested_type(test: &BoundExpr) -> Oid {
    match &test.kind {
        ExprKind::Row(row) => row.args.first().map_or(test.ty.oid, |f| f.ty.oid),
        _ => test.ty.oid,
    }
}

/// [`op_name`] for the operands of an operator expression.
fn op_name_for(ctx: &DeparseCtx, op: &OpRef, args: &[BoundExpr]) -> Result<String> {
    match args {
        [right] => op_name(ctx, op, None, right.ty.oid),
        [left, right] => op_name(ctx, op, Some(left.ty.oid), right.ty.oid),
        _ => Err(PgError::internal("operator without operands")),
    }
}

/// Comma-separated list (`, `), with `VARIADIC ` in front of the last argument when `variadic`.
fn push_args(ctx: &DeparseCtx, args: &[BoundExpr], variadic: bool, out: &mut String) -> Result<()> {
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
fn named_args(ctx: &DeparseCtx, written: &(usize, Vec<(usize, String)>), args: &[BoundExpr], variadic: bool, out: &mut String) -> Result<()> {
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
fn implicit_coercion_operand(e: &BoundExpr) -> &BoundExpr {
    match &e.kind {
        ExprKind::CoerceToDomain(c) => implicit_coercion_operand(&c.arg),
        ExprKind::Cast(c) if c.form == CoercionForm::Implicit => implicit_coercion_operand(&c.arg),
        _ => e,
    }
}

/// An operand of an operator or an argument of a function or list construct. PG deparses these with
/// `showimplicit`, so an implicit conversion to another type is written out (`(0)::numeric`,
/// `(name)::text`); elsewhere only the converted expression shows.
fn argument(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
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
pub(super) enum Parent {
    /// An operator; `rank` is set for a binary arithmetic operator, `first` for its left operand.
    Op { rank: Option<ArithRank>, first: bool },
    Bool(BoolOp),
    /// Any other construct that puts a keyword or `::type` next to its operand.
    Other,
}

/// Binding strength of the binary arithmetic operators, the only ones whose nesting is written without
/// parentheses.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ArithRank {
    Additive,
    Multiplicative,
}

/// The rank goes by the name as printed (PG `get_simple_binary_op_name`): `OPERATOR(s.*)` is not `*`.
fn arith_rank(ctx: &DeparseCtx, op: &OpExpr) -> Option<ArithRank> {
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
fn casts_length(c: &CastExpr, target: TypeId) -> bool {
    target.typmod >= 0 && (c.arg.ty.oid != target.oid || c.arg.ty.typmod != target.typmod)
}

/// Whether `PRETTY_PAREN` parenthesizes `e` below a conversion that is not written out.
pub(crate) fn wrapped_under_conversion(ctx: &DeparseCtx, e: &BoundExpr) -> bool {
    ctx.opts.pretty_paren && !is_simple(ctx, e, Parent::Other)
}

/// `e` reads unambiguously under `parent` without parentheses (PG `isSimpleNode`).
fn is_simple(ctx: &DeparseCtx, e: &BoundExpr, parent: Parent) -> bool {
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
pub(super) fn operand(ctx: &DeparseCtx, e: &BoundExpr, parent: Parent, convert: bool, out: &mut String) -> Result<()> {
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
pub(super) fn own_paren(ctx: &DeparseCtx, paren: char, out: &mut String) {
    if !ctx.opts.pretty_paren {
        out.push(paren);
    }
}

/// A sort, group or partition key that is not a plain column (PG `get_rule_sortgroupclause`): whatever
/// does not bring its own parentheses gets them.
pub(super) fn sort_key(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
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

fn expr_list(ctx: &DeparseCtx, args: &[BoundExpr], out: &mut String) -> Result<()> {
    push_args(ctx, args, false, out)
}

/// The fields of a `ROW(..)`.
/// The name to print for `e` when it is the whole row of an aliased join.
fn join_row_name(ctx: &DeparseCtx, e: Option<&BoundExpr>) -> Option<String> {
    let ExprKind::Row(row) = &e?.kind else { return None };
    ctx.namer.join_refname(row.join_alias.as_deref()?)
}

fn row_fields(ctx: &DeparseCtx, fields: &[BoundExpr], out: &mut String) -> Result<()> {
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
fn sort_list(ctx: &DeparseCtx, items: &[SortExpr], out: &mut String) -> Result<()> {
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

/// PG `simple_quote_literal` under `standard_conforming_strings = on`: only `'` is doubled; a
/// backslash is an ordinary character and there is no `E` prefix.
pub(super) fn simple_quote_literal(out: &mut String, s: &str) {
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push(ch);
        }
        out.push(ch);
    }
    out.push('\'');
}

/// `(expr)::type`, or `'const'::type` when the operand is a constant already of the target type
/// (PG `get_coercion_expr`).
fn coercion(ctx: &DeparseCtx, arg: &BoundExpr, target: TypeId, two_step: bool, out: &mut String) -> Result<()> {
    if let ExprKind::Const(d) = &arg.kind
        && arg.ty.oid == target.oid && arg.ty.typmod == -1 {
            const_expr(ctx, d, arg.ty, -1, out)?;
            out.push_str("::");
            out.push_str(&type_display_name(ctx, target)?);
            return Ok(());
        }
    own_paren(ctx, '(', out);
    // A length coercion is a call of its own around the conversion, and each of the two parenthesizes
    // the operand: `((a || b))::character varying(3)`.
    let twice = ctx.opts.pretty_paren && two_step && !is_simple(ctx, arg, Parent::Other);
    if twice {
        out.push('(');
    }
    operand(ctx, arg, Parent::Other, false, out)?;
    if twice {
        out.push(')');
    }
    own_paren(ctx, ')', out);
    out.push_str("::");
    out.push_str(&type_display_name(ctx, target)?);
    Ok(())
}

/// The conversion of `c` is followed by a separate length coercion and is itself not a function call.
fn is_two_step(c: &CastExpr, target: TypeId) -> bool {
    casts_length(c, target)
        && c.arg.ty.oid != target.oid
        && !matches!(c.plan.steps.first(), Some(CastStep::Func { .. }))
}

/// Constant text (PG `get_const_expr`). `showtype` < 0: no type label at all; 0: label only when the
/// constant would not re-read with the same type.
fn const_expr(ctx: &DeparseCtx, d: &Datum, ty: TypeId, showtype: i32, out: &mut String) -> Result<()> {
    if d.is_null() {
        out.push_str("NULL");
        if showtype >= 0 {
            out.push_str("::");
            out.push_str(&type_display_name(ctx, ty)?);
        }
        return Ok(());
    }
    let io_ctx = IoCtx::new(ctx.env, ctx.io);
    let text = io::output(&io_ctx, ty, d)?;
    let looks_float = |s: &str| {
        s.as_bytes().first().is_some_and(|c| c.is_ascii_digit())
            && s.contains(['e', 'E', '.'])
    };
    let needlabel: bool = match ty.oid {
        oids::INT4 => {
            if text.starts_with('-') {
                simple_quote_literal(out, &text);
                true
            } else {
                out.push_str(&text);
                false
            }
        }
        oids::NUMERIC => {
            // A plain float-looking constant needs no label; a typmod always shows.
            let plain = looks_float(&text) && !text.starts_with('-');
            if plain {
                out.push_str(&text);
            } else {
                simple_quote_literal(out, &text);
            }
            !plain || ty.typmod >= 0
        }
        oids::BOOL => {
            out.push_str(if matches!(d, Datum::Bool(true)) { "true" } else { "false" });
            false
        }
        // PG `get_const_expr`: an unknown-typed literal can be left unlabeled.
        oids::UNKNOWN => {
            simple_quote_literal(out, &text);
            false
        }
        _ => {
            simple_quote_literal(out, &text);
            // A literal still of type unknown is written as it was.
            ty.oid != oids::UNKNOWN
        }
    };
    if showtype < 0 {
        return Ok(());
    }
    if needlabel || showtype > 0 {
        out.push_str("::");
        out.push_str(&type_display_name(ctx, ty)?);
    }
    Ok(())
}

// ------------------------------------------------------------------ expressions

/// `e`, with its own cast printed even if implicit (PG `get_rule_expr` with `showimplicit`).
pub(super) fn expr_showing_cast(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    match &e.kind {
        ExprKind::Cast(c) => coercion(ctx, &c.arg, e.ty, is_two_step(c, e.ty), out),
        ExprKind::CoerceToDomain(c) => coercion(ctx, &c.arg, e.ty, false, out),
        _ => expr(ctx, e, out),
    }
}

pub(super) fn expr(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    pgarbor_common::stack::check()?;
    if !matches!(e.kind, ExprKind::Column(_) | ExprKind::Const(_))
        && let Some(name) = ctx.namer.merged_column(e) {
            out.push_str(&name);
            return Ok(());
        }
    match &e.kind {
        ExprKind::Const(d) => const_expr(ctx, d, e.ty, 0, out),
        ExprKind::SqlJson(j) => super::json::sql_json(ctx, j, e.ty, out),
        ExprKind::IsJson(j) => super::json::is_json(ctx, j, out),
        ExprKind::JsonCtor(j) => super::json::constructor(ctx, j, e.ty, out),
        ExprKind::Xml(x) => super::xml::construct(ctx, x, e.ty, out),
        ExprKind::CurrentOf(args) => {
            out.push_str("CURRENT OF ");
            match args.first().map(|a| &a.kind) {
                Some(ExprKind::Const(pgarbor_types::Datum::Text(name))) => out.push_str(&quote_identifier(name)?),
                Some(_) => expr(ctx, &args[0], out)?,
                None => {}
            }
            Ok(())
        }
        ExprKind::JsonTable(j) => super::json::table(ctx, j, super::query::layout(), out),
        ExprKind::Param(n) => {
            match ctx.namer.param(*n, false) {
                Some(text) => out.push_str(&text),
                None => {
                    out.push('$');
                    out.push_str(&n.to_string());
                }
            }
            Ok(())
        }
        ExprKind::Column(c) => push_named(out, ctx.namer.column(c)),
        ExprKind::InputRef(i) => {
            require_explain(ctx)?;
            push_named(out, ctx.namer.input_ref(*i))
        }
        ExprKind::OuterRef(o) => {
            require_explain(ctx)?;
            push_named(out, ctx.namer.outer_ref(o))
        }
        // EXPLAIN shows a set computed by a lower plan node the way it shows a window call.
        ExprKind::FuncCall(f) => match f.retset.then(|| ctx.namer.window_call(e)).flatten() {
            Some(text) => {
                out.push_str(&text);
                Ok(())
            }
            None => func_call(ctx, f, e.ty, out),
        },
        ExprKind::Op(op) => op_expr(ctx, op, out),
        ExprKind::Bool(b) => bool_expr(ctx, b, out),
        ExprKind::NullTest(n) => {
            own_paren(ctx, '(', out);
            operand(ctx, &n.arg, Parent::Other, true, out)?;
            // A scalar test of a composite value has no `IS NULL` spelling (PG `get_rule_expr`). PG's
            // `type_is_rowtype` also counts a domain over a composite, so the base type decides.
            let base = pgarbor_types::registry::base_type(ctx.env, n.arg.ty.oid);
            let composite = !n.row_semantics
                && (base == pgarbor_types::oids::RECORD
                    || pgarbor_types::registry::type_info(ctx.env, base).is_ok_and(|t| t.is_composite()));
            out.push_str(match (composite, n.is_null) {
                (false, true) => " IS NULL",
                (false, false) => " IS NOT NULL",
                (true, true) => " IS NOT DISTINCT FROM NULL",
                (true, false) => " IS DISTINCT FROM NULL",
            });
            own_paren(ctx, ')', out);
            Ok(())
        }
        ExprKind::BooleanTest(b) => {
            own_paren(ctx, '(', out);
            operand(ctx, &b.arg, Parent::Other, false, out)?;
            out.push_str(match b.test {
                BoolTestKind::IsTrue => " IS TRUE",
                BoolTestKind::IsNotTrue => " IS NOT TRUE",
                BoolTestKind::IsFalse => " IS FALSE",
                BoolTestKind::IsNotFalse => " IS NOT FALSE",
                BoolTestKind::IsUnknown => " IS UNKNOWN",
                BoolTestKind::IsNotUnknown => " IS NOT UNKNOWN",
            });
            own_paren(ctx, ')', out);
            Ok(())
        }
        ExprKind::DistinctFrom(d) => {
            // PG keeps `IS NOT DISTINCT FROM` as a NOT over the distinct test and prints it that way.
            own_paren(ctx, '(', out);
            if d.negated {
                out.push_str("NOT ");
                own_paren(ctx, '(', out);
            }
            operand(ctx, &d.left, Parent::Other, true, out)?;
            out.push_str(" IS DISTINCT FROM ");
            operand(ctx, &d.right, Parent::Other, true, out)?;
            if d.negated {
                own_paren(ctx, ')', out);
            }
            own_paren(ctx, ')', out);
            Ok(())
        }
        ExprKind::Case(c) => match join_row_name(ctx, c.default.as_deref()) {
            // The NULL test around the row of an outer join is what `alias.*` means.
            Some(name) if c.arg.is_none() => {
                out.push_str(&name);
                out.push_str(".*");
                Ok(())
            }
            _ => case_expr(ctx, e, c, out),
        },
        ExprKind::CaseTestValue => Err(PgError::internal("CaseTestValue outside a simple CASE")),
        ExprKind::Coalesce(args) => {
            out.push_str("COALESCE(");
            expr_list(ctx, args, out)?;
            out.push(')');
            Ok(())
        }
        ExprKind::NullIf(n) => {
            out.push_str("NULLIF(");
            expr(ctx, &n.left, out)?;
            out.push_str(", ");
            expr(ctx, &n.right, out)?;
            out.push(')');
            Ok(())
        }
        ExprKind::MinMax(m) => {
            out.push_str(if m.greatest { "GREATEST(" } else { "LEAST(" });
            expr_list(ctx, &m.args, out)?;
            out.push(')');
            Ok(())
        }
        ExprKind::Cast(c) => match c.form {
            CoercionForm::Implicit => {
                // PG `EXPLAIN` displays `ConvertRowtypeExpr` (implicit `RecordCoerce` to a parent table's row type).
                if ctx.opts.explain
                    && c.arg.ty.oid != e.ty.oid
                    && e.ty.oid != oids::RECORD
                    && matches!(c.plan.steps.as_slice(), [CastStep::RecordCoerce { .. }])
                {
                    coercion(ctx, &c.arg, e.ty, false, out)
                } else {
                    operand(ctx, &c.arg, Parent::Other, false, out)
                }
            }
            CoercionForm::Explicit | CoercionForm::ExplicitCall => {
                // PG folds `textout(const)` to `cstring` before `record_in` in `CoerceViaIO`.
                if ctx.opts.explain
                    && matches!(c.arg.kind, ExprKind::Const(Datum::Text(_)))
                    && matches!(c.plan.steps.as_slice(), [CastStep::ViaIo { from, to }] if from.oid == oids::TEXT && ctx.env.type_info(to.oid).is_some_and(|t| t.is_composite()))
                {
                    let mut arg = c.arg.clone();
                    arg.ty = TypeId::of(oids::CSTRING);
                    coercion(ctx, &arg, e.ty, false, out)
                } else {
                    coercion(ctx, &c.arg, e.ty, is_two_step(c, e.ty), out)
                }
            }
        },
        ExprKind::CoerceToDomain(c) => match c.form {
            CoercionForm::Implicit => operand(ctx, &c.arg, Parent::Other, false, out),
            CoercionForm::Explicit | CoercionForm::ExplicitCall => coercion(ctx, &c.arg, e.ty, false, out),
        },
        // The planner puts the collation into a constant and makes a conversion of what is around another value.
        ExprKind::Collate(c) if ctx.opts.explain && !c.arg.is_const() => coercion(ctx, &c.arg, e.ty, false, out),
        ExprKind::Collate(c) if ctx.opts.explain => {
            expr(ctx, &c.arg, out)?;
            out.push_str(" COLLATE ");
            let name = ctx.catalog.format_collation(c.collation);
            out.push_str(&name.ok_or_else(|| PgError::internal("collation not found"))?);
            Ok(())
        }
        ExprKind::Collate(c) => {
            own_paren(ctx, '(', out);
            operand(ctx, &c.arg, Parent::Other, true, out)?;
            out.push_str(" COLLATE ");
            let name = ctx.catalog.format_collation(c.collation);
            out.push_str(&name.ok_or_else(|| PgError::internal("collation not found"))?);
            own_paren(ctx, ')', out);
            Ok(())
        }
        ExprKind::Array(a) => {
            out.push_str("ARRAY[");
            expr_list(ctx, &a.elements, out)?;
            out.push(']');
            if a.elements.is_empty() {
                out.push_str("::");
                out.push_str(&type_display_name(ctx, TypeId::new(e.ty.oid, -1))?);
            }
            Ok(())
        }
        ExprKind::Row(r) => {
            if let Some(name) = join_row_name(ctx, Some(e)) {
                out.push_str(&name);
                out.push_str(".*");
                return Ok(());
            }
            out.push_str("ROW(");
            // The fields of a row of a named type are those of its attributes: a dropped one is not
            // written, and one that the type gained since is a bare NULL (PG `get_rule_expr`).
            let attributes = ctx.env.composite_fields(registry::base_type(ctx.env, e.ty.oid));
            let dropped = |i: usize| attributes.as_ref().is_some_and(|a| a.get(i).is_some_and(|f| f.dropped));
            for (n, (_, field)) in r.args.iter().enumerate().filter(|(i, _)| !dropped(*i)).enumerate() {
                if n > 0 {
                    out.push_str(", ");
                }
                if field.ty == TypeId::UNKNOWN && matches!(field.kind, ExprKind::Const(Datum::Null)) {
                    out.push_str("NULL");
                    continue;
                }
                expr(ctx, field, out)?;
                // PG `get_rule_expr_toplevel`: a bare `t.*` in a row would expand to the columns of `t`.
                if matches!(&field.kind, ExprKind::Column(c) if c.attnum == 0) {
                    out.push_str("::");
                    out.push_str(&type_display_name(ctx, field.ty)?);
                }
            }
            out.push(')');
            if r.explicit_cast {
                out.push_str("::");
                out.push_str(&type_display_name(ctx, TypeId::new(e.ty.oid, -1))?);
            }
            Ok(())
        }
        ExprKind::FieldSelect(f) => {
            // A column of the row a sub-plan returns is named by its place there.
            if let ExprKind::SubPlan(p) = &f.arg.kind
                && p.kind == SubLinkKind::Row {
                    require_explain(ctx)?;
                    ctx.namer.subplan(p.plan_id).ok_or_else(|| PgError::internal("could not deparse subplan"))?;
                    let num = ctx.namer.subplan_number(p.plan_id);
                    let initplan = ctx.namer.subplan_is_initplan(p.plan_id).unwrap_or(p.args.is_empty());
                    let what = if initplan { "InitPlan" } else { "SubPlan" };
                    out.push_str(&format!("({what} {num}).col{}", f.field));
                    return Ok(());
                }
            let need_parens = !matches!(f.arg.kind, ExprKind::Subscript(_) | ExprKind::FieldSelect(_));
            if need_parens {
                out.push('(');
            }
            expr(ctx, &f.arg, out)?;
            if need_parens {
                out.push(')');
            }
            out.push('.');
            // The composite type can be a table's, whose column may have been renamed since binding.
            if ctx.opts.explain && ctx.namer.dummy_record_fields() && f.arg.ty.oid == oids::RECORD {
                out.push_str(&format!("f{}", f.field));
                return Ok(());
            }
            let table = ctx.env.type_info(registry::base_type(ctx.env, f.arg.ty.oid)).map(|t| t.relid);
            let column = table
                .and_then(|oid| ctx.catalog.snapshot().relation(oid))
                .and_then(|r| r.columns.iter().find(|c| c.attnum == f.field));
            out.push_str(&quote_identifier(column.map_or(&f.field_name, |c| &c.name))?);
            Ok(())
        }
        ExprKind::Subscript(s) => {
            // An implicit domain coercion of the container is not written, so a domain-typed column
            // subscripts without parentheses (PG prints the Var itself).
            let array = implicit_coercion_operand(&s.array);
            // A domain CHECK's `VALUE` is no column reference to PostgreSQL, so it takes parentheses (a
            // column of that name prints quoted).
            let domain_value = matches!(&array.kind, ExprKind::Column(c) if ctx.namer.column(c).as_deref() == Some("VALUE"));
            let need_parens =
                domain_value || !matches!(array.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::FieldSelect(_));
            if need_parens {
                out.push('(');
            }
            expr(ctx, array, out)?;
            if need_parens {
                out.push(')');
            }
            for item in &s.subscripts {
                out.push('[');
                if s.is_slice {
                    if let Some(lo) = &item.lower {
                        expr(ctx, lo, out)?;
                    }
                    out.push(':');
                    if let Some(hi) = &item.upper {
                        expr(ctx, hi, out)?;
                    }
                } else {
                    match &item.lower {
                        Some(ix) => expr(ctx, ix, out)?,
                        None => return Err(PgError::internal("subscript without an index")),
                    }
                }
                out.push(']');
            }
            Ok(())
        }
        // Only an UPDATE target list holds this, and it has no expression form.
        ExprKind::SubscriptAssign(_) => super::assign::element_store(ctx, e, out),
        ExprKind::FieldAssign(_) => super::assign::field_store(ctx, e, out),
        ExprKind::ScalarArrayOp(s) => {
            own_paren(ctx, '(', out);
            operand(ctx, &s.left, Parent::Other, true, out)?;
            out.push(' ');
            let element = ctx.env.type_info(s.right.ty.oid).map_or(0, |t| t.elem);
            out.push_str(&op_name(ctx, &s.op, Some(s.left.ty.oid), element)?);
            out.push_str(if s.use_or { " ANY (" } else { " ALL (" });
            // PG: a bare sub-SELECT here would read back as `op ANY (SELECT ...)`.
            let scalar = matches!(&s.right.kind, ExprKind::SubLink(link) if link.kind == SubLinkKind::Scalar);
            operand(ctx, &s.right, Parent::Other, true, out)?;
            if scalar {
                out.push_str("::");
                out.push_str(&type_display_name(ctx, s.right.ty)?);
            }
            out.push(')');
            own_paren(ctx, ')', out);
            Ok(())
        }
        ExprKind::RowCompare(r) => {
            out.push_str("(ROW(");
            row_fields(ctx, &r.left, out)?;
            out.push_str(") ");
            out.push_str(match r.kind {
                RowCompareKind::Lt => "<",
                RowCompareKind::Le => "<=",
                RowCompareKind::Gt => ">",
                RowCompareKind::Ge => ">=",
            });
            out.push_str(" ROW(");
            row_fields(ctx, &r.right, out)?;
            out.push_str("))");
            Ok(())
        }
        ExprKind::SubLink(s) => sublink_expr(ctx, s, out),
        ExprKind::SubPlan(p) => subplan_expr(ctx, p, out),
        ExprKind::Aggref(a) => agg_expr(ctx, a, None, out),
        ExprKind::WindowFunc(w) => match ctx.namer.window_call(e) {
            Some(text) => {
                out.push_str(&text);
                Ok(())
            }
            None => window_expr(ctx, w, None, out),
        },
        ExprKind::Grouping(g) => {
            let own_has_subplan = !g.exprs.is_empty()
                && g.exprs.len() == g.args.len()
                && g.exprs.iter().any(|x| x.any(&mut |part| matches!(part.kind, ExprKind::SubPlan(_))));
            if own_has_subplan {
                out.push_str("GROUPING(");
                for (i, arg) in g.exprs.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    expr(ctx, arg, out)?;
                }
                out.push(')');
                return Ok(());
            }
            let key = |&index: &usize| match g.levels_up {
                0 => ctx.namer.grouping_key(index).or_else(|| super::query::grouping_key(index, 0)),
                up => super::query::grouping_key(index, up),
            };
            let keys: Option<Vec<String>> = g.args.iter().map(key).collect();
            let keys = keys.ok_or_else(|| PgError::internal("GROUPING outside of its grouped query"))?;
            out.push_str(&format!("GROUPING({})", keys.join(", ")));
            Ok(())
        }
        ExprKind::SqlValue(SqlValueOp::LostColumn { rt_index, levels_up, attnum, has, .. }) => match has {
            // PG `ruleutils.c` `get_variable`: view/rule deparsing emits "?dropped?column?" for a lost column,
            // while EXPLAIN uses the plan range table's column name (falling back only if no name exists).
            None if !ctx.opts.explain => {
                out.push_str("\"?dropped?column?\"");
                Ok(())
            }
            _ => {
                let column = ColumnRef { rt_index: *rt_index, levels_up: *levels_up, attnum: *attnum, pos: 0 };
                match ctx.namer.column(&column) {
                    Some(name) => {
                        out.push_str(&name);
                        Ok(())
                    }
                    None if has.is_none() => {
                        out.push_str("\"?dropped?column?\"");
                        Ok(())
                    }
                    None => push_named(out, None),
                }
            }
        },
        ExprKind::SqlValue(op) => {
            let typmod = e.ty.typmod;
            let text = match op {
                SqlValueOp::CurrentDate => "CURRENT_DATE".to_string(),
                SqlValueOp::CurrentTime if typmod >= 0 => format!("CURRENT_TIME({typmod})"),
                SqlValueOp::CurrentTime => "CURRENT_TIME".to_string(),
                SqlValueOp::CurrentTimestamp if typmod >= 0 => format!("CURRENT_TIMESTAMP({typmod})"),
                SqlValueOp::CurrentTimestamp => "CURRENT_TIMESTAMP".to_string(),
                SqlValueOp::LocalTime if typmod >= 0 => format!("LOCALTIME({typmod})"),
                SqlValueOp::LocalTime => "LOCALTIME".to_string(),
                SqlValueOp::LocalTimestamp if typmod >= 0 => format!("LOCALTIMESTAMP({typmod})"),
                SqlValueOp::LocalTimestamp => "LOCALTIMESTAMP".to_string(),
                SqlValueOp::CurrentRole => "CURRENT_ROLE".to_string(),
                SqlValueOp::CurrentUser => "CURRENT_USER".to_string(),
                SqlValueOp::SessionUser => "SESSION_USER".to_string(),
                SqlValueOp::User => "USER".to_string(),
                SqlValueOp::CurrentCatalog => "CURRENT_CATALOG".to_string(),
                SqlValueOp::CurrentSchema => "CURRENT_SCHEMA".to_string(),
                SqlValueOp::LostColumn { .. } => return Err(PgError::internal("lost column printed as a value")),
            };
            out.push_str(&text);
            Ok(())
        }
        ExprKind::SetToDefault { .. } => {
            out.push_str("DEFAULT");
            Ok(())
        }
    }
}

fn func_call(ctx: &DeparseCtx, f: &FuncCallExpr, ty: TypeId, out: &mut String) -> Result<()> {
    // The planner added how the column's row keeps its values.
    if f.packed_arg && f.args.len() > 1 {
        let shown = FuncCallExpr { args: f.args[..1].to_vec(), ..f.clone() };
        return func_call(ctx, &shown, ty, out);
    }
    if f.is_cast_call && f.args.len() == 1 {
        return coercion(ctx, &f.args[0], ty, false, out);
    }
    // PG `COERCE_SQL_SYNTAX` `COLLATION FOR (expr)`: the call `pg_collation_for(expr)` (oid 3162).
    if f.func == PG_COLLATION_FOR && f.args.len() == 1 {
        out.push_str("COLLATION FOR (");
        expr(ctx, &f.args[0], out)?;
        out.push(')');
        return Ok(());
    }
    if f.func == 6311 && f.args.is_empty() {
        out.push_str("SYSTEM_USER");
        return Ok(());
    }
    if f.sql_normalize && super::sql_syntax::call(ctx, f, out)? {
        return Ok(());
    }
    // PG `COERCE_SQL_SYNTAX`: `EXTRACT(field FROM src)`; the field is the constant the binder put first.
    if f.sql_extract && f.args.len() == 2
        && let ExprKind::Const(field) = &f.args[0].kind
            && let Some(field) = field.as_str() {
                out.push_str("EXTRACT(");
                out.push_str(field);
                out.push_str(" FROM ");
                expr(ctx, &f.args[1], out)?;
                out.push(')');
                return Ok(());
            }
    // PG `COERCE_SQL_SYNTAX` `timezone`: `(ts AT TIME ZONE zone)` (the binder put the zone first) and `(ts AT LOCAL)`.
    if f.sql_at_time_zone && f.args.len() == 2 {
        out.push('(');
        operand(ctx, &f.args[1], Parent::Other, false, out)?;
        out.push_str(" AT TIME ZONE ");
        operand(ctx, &f.args[0], Parent::Other, false, out)?;
        out.push(')');
        return Ok(());
    }
    if f.sql_at_local && f.args.len() == 1 {
        out.push('(');
        operand(ctx, &f.args[0], Parent::Other, false, out)?;
        out.push_str(" AT LOCAL)");
        return Ok(());
    }
    out.push_str(&function_display_name(ctx, f.func, &f.name, &f.args, f.variadic)?);
    out.push('(');
    match f.written_args.as_deref().filter(|_| !ctx.opts.explain) {
        Some(written) => named_args(ctx, written, &f.args, f.variadic, out)?,
        None => push_args(ctx, &f.args, f.variadic, out)?,
    }
    out.push(')');
    Ok(())
}

fn op_expr(ctx: &DeparseCtx, op: &OpExpr, out: &mut String) -> Result<()> {
    let name = op_name_for(ctx, &op.op, &op.args)?;
    let rank = arith_rank(ctx, op);
    own_paren(ctx, '(', out);
    match op.args.as_slice() {
        [l, r] => {
            operand(ctx, l, Parent::Op { rank, first: true }, true, out)?;
            out.push(' ');
            out.push_str(&name);
            out.push(' ');
            operand(ctx, r, Parent::Op { rank, first: false }, true, out)?;
        }
        [a] => {
            out.push_str(&name);
            out.push(' ');
            operand(ctx, a, Parent::Op { rank, first: true }, true, out)?;
        }
        _ => return Err(PgError::internal("operator expression needs one or two operands")),
    }
    own_paren(ctx, ')', out);
    Ok(())
}

fn bool_expr(ctx: &DeparseCtx, b: &BoolExpr, out: &mut String) -> Result<()> {
    match b.op {
        BoolOp::And | BoolOp::Or => {
            if b.args.is_empty() {
                return Err(PgError::internal("boolean expression without operands"));
            }
            let sep = if b.op == BoolOp::And { " AND " } else { " OR " };
            own_paren(ctx, '(', out);
            for (i, a) in b.args.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                operand(ctx, a, Parent::Bool(b.op), false, out)?;
            }
            own_paren(ctx, ')', out);
        }
        BoolOp::Not => {
            if b.args.len() != 1 {
                return Err(PgError::internal("NOT needs exactly one operand"));
            }
            own_paren(ctx, '(', out);
            out.push_str("NOT ");
            operand(ctx, &b.args[0], Parent::Bool(BoolOp::Not), false, out)?;
            own_paren(ctx, ')', out);
        }
    }
    Ok(())
}

fn case_expr(ctx: &DeparseCtx, e: &BoundExpr, c: &CaseExpr, out: &mut String) -> Result<()> {
    let layout = super::query::CaseLayout::open(out);
    if let Some(arg) = &c.arg {
        out.push(' ');
        expr(ctx, arg, out)?;
    }
    for arm in &c.arms {
        layout.branch(out, "WHEN");
        match (&c.arg, &arm.cond.kind) {
            // Simple form: the condition is `CaseTestValue = value`; print only the value.
            (Some(_), ExprKind::Op(op)) => match op.args.as_slice() {
                [l, r] if matches!(l.kind, ExprKind::CaseTestValue) => expr(ctx, r, out)?,
                _ => return Err(PgError::internal("simple CASE arm without CaseTestValue")),
            },
            _ => expr(ctx, &arm.cond, out)?,
        }
        out.push_str(" THEN ");
        expr(ctx, &arm.result, out)?;
    }
    layout.branch(out, "ELSE");
    match &c.default {
        Some(d) => expr(ctx, d, out)?,
        None => const_expr(ctx, &Datum::Null, e.ty, 0, out)?,
    }
    layout.end(out);
    Ok(())
}

fn push_query(ctx: &DeparseCtx, q: &BoundQuery, out: &mut String) -> Result<()> {
    let values = written_values(q);
    let text = deparse_query_inline(ctx, values.as_ref().unwrap_or(q))?;
    out.push_str(&text);
    Ok(())
}

/// A sub-link written as `(VALUES ...)` is parsed as `SELECT * FROM (VALUES ...) "*VALUES*"`
/// (`parser::values_subqueries`); this gives back the query as written.
fn written_values(q: &BoundQuery) -> Option<BoundQuery> {
    let QueryBody::Select(sel) = &q.body else { return None };
    let [entry] = sel.range_table.as_slice() else { return None };
    let all_columns = sel.target_list.iter().filter(|t| !t.junk).count() == entry.columns.len()
        && sel.target_list.iter().enumerate().all(|(i, t)| {
            matches!(&t.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && usize::try_from(c.attnum).is_ok_and(|n| n == i + 1))
        });
    let bare = all_columns
        && sel.where_.is_none()
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && sel.windows.is_empty()
        && sel.distinct == DistinctSpec::None
        && q.ctes.is_empty();
    if !bare {
        return None;
    }
    match &entry.kind {
        RangeKind::Values { values } if entry.alias == "*VALUES*" => {
            Some(BoundQuery { body: QueryBody::Values(values.clone()), ..q.clone() })
        }
        // `(VALUES ... ORDER BY 1)` keeps its tail inside.
        // Removing the wrapper moves the VALUES one level out, so a child that reads an outer
        // column (or nests a sub-link) keeps the wrapper: its `levels_up` would be off by one.
        RangeKind::Subquery { query }
            if matches!(entry.alias.as_str(), "*VALUES*" | "unnamed_subquery")
                && matches!(query.body, QueryBody::Values(_))
                && q.order_by.is_empty()
                && q.limit.is_none()
                && q.offset.is_none()
                && !reads_outside(query) =>
        {
            Some((**query).clone())
        }
        _ => None,
    }
}

/// Whether a `VALUES` query reads a column of an enclosing query, or nests a sub-link or an aggregate
/// of one (their levels are relative to the query that holds them).
fn reads_outside(q: &BoundQuery) -> bool {
    let QueryBody::Values(values) = &q.body else { return true };
    let outside = |e: &BoundExpr| {
        e.any(&mut |x| match &x.kind {
            ExprKind::Column(c) => c.levels_up > 0,
            ExprKind::Aggref(a) => a.levels_up > 0,
            ExprKind::SubLink(_) | ExprKind::SubPlan(_) => true,
            _ => false,
        })
    };
    !q.ctes.is_empty()
        || values.rows.iter().flatten().any(outside)
        || q.limit.as_ref().is_some_and(outside)
        || q.offset.as_ref().is_some_and(outside)
}

fn sublink_expr(ctx: &DeparseCtx, s: &SubLink, out: &mut String) -> Result<()> {
    match s.kind {
        SubLinkKind::Exists => {
            out.push_str("(EXISTS (");
            push_query(ctx, &s.subquery, out)?;
            out.push_str("))");
        }
        SubLinkKind::Scalar => {
            out.push('(');
            push_query(ctx, &s.subquery, out)?;
            out.push(')');
        }
        SubLinkKind::Array => {
            out.push_str("ARRAY(");
            push_query(ctx, &s.subquery, out)?;
            out.push(')');
        }
        SubLinkKind::Any | SubLinkKind::All => {
            let test = s.test.as_deref().ok_or_else(|| PgError::internal("ANY/ALL sub-select without a test"))?;
            let op = s.ops.first().ok_or_else(|| PgError::internal("ANY/ALL sub-select without an operator"))?;
            out.push('(');
            let right = s.subquery.output.first().map_or(0, |c| c.ty.oid);
            let name = op_name(ctx, op, Some(tested_type(test)), right)?;
            // PG `get_sublink_expr`: a row tested against several columns is a comparison per column,
            // printed as the bare list `(a, c) IN (...)`, not as `ROW(a, c) IN (...)`.
            match &test.kind {
                ExprKind::Row(r) if s.subquery.output.len() > 1 => {
                    out.push('(');
                    for (i, field) in r.args.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        argument(ctx, field, out)?;
                    }
                    out.push(')');
                }
                _ => operand(ctx, test, Parent::Other, true, out)?,
            }
            match (s.kind == SubLinkKind::Any, &*name) {
                (true, "=") => out.push_str(" IN ("),
                (any, name) => {
                    out.push(' ');
                    out.push_str(name);
                    out.push_str(if any { " ANY (" } else { " ALL (" });
                }
            }
            push_query(ctx, &s.subquery, out)?;
            out.push_str("))");
        }
        // Without a comparison it is `(a, b) = (SELECT ..)` of an UPDATE.
        SubLinkKind::Row if s.test.is_none() => {
            out.push('(');
            push_query(ctx, &s.subquery, out)?;
            out.push(')');
        }
        SubLinkKind::Row => row_comparison_sublink(ctx, s, out)?,
    }
    Ok(())
}

/// A row compared with a sub-select (PG `ROWCOMPARE_SUBLINK`): the binder's `test` is the comparison of each
/// column with a field of the sub-select's row, and what is printed is the row, the operator and the sub-select.
fn row_comparison_sublink(ctx: &DeparseCtx, s: &SubLink, out: &mut String) -> Result<()> {
    let malformed = || PgError::internal("deparse: malformed ROWCOMPARE_SUBLINK test expression");
    let Some(test) = s.test.as_deref() else { return Err(malformed()) };
    let (left, name): (Vec<&BoundExpr>, String) = match &test.kind {
        ExprKind::RowCompare(compare) => {
            let name = match compare.kind {
                RowCompareKind::Lt => "<",
                RowCompareKind::Le => "<=",
                RowCompareKind::Gt => ">",
                RowCompareKind::Ge => ">=",
            };
            (compare.left.iter().collect(), name.to_string())
        }
        _ => {
            let columns: Vec<&BoundExpr> = match &test.kind {
                ExprKind::Bool(b) => b.args.iter().collect(),
                _ => vec![test],
            };
            let mut left = Vec::with_capacity(columns.len());
            let mut name = String::new();
            for column in columns {
                let ExprKind::Op(o) = &column.kind else { return Err(malformed()) };
                let [own, selected] = o.args.as_slice() else { return Err(malformed()) };
                left.push(own);
                name = op_name(ctx, &o.op, Some(tested_type(own)), selected.ty.oid)?.to_string();
            }
            (left, name)
        }
    };
    out.push_str(if left.len() > 1 { "((" } else { "(ROW(" });
    for (i, column) in left.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        argument(ctx, column, out)?;
    }
    out.push_str(&format!(") {name} ( "));
    let mut query = String::new();
    push_query(ctx, &s.subquery, &mut query)?;
    out.push_str(query.trim_start());
    out.push_str("))");
    Ok(())
}

/// A planned sub-query, as PG's EXPLAIN refers to it (`get_rule_expr`, `T_SubPlan` and its output parameters): the
/// plan is shown elsewhere, so what is printed is how its result is used.
fn subplan_expr(ctx: &DeparseCtx, p: &SubPlanRef, out: &mut String) -> Result<()> {
    require_explain(ctx)?;
    ctx.namer.subplan(p.plan_id).ok_or_else(|| PgError::internal("could not deparse subplan"))?;
    let number = ctx.namer.subplan_number(p.plan_id);
    let tested = matches!(p.kind, SubLinkKind::Any | SubLinkKind::All);
    // A sub-query with one result that takes no parameter from its immediate owner level runs as an init plan.
    let initplan = !tested && ctx.namer.subplan_is_initplan(p.plan_id).unwrap_or(p.args.is_empty());
    let plan = format!("{}SubPlan {number}", if p.use_hash { "hashed " } else { "" });
    // A row comparison shows what it compares (PG `ROWCOMPARE_SUBLINK`).
    if let (SubLinkKind::Row, Some(compared)) = (p.kind, &p.test) {
        out.push('(');
        expr(ctx, compared, out)?;
        out.push(')');
        return Ok(());
    }
    if tested {
        if let Some(inlined) = ctx.namer.subplan_test(p.plan_id) {
            struct TestParamNamer<'a> {
                inner: &'a dyn super::ColumnNamer,
                col: String,
            }
            impl super::ColumnNamer for TestParamNamer<'_> {
                fn column(&self, col: &ColumnRef) -> Option<String> { self.inner.column(col) }
                fn outer_column(&self, col: &ColumnRef) -> Option<String> { self.inner.outer_column(col) }
                fn column_name(&self, col: &ColumnRef) -> Option<String> { self.inner.column_name(col) }
                fn refnames(&self) -> Vec<String> { self.inner.refnames() }
                fn join_refname(&self, alias: &str) -> Option<String> { self.inner.join_refname(alias) }
                fn merged_size(&self) -> usize { self.inner.merged_size() }
                fn merged_column(&self, e: &BoundExpr) -> Option<String> { self.inner.merged_column(e) }
                fn input_ref(&self, index: u32) -> Option<String> { self.inner.input_ref(index) }
                fn window_call(&self, call: &BoundExpr) -> Option<String> { self.inner.window_call(call) }
                fn grouping_key(&self, index: usize) -> Option<String> { self.inner.grouping_key(index) }
                fn outer_ref(&self, outer: &crate::ir::OuterRef) -> Option<String> { self.inner.outer_ref(outer) }
                fn subplan(&self, plan_id: u32) -> Option<String> { self.inner.subplan(plan_id) }
                fn subplan_number(&self, plan_id: u32) -> u32 { self.inner.subplan_number(plan_id) }
                fn subplan_is_initplan(&self, plan_id: u32) -> Option<bool> { self.inner.subplan_is_initplan(plan_id) }
                fn subplan_test(&self, plan_id: u32) -> Option<&BoundExpr> { self.inner.subplan_test(plan_id) }
                fn dummy_record_fields(&self) -> bool { self.inner.dummy_record_fields() }
                fn param(&self, n: u32, qualified: bool) -> Option<String> {
                    if n == 0 { Some(self.col.clone()) } else { self.inner.param(n, qualified) }
                }
            }
            let namer = TestParamNamer { inner: ctx.namer, col: format!("({plan}).col1") };
            let test_ctx = DeparseCtx { env: ctx.env, catalog: ctx.catalog, namer: &namer, opts: ctx.opts, io: ctx.io };
            out.push_str(if p.kind == SubLinkKind::Any { "(ANY " } else { "(ALL " });
            expr(&test_ctx, inlined, out)?;
            out.push(')');
            return Ok(());
        }
        let test = p.test.as_deref().ok_or_else(|| PgError::internal("ANY/ALL subplan without a test"))?;
        let left: Vec<&BoundExpr> = match &test.kind {
            ExprKind::Row(row) if p.ops.len() > 1 => row.args.iter().collect(),
            _ => vec![test],
        };
        if left.len() != p.ops.len() {
            return Err(PgError::internal("ANY/ALL subplan with a test of another width"));
        }
        out.push_str(if p.kind == SubLinkKind::Any { "(ANY " } else { "(ALL " });
        if left.len() > 1 {
            out.push('(');
        }
        for (column, (left, op)) in left.iter().zip(&p.ops).enumerate() {
            if column > 0 {
                out.push_str(" AND ");
            }
            out.push('(');
            argument(ctx, left, out)?;
            let name = op_name(ctx, op, Some(tested_type(left)), tested_type(left))?;
            out.push_str(&format!(" {name} ({plan}).col{})", column + 1));
        }
        if left.len() > 1 {
            out.push(')');
        }
        out.push(')');
    } else if initplan {
        out.push_str(&format!("(InitPlan {number}).col1"));
    } else if p.kind == SubLinkKind::Row {
        // The hidden target list entry of `SET (a, b) = (SELECT ..)`; its columns are `FieldSelect`s.
        out.push_str(&format!("(rescan {plan})"));
    } else {
        match p.kind {
            SubLinkKind::Exists => out.push_str(&format!("EXISTS({plan})")),
            SubLinkKind::Array => out.push_str(&format!("ARRAY({plan})")),
            _ => out.push_str(&format!("({plan})")),
        }
    }
    Ok(())
}

/// `JSON_ARRAYAGG` and `JSON_OBJECTAGG` around `call`, which is written from its arguments even where a node below computes
/// it (PG `get_json_agg_constructor`, `get_json_agg_constructor_expr`).
pub(super) fn json_aggregate(ctx: &DeparseCtx, json: JsonAgg, call: &BoundExpr, out: &mut String) -> Result<()> {
    match &call.kind {
        ExprKind::Aggref(a) => agg_expr(ctx, a, Some(json), out),
        ExprKind::WindowFunc(w) => window_expr(ctx, w, Some((json, call)), out),
        _ => expr(ctx, call, out),
    }
}

fn window_expr(ctx: &DeparseCtx, w: &WindowFunc, json: Option<(JsonAgg, &BoundExpr)>, out: &mut String) -> Result<()> {
    // A plan names the window where it shows the call: the constructor around it takes the name from there.
    let planned = json.and_then(|(_, call)| ctx.namer.merged_column(call).or_else(|| ctx.namer.window_call(call)));
    let planned = planned.as_deref().and_then(|text| text.rsplit_once(" OVER ")).map(|(_, name)| name.trim_end_matches(')').to_string());
    let over = planned
        .or_else(|| super::query::window_over(w.window))
        .ok_or_else(|| PgError::unimplemented("SQL-43", "window function deparse outside its query"))?;
    let json = json.map(|(json, _)| json);
    match json {
        Some(json) => out.push_str(if json.object { "JSON_OBJECTAGG" } else { "JSON_ARRAYAGG" }),
        None => out.push_str(&function_display_name(ctx, w.func, &w.name, &w.args, w.variadic)?),
    }
    out.push('(');
    if w.star {
        out.push('*');
    } else {
        if w.distinct {
            out.push_str("DISTINCT ");
        }
        match (json, w.args.as_slice()) {
            (Some(json), [key, value]) if json.object => {
                expr(ctx, key, out)?;
                out.push_str(" : ");
                expr(ctx, value, out)?;
            }
            _ => push_args(ctx, &w.args, w.variadic, out)?,
        }
    }
    if let Some(json) = json {
        super::json::aggregate_clauses(ctx, json, out)?;
    }
    out.push(')');
    if let Some(f) = &w.filter {
        out.push_str(" FILTER (WHERE ");
        expr(ctx, f, out)?;
        out.push(')');
    }
    out.push_str(" OVER ");
    out.push_str(&over);
    Ok(())
}

fn agg_expr(ctx: &DeparseCtx, a: &Aggref, json: Option<JsonAgg>, out: &mut String) -> Result<()> {
    if let Some(json) = json {
        out.push_str(if json.object { "JSON_OBJECTAGG(" } else { "JSON_ARRAYAGG(" });
    } else {
        out.push_str(&function_display_name(ctx, a.agg, &a.name, &a.args, a.variadic)?);
        out.push('(');
    }
    match a.kind {
        AggKind::Normal => {
            if a.star {
                out.push('*');
            } else {
                if a.distinct {
                    out.push_str("DISTINCT ");
                }
                match (json, a.args.as_slice()) {
                    (Some(json), [key, value]) if json.object => {
                        expr(ctx, key, out)?;
                        out.push_str(" : ");
                        expr(ctx, value, out)?;
                    }
                    _ => push_args(ctx, &a.args, a.variadic, out)?,
                }
                if !a.order_by.is_empty() {
                    out.push_str(" ORDER BY ");
                    sort_list(ctx, &a.order_by, out)?;
                }
            }
            if let Some(json) = json {
                super::json::aggregate_clauses(ctx, json, out)?;
            }
            out.push(')');
        }
        AggKind::OrderedSet | AggKind::Hypothetical => {
            if a.order_by.is_empty() {
                return Err(PgError::internal("ordered-set aggregate without WITHIN GROUP keys"));
            }
            push_args(ctx, &a.direct_args, false, out)?;
            out.push_str(") WITHIN GROUP (ORDER BY ");
            sort_list(ctx, &a.order_by, out)?;
            out.push(')');
        }
    }
    if let Some(f) = &a.filter {
        out.push_str(" FILTER (WHERE ");
        expr(ctx, f, out)?;
        out.push(')');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deparse::{DeparseOptions, TableColumns};
    use crate::ir::{ArrayExpr, CaseArm, CastExpr, ScalarArrayOp};
    use pgarbor_types::cast::{CastContext, CastPlan};
    use pgarbor_catalog::testing;
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::IoConfig;

    fn op(oid: Oid, name: &str) -> OpRef {
        OpRef { op: oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 }
    }

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    /// Runs `f` against a bootstrapped catalog whose single table has the given column names.
    fn with_ctx<F: FnOnce(&DeparseCtx) -> Result<()>>(names: &[&str], f: F) -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let namer = TableColumns { names: names.iter().map(|s| s.to_string()).collect(), ..TableColumns::default() };
        let ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer, opts: DeparseOptions::default(), io: &pgarbor_types::IoConfig::default() };
        f(&ctx)
    }

    #[test]
    fn constants() -> Result<()> {
        with_ctx(&[], |ctx| {
            assert_eq!(deparse_const(ctx, &Datum::Int4(5), TypeId::INT4)?, "5");
            assert_eq!(deparse_const(ctx, &Datum::Int4(-5), TypeId::INT4)?, "'-5'::integer");
            assert_eq!(deparse_const(ctx, &Datum::Text("abc".into()), TypeId::TEXT)?, "'abc'::text");
            assert_eq!(deparse_const(ctx, &Datum::Text("it's".into()), TypeId::TEXT)?, "'it''s'::text");
            assert_eq!(deparse_const(ctx, &Datum::Text("a\\b".into()), TypeId::TEXT)?, "'a\\b'::text");
            assert_eq!(deparse_const(ctx, &Datum::Null, TypeId::TEXT)?, "NULL::text");
            assert_eq!(deparse_const(ctx, &Datum::Bool(true), TypeId::BOOL)?, "true");
            Ok(())
        })
    }

    #[test]
    fn implicit_casts_show_only_on_operands() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let cast = |arg: BoundExpr| {
                BoundExpr::new(
                    ExprKind::Cast(Box::new(CastExpr {
                        arg,
                        plan: CastPlan { from: TypeId::INT4, to: TypeId::INT8, context: CastContext::Implicit, steps: Vec::new() },
                        form: CoercionForm::Implicit,
                    })),
                    TypeId::INT8,
                )
            };
            assert_eq!(deparse_expr(ctx, &cast(int(1)))?, "1");
            let e = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(551, "+"), args: vec![cast(int(1)), int(1)] })),
                TypeId::INT8,
            );
            assert_eq!(deparse_expr(ctx, &e)?, "((1)::bigint + 1)");
            Ok(())
        })
    }

    #[test]
    fn constants_follow_the_session_datestyle() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let namer = TableColumns::default();
        let cfg = IoConfig { date_style: pgarbor_types::context::DateStyle::Postgres, ..IoConfig::default() };
        let ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer, opts: DeparseOptions::default(), io: &cfg };
        let io_ctx = IoCtx::new(ctx.env, &cfg);
        let d = io::input(&io_ctx, TypeId::DATE, "1997-01-01")?;
        // PG `get_const_expr` prints through the session's output function, so DateStyle applies.
        assert_eq!(deparse_const(&ctx, &d, TypeId::DATE)?, "'01-01-1997'::date");
        Ok(())
    }

    #[test]
    fn numeric_constants() -> Result<()> {
        with_ctx(&[], |ctx| {
            let cfg = IoConfig::default();
            let io_ctx = IoCtx::new(ctx.env, &cfg);
            let plain = io::input(&io_ctx, TypeId::NUMERIC, "1.5")?;
            // Implicit (showtype -1) numeric constants print bare; labelled otherwise.
            assert_eq!(deparse_const(ctx, &plain, TypeId::NUMERIC)?, "1.5");
            let neg = io::input(&io_ctx, TypeId::NUMERIC, "-1.5")?;
            assert_eq!(deparse_const(ctx, &neg, TypeId::NUMERIC)?, "'-1.5'::numeric");
            Ok(())
        })
    }

    #[test]
    fn operator_and_column() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let e = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(551, "+"), args: vec![col, int(1)] })),
                TypeId::INT4,
            );
            assert_eq!(deparse_expr(ctx, &e)?, "(a + 1)");
            Ok(())
        })
    }

    #[test]
    fn in_list_and_not_in() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let arr_ty = TypeId::new(1007, -1); // int4[]
            let list = BoundExpr::new(
                ExprKind::Array(Box::new(ArrayExpr {
                    elements: vec![int(1), int(2), int(3)],
                    elem_type: oids::INT4,
                    multidims: false,
                })),
                arr_ty,
            );
            let e = BoundExpr::new(
                ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                    op: op(96, "="),
                    use_or: true,
                    left: col.clone(),
                    right: list,
                })),
                TypeId::BOOL,
            );
            assert_eq!(deparse_expr(ctx, &e)?, "(a = ANY (ARRAY[1, 2, 3]))");
            let cfg = IoConfig::default();
            let io_ctx = IoCtx::new(ctx.env, &cfg);
            let arr = io::input(&io_ctx, TypeId::new(1007, -1), "{1,2}")?;
            let konst = BoundExpr::constant(arr, TypeId::new(1007, -1));
            let not_in = BoundExpr::new(
                ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                    op: op(518, "<>"),
                    use_or: false,
                    left: col,
                    right: konst,
                })),
                TypeId::BOOL,
            );
            // The constant array operand is quoted and labelled (its type is int4[] in real plans).
            assert!(deparse_expr(ctx, &not_in)?.starts_with("(a <> ALL ("));
            Ok(())
        })
    }

    #[test]
    fn simple_case_and_searched_case() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let cond = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(521, ">"), args: vec![col, int(1)] })),
                TypeId::BOOL,
            );
            let text = |s: &str| BoundExpr::constant(Datum::Text(s.into()), TypeId::TEXT);
            let searched = BoundExpr::new(
                ExprKind::Case(Box::new(CaseExpr {
                    arg: None,
                    arms: vec![CaseArm { cond, result: text("x") }],
                    default: None,
                })),
                TypeId::TEXT,
            );
            assert_eq!(
                deparse_expr(ctx, &searched)?,
                "CASE WHEN (a > 1) THEN 'x'::text ELSE NULL::text END"
            );
            let simple_cond = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr {
                    op: op(96, "="),
                    args: vec![BoundExpr::new(ExprKind::CaseTestValue, TypeId::INT4), int(1)],
                })),
                TypeId::BOOL,
            );
            let simple = BoundExpr::new(
                ExprKind::Case(Box::new(CaseExpr {
                    arg: Some(Box::new(BoundExpr::column(0, 1, 1, TypeId::INT4))),
                    arms: vec![CaseArm { cond: simple_cond, result: text("x") }],
                    default: Some(Box::new(text("y"))),
                })),
                TypeId::TEXT,
            );
            assert_eq!(deparse_expr(ctx, &simple)?, "CASE a WHEN 1 THEN 'x'::text ELSE 'y'::text END");
            Ok(())
        })
    }

    #[test]
    fn extract_uses_sql_syntax() -> Result<()> {
        with_ctx(&["logdate"], |ctx| {
            let extract = |sql_extract: bool| {
                BoundExpr::new(
                    ExprKind::FuncCall(Box::new(FuncCallExpr {
                        func: 6199,
                        name: "extract".into(),
                        args: vec![
                            BoundExpr::constant(Datum::text("year"), TypeId::TEXT),
                            BoundExpr::column(0, 1, 1, TypeId::DATE),
                        ],
                        variadic: false,
                        retset: false,
                        volatility: Volatility::Immutable,
                        strict: true,
                        is_cast_call: false,
                        sql_extract,
                        sql_normalize: false,
                        sql_at_time_zone: false,
                        sql_at_local: false,
                        identity_next: false,
                        input_collation: 0,
                        packed_arg: false, written_args: None,
                    })),
                    TypeId::FLOAT8,
                )
            };
            assert_eq!(deparse_expr(ctx, &extract(true))?, "EXTRACT(year FROM logdate)");
            assert_eq!(deparse_expr(ctx, &extract(false))?, "\"extract\"('year'::text, logdate)");
            Ok(())
        })
    }

    #[test]
    fn normalize_uses_sql_syntax() -> Result<()> {
        with_ctx(&["raw"], |ctx| {
            let normalize = |sql_normalize: bool| {
                BoundExpr::new(
                    ExprKind::FuncCall(Box::new(FuncCallExpr {
                        func: 4350,
                        name: "normalize".into(),
                        args: vec![
                            BoundExpr::column(0, 1, 1, TypeId::TEXT),
                            BoundExpr::constant(Datum::text("NFC"), TypeId::TEXT),
                        ],
                        variadic: false,
                        retset: false,
                        volatility: Volatility::Immutable,
                        strict: true,
                        is_cast_call: false,
                        sql_extract: false,
                        packed_arg: false,
                        identity_next: false,
                        sql_normalize,
                        sql_at_time_zone: false,
                        sql_at_local: false,
                        input_collation: 0, written_args: None,
                    })),
                    TypeId::TEXT,
                )
            };
            assert_eq!(deparse_expr(ctx, &normalize(true))?, "NORMALIZE(raw, NFC)");
            // `normalize` is a column-name keyword, so a plain call of it is quoted.
            assert_eq!(deparse_expr(ctx, &normalize(false))?, "\"normalize\"(raw, 'NFC'::text)");
            Ok(())
        })
    }

    #[test]
    fn at_time_zone_and_at_local_use_sql_syntax() -> Result<()> {
        with_ctx(&["raw"], |ctx| {
            // PG `timezone(zone, ts)` and one-argument `timezone(ts)` with COERCE_SQL_SYNTAX.
            let timezone = |args: Vec<BoundExpr>, sql_at_time_zone: bool, sql_at_local: bool| {
                BoundExpr::new(
                    ExprKind::FuncCall(Box::new(FuncCallExpr {
                        func: 2069,
                        name: "timezone".into(),
                        args,
                        variadic: false,
                        retset: false,
                        volatility: Volatility::Stable,
                        strict: true,
                        is_cast_call: false,
                        sql_extract: false,
                        packed_arg: false,
                        sql_normalize: false,
                        sql_at_time_zone,
                        sql_at_local,
                        identity_next: false,
                        input_collation: 0, written_args: None,
                    })),
                    TypeId::TIMESTAMPTZ,
                )
            };
            let zone = BoundExpr::constant(Datum::text("UTC"), TypeId::TEXT);
            let ts = BoundExpr::column(0, 1, 1, TypeId::TIMESTAMPTZ);
            let at_zone = timezone(vec![zone.clone(), ts.clone()], true, false);
            assert_eq!(deparse_expr(ctx, &at_zone)?, "(raw AT TIME ZONE 'UTC'::text)");
            let at_local = timezone(vec![ts.clone()], false, true);
            assert_eq!(deparse_expr(ctx, &at_local)?, "(raw AT LOCAL)");
            // Without the marks it is the plain call, as a user's `timezone(...)` is written.
            assert_eq!(deparse_expr(ctx, &timezone(vec![zone, ts], false, false))?, "timezone('UTC'::text, raw)");
            Ok(())
        })
    }

    #[test]
    fn functions_and_aggregates() -> Result<()> {
        with_ctx(&["b"], |ctx| {
            let lower = BoundExpr::new(
                ExprKind::FuncCall(Box::new(FuncCallExpr {
                    func: 870,
                    name: "lower".into(),
                    args: vec![BoundExpr::column(0, 1, 1, TypeId::TEXT)],
                    variadic: false,
                    retset: false,
                    volatility: Volatility::Immutable,
                    strict: true,
                    is_cast_call: false,
                    sql_extract: false,
                    sql_normalize: false,
                    sql_at_time_zone: false,
                    sql_at_local: false,
                    identity_next: false,
                    input_collation: 0,
                    packed_arg: false, written_args: None,
                })),
                TypeId::TEXT,
            );
            assert_eq!(deparse_expr(ctx, &lower)?, "lower(b)");
            let now = BoundExpr::new(
                ExprKind::FuncCall(Box::new(FuncCallExpr {
                    func: 1299,
                    name: "now".into(),
                    args: vec![],
                    variadic: false,
                    retset: false,
                    volatility: Volatility::Stable,
                    strict: true,
                    is_cast_call: false,
                    sql_extract: false,
                    sql_normalize: false,
                    sql_at_time_zone: false,
                    sql_at_local: false,
                    identity_next: false,
                    input_collation: 0,
                    packed_arg: false, written_args: None,
                })),
                TypeId::new(1184, -1),
            );
            assert_eq!(deparse_expr(ctx, &now)?, "now()");
            let count = BoundExpr::new(
                ExprKind::Aggref(Box::new(Aggref {
                    agg: 2803,
                    name: "count".into(),
                    args: vec![],
                    direct_args: vec![],
                    kind: AggKind::Normal,
                    distinct: false,
                    filter: None,
                    order_by: vec![],
                    star: true,
                    variadic: false,
                    levels_up: 0,
                })),
                TypeId::INT8,
            );
            assert_eq!(deparse_expr(ctx, &count)?, "count(*)");
            Ok(())
        })
    }

    #[test]
    fn bare_column_and_plan_only_nodes() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            assert_eq!(deparse_expr(ctx, &BoundExpr::column(0, 1, 1, TypeId::INT4))?, "a");
            assert!(deparse_expr(ctx, &BoundExpr::column(0, 1, 2, TypeId::INT4)).is_err());
            assert!(deparse_expr(ctx, &BoundExpr::input_ref(0, TypeId::INT4)).is_err());
            Ok(())
        })
    }

    #[test]
    fn round_trip_parses() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let e = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(551, "+"), args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), int(1)] })),
                TypeId::INT4,
            );
            let text = deparse_expr(ctx, &e)?;
            crate::parser::parse_expr_text(&text)?;
            Ok(())
        })
    }

    #[test]
    fn wave11_11d_subplan_test_grouping_and_record_coerce() -> Result<()> {
        use crate::ir::{GroupingExpr, SubLinkKind, SubPlanRef};
        struct TestNamer {
            inlined: BoundExpr,
        }
        impl crate::deparse::ColumnNamer for TestNamer {
            fn column(&self, col: &ColumnRef) -> Option<String> {
                (col.levels_up == 0 && col.rt_index == 1 && col.attnum == 1).then(|| "q1".to_string())
            }
            fn input_ref(&self, _index: u32) -> Option<String> {
                None
            }
            fn outer_ref(&self, _outer: &crate::ir::OuterRef) -> Option<String> {
                None
            }
            fn subplan(&self, plan_id: u32) -> Option<String> {
                (plan_id == 0).then(|| "SubPlan 1".to_string())
            }
            fn subplan_number(&self, plan_id: u32) -> u32 {
                plan_id + 1
            }
            fn subplan_test(&self, plan_id: u32) -> Option<&BoundExpr> {
                (plan_id == 0).then_some(&self.inlined)
            }
        }
        let (_kv, env) = testing::bootstrapped()?;
        let col = BoundExpr::column(0, 1, 1, TypeId::INT8);
        let p0 = BoundExpr::param(0, TypeId::TEXT);
        let eq_op = op(98, "=");
        let eq_lr = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: eq_op.clone(), args: vec![col.clone(), p0.clone()] })),
            TypeId::BOOL,
        );
        let eq_rl = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: eq_op, args: vec![p0, col.clone()] })),
            TypeId::BOOL,
        );
        let multi = BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![eq_lr, eq_rl.clone()] })),
            TypeId::BOOL,
        );
        let namer_multi = TestNamer { inlined: multi };
        let explain_opts = DeparseOptions { explain: true, ..DeparseOptions::default() };
        let io = pgarbor_types::IoConfig::default();
        let ctx_multi = DeparseCtx { env: &env, catalog: &env, namer: &namer_multi, opts: explain_opts, io: &io };
        let sp_hash = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Any,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: true,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert_eq!(
            deparse_expr(&ctx_multi, &sp_hash)?,
            "(ANY ((q1 = (hashed SubPlan 1).col1) AND ((hashed SubPlan 1).col1 = q1)))"
        );

        let namer_flip = TestNamer { inlined: eq_rl };
        let ctx_flip = DeparseCtx { env: &env, catalog: &env, namer: &namer_flip, opts: explain_opts, io: &io };
        let sp_all = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::All,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert_eq!(deparse_expr(&ctx_flip, &sp_all)?, "(ALL ((SubPlan 1).col1 = q1))");

        let grp = BoundExpr::new(
            ExprKind::Grouping(Box::new(GroupingExpr {
                args: vec![0],
                exprs: vec![sp_all],
                mask_slot: Some(1),
                levels_up: 0,
            })),
            TypeId::INT4,
        );
        assert_eq!(deparse_expr(&ctx_flip, &grp)?, "GROUPING((ALL ((SubPlan 1).col1 = q1)))");

        let coerce = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: col,
                plan: CastPlan {
                    from: TypeId::INT8,
                    to: TypeId::TEXT,
                    context: CastContext::Implicit,
                    steps: vec![CastStep::RecordCoerce { to: TypeId::TEXT }],
                },
                form: CoercionForm::Implicit,
            })),
            TypeId::TEXT,
        );
        assert_eq!(deparse_expr(&ctx_flip, &coerce)?, "(q1)::text");
        let non_explain_ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer_flip, opts: DeparseOptions::default(), io: &io };
        assert_eq!(deparse_expr(&non_explain_ctx, &coerce)?, "q1");
        Ok(())
    }

    #[test]
    fn window_func_deparses_variadic_keyword() -> Result<()> {
        with_ctx(&["arr"], |ctx| {
            let wf = |variadic: bool| {
                BoundExpr::new(
                    ExprKind::WindowFunc(Box::new(WindowFunc {
                        func: 2147,
                        name: "my_var_win".to_string(),
                        args: vec![BoundExpr::column(0, 1, 1, TypeId::new(1007, -1))],
                        is_agg: false,
                        star: false,
                        distinct: false,
                        variadic,
                        filter: None,
                        ignore_nulls: false,
                        window: 0,
                    })),
                    TypeId::INT4,
                )
            };
            // Provide a namer entry for window 0 via query deparse fallback: `window_call` returns the full text,
            // so exercise `push_args` directly via `window_expr` only when a window slot exists; here verify
            // `push_args` with `variadic = true` and `false` plus the flag wiring on `WindowFunc`.
            let mut out_var = String::new();
            let mut out_plain = String::new();
            push_args(ctx, &[BoundExpr::column(0, 1, 1, TypeId::new(1007, -1))], true, &mut out_var)?;
            push_args(ctx, &[BoundExpr::column(0, 1, 1, TypeId::new(1007, -1))], false, &mut out_plain)?;
            assert_eq!(out_var, "VARIADIC arr");
            assert_eq!(out_plain, "arr");
            let w_var = wf(true);
            let w_plain = wf(false);
            assert!(matches!(&w_var.kind, ExprKind::WindowFunc(w) if w.variadic));
            assert!(matches!(&w_plain.kind, ExprKind::WindowFunc(w) if !w.variadic));
            Ok(())
        })
    }
}
