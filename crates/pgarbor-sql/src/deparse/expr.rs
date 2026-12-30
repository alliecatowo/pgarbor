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
use pgarbor_common::{PgError, Result};
use pgarbor_types::cast::CastStep;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{io, oids, Datum, IoCtx, TypeId};

use super::{query, ColumnNamer, DeparseCtx};
use crate::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind, JsonAgg};

#[path = "expr_call.rs"]
mod call;
#[path = "expr_ops.rs"]
mod ops;
#[path = "expr_sub.rs"]
mod sub;
#[cfg(test)]
#[path = "expr_tests.rs"]
mod tests;

pub use ops::type_display_name;
pub(crate) use ops::wrapped_under_conversion;
pub(super) use ops::{operand, own_paren, sort_key, Parent};
use ops::{casts_length, is_simple, push_args};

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

// ------------------------------------------------------------------ helpers

pub(super) fn require_explain(ctx: &DeparseCtx) -> Result<()> {
    if ctx.opts.explain {
        Ok(())
    } else {
        Err(PgError::internal("plan-time node in bind-time deparse"))
    }
}

pub(super) fn push_named(out: &mut String, text: Option<String>) -> Result<()> {
    match text {
        Some(s) => {
            out.push_str(&s);
            Ok(())
        }
        None => Err(PgError::internal("could not deparse variable")),
    }
}

pub(super) fn expr_list(ctx: &DeparseCtx, args: &[BoundExpr], out: &mut String) -> Result<()> {
    push_args(ctx, args, false, out)
}

/// The name to print for `e` when it is the whole row of an aliased join.
pub(super) fn join_row_name(ctx: &DeparseCtx, e: Option<&BoundExpr>) -> Option<String> {
    let ExprKind::Row(row) = &e?.kind else { return None };
    ctx.namer.join_refname(row.join_alias.as_deref()?)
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
pub(super) fn coercion(ctx: &DeparseCtx, arg: &BoundExpr, target: TypeId, two_step: bool, out: &mut String) -> Result<()> {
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
pub(super) fn is_two_step(c: &CastExpr, target: TypeId) -> bool {
    casts_length(c, target)
        && c.arg.ty.oid != target.oid
        && !matches!(c.plan.steps.first(), Some(CastStep::Func { .. }))
}

/// Constant text (PG `get_const_expr`). `showtype` < 0: no type label at all; 0: label only when the
/// constant would not re-read with the same type.
pub(super) fn const_expr(ctx: &DeparseCtx, d: &Datum, ty: TypeId, showtype: i32, out: &mut String) -> Result<()> {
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
            None => call::func_call(ctx, f, e.ty, out),
        },
        ExprKind::Op(op) => call::op_expr(ctx, op, out),
        ExprKind::Bool(b) => call::bool_expr(ctx, b, out),
        ExprKind::NullTest(n) => call::null_test(ctx, n, out),
        ExprKind::BooleanTest(b) => call::boolean_test(ctx, b, out),
        ExprKind::DistinctFrom(d) => call::distinct_from(ctx, d, out),
        ExprKind::Case(c) => match join_row_name(ctx, c.default.as_deref()) {
            // The NULL test around the row of an outer join is what `alias.*` means.
            Some(name) if c.arg.is_none() => {
                out.push_str(&name);
                out.push_str(".*");
                Ok(())
            }
            _ => call::case_expr(ctx, e, c, out),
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
        ExprKind::Cast(c) => call::cast_expr(ctx, e, c, out),
        ExprKind::CoerceToDomain(c) => match c.form {
            CoercionForm::Implicit => operand(ctx, &c.arg, Parent::Other, false, out),
            CoercionForm::Explicit | CoercionForm::ExplicitCall => coercion(ctx, &c.arg, e.ty, false, out),
        },
        ExprKind::Collate(c) => call::collate_expr(ctx, e, c, out),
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
        ExprKind::Row(r) => call::row_expr(ctx, e, r, out),
        ExprKind::FieldSelect(f) => call::field_select(ctx, f, out),
        ExprKind::Subscript(s) => call::subscript_expr(ctx, s, out),
        // Only an UPDATE target list holds this, and it has no expression form.
        ExprKind::SubscriptAssign(_) => super::assign::element_store(ctx, e, out),
        ExprKind::FieldAssign(_) => super::assign::field_store(ctx, e, out),
        ExprKind::ScalarArrayOp(s) => call::scalar_array_op(ctx, s, out),
        ExprKind::RowCompare(r) => call::row_compare(ctx, r, out),
        ExprKind::SubLink(s) => sub::sublink_expr(ctx, s, out),
        ExprKind::SubPlan(p) => sub::subplan_expr(ctx, p, out),
        ExprKind::Aggref(a) => call::agg_expr(ctx, a, None, out),
        ExprKind::WindowFunc(w) => match ctx.namer.window_call(e) {
            Some(text) => {
                out.push_str(&text);
                Ok(())
            }
            None => call::window_expr(ctx, w, None, out),
        },
        ExprKind::Grouping(g) => call::grouping_expr(ctx, g, out),
        ExprKind::SqlValue(op) => call::sql_value(ctx, e, op, out),
        ExprKind::SetToDefault { .. } => {
            out.push_str("DEFAULT");
            Ok(())
        }
    }
}

/// `JSON_ARRAYAGG` and `JSON_OBJECTAGG` around `call`, which is written from its arguments even where a node below computes
/// it (PG `get_json_agg_constructor`, `get_json_agg_constructor_expr`).
pub(super) fn json_aggregate(ctx: &DeparseCtx, json: JsonAgg, call: &BoundExpr, out: &mut String) -> Result<()> {
    match &call.kind {
        ExprKind::Aggref(a) => call::agg_expr(ctx, a, Some(json), out),
        ExprKind::WindowFunc(w) => call::window_expr(ctx, w, Some((json, call)), out),
        _ => expr(ctx, call, out),
    }
}
