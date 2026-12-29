//! SQL/JSON expressions (PG `get_json_expr_options`, `get_json_table`, `get_json_constructor`).
use pgarbor_common::{PgError, Result};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{oids, Datum, TypeId};

use super::expr::{expr, operand, own_paren, simple_quote_literal, type_display_name, Parent};
use super::DeparseCtx;
use crate::ir::{
    BoundExpr, ExprKind, IsJsonExpr, IsJsonKind, JsonAgg, JsonBehavior, JsonCtorExpr, JsonCtorKind, JsonTableColumn, JsonTableExpr,
    JsonTableLevel, JsonWrapper, SqlJsonExpr, SqlJsonOp,
};

/// The column names a `JSON_TABLE` declares, in output order.
pub(super) fn column_names(level: &JsonTableLevel) -> Vec<String> {
    let mut out = Vec::new();
    for c in &level.columns {
        match c {
            JsonTableColumn::Ordinality { name } => out.push(name.clone()),
            JsonTableColumn::Value { expr, .. } => out.extend(expr.column.clone()),
            JsonTableColumn::Nested(n) => out.extend(column_names(n)),
        }
    }
    out
}

/// A jsonpath argument: a constant prints as its literal alone.
fn path(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    match &e.kind {
        ExprKind::Const(Datum::Text(p)) => {
            simple_quote_literal(out, p);
            Ok(())
        }
        _ => expr(ctx, e, out),
    }
}

fn passing(ctx: &DeparseCtx, list: &[(String, BoundExpr)], out: &mut String) -> Result<()> {
    for (i, (name, value)) in list.iter().enumerate() {
        out.push_str(if i == 0 { "" } else { ", " });
        expr(ctx, value, out)?;
        out.push_str(" AS ");
        out.push_str(&quote_identifier(name)?);
    }
    Ok(())
}

fn behavior(ctx: &DeparseCtx, b: &JsonBehavior, clause: &str, out: &mut String) -> Result<()> {
    out.push(' ');
    match b {
        JsonBehavior::Error => out.push_str("ERROR"),
        JsonBehavior::Null => out.push_str("NULL"),
        JsonBehavior::True => out.push_str("TRUE"),
        JsonBehavior::False => out.push_str("FALSE"),
        JsonBehavior::Unknown => out.push_str("UNKNOWN"),
        JsonBehavior::EmptyArray => out.push_str("EMPTY ARRAY"),
        JsonBehavior::EmptyObject => out.push_str("EMPTY OBJECT"),
        JsonBehavior::Default(e) => {
            out.push_str("DEFAULT ");
            expr(ctx, e, out)?;
        }
    }
    out.push_str(" ON ");
    out.push_str(clause);
    Ok(())
}

/// Wrapper, quotes and the non-default `ON EMPTY` / `ON ERROR` clauses.
fn options(ctx: &DeparseCtx, e: &SqlJsonExpr, out: &mut String) -> Result<()> {
    if e.op == SqlJsonOp::Query {
        out.push_str(match e.wrapper {
            JsonWrapper::None => " WITHOUT WRAPPER",
            JsonWrapper::Conditional => " WITH CONDITIONAL WRAPPER",
            JsonWrapper::Unconditional => " WITH UNCONDITIONAL WRAPPER",
        });
        out.push_str(if e.omit_quotes { " OMIT QUOTES" } else { " KEEP QUOTES" });
    }
    let default = |b: &JsonBehavior| match e.op {
        SqlJsonOp::Exists => matches!(b, JsonBehavior::False),
        _ => matches!(b, JsonBehavior::Null),
    };
    for (b, clause) in [(&e.on_empty, "EMPTY"), (&e.on_error, "ERROR")] {
        if let Some(b) = b.as_ref().filter(|b| !default(b)) {
            behavior(ctx, b, clause, out)?;
        }
    }
    Ok(())
}

pub(super) fn sql_json(ctx: &DeparseCtx, e: &SqlJsonExpr, ty: TypeId, out: &mut String) -> Result<()> {
    out.push_str(match e.op {
        SqlJsonOp::Exists => "JSON_EXISTS(",
        SqlJsonOp::Query => "JSON_QUERY(",
        SqlJsonOp::Value => "JSON_VALUE(",
    });
    expr(ctx, &e.context, out)?;
    out.push_str(", ");
    path(ctx, &e.path, out)?;
    if !e.passing.is_empty() {
        out.push_str(" PASSING ");
        passing(ctx, &e.passing, out)?;
    }
    if e.op != SqlJsonOp::Exists || ty.oid != oids::BOOL {
        out.push_str(" RETURNING ");
        out.push_str(&type_display_name(ctx, ty)?);
    }
    options(ctx, e, out)?;
    out.push(')');
    Ok(())
}

pub(super) fn is_json(ctx: &DeparseCtx, e: &IsJsonExpr, out: &mut String) -> Result<()> {
    own_paren(ctx, '(', out);
    if e.negated {
        out.push_str("NOT ");
        own_paren(ctx, '(', out);
    }
    operand(ctx, &e.arg, Parent::Other, true, out)?;
    out.push_str(" IS JSON");
    out.push_str(match e.kind {
        IsJsonKind::Value => "",
        IsJsonKind::Scalar => " SCALAR",
        IsJsonKind::Array => " ARRAY",
        IsJsonKind::Object => " OBJECT",
    });
    if e.unique_keys {
        out.push_str(" WITH UNIQUE KEYS");
    }
    if e.negated {
        own_paren(ctx, ')', out);
    }
    own_paren(ctx, ')', out);
    Ok(())
}

/// The clauses that follow the arguments of `JSON_ARRAYAGG` and `JSON_OBJECTAGG`.
pub(super) fn aggregate_clauses(ctx: &DeparseCtx, json: JsonAgg, out: &mut String) -> Result<()> {
    if json.object && json.absent_on_null {
        out.push_str(" ABSENT ON NULL");
    }
    if !json.object && !json.absent_on_null {
        out.push_str(" NULL ON NULL");
    }
    if json.unique_keys {
        out.push_str(" WITH UNIQUE KEYS");
    }
    out.push_str(" RETURNING ");
    out.push_str(&type_display_name(ctx, json.returning)?);
    Ok(())
}

pub(super) fn constructor(ctx: &DeparseCtx, e: &JsonCtorExpr, ty: TypeId, out: &mut String) -> Result<()> {
    if let JsonCtorKind::Agg(json) = e.kind {
        let Some(call) = e.args.first() else { return Err(PgError::internal("an SQL/JSON aggregate without its call")) };
        return super::expr::json_aggregate(ctx, json, call, out);
    }
    let head = match e.kind {
        JsonCtorKind::Object => "JSON_OBJECT(",
        JsonCtorKind::Array => "JSON_ARRAY(",
        JsonCtorKind::Parse => "JSON(",
        JsonCtorKind::Scalar => "JSON_SCALAR(",
        JsonCtorKind::Serialize => "JSON_SERIALIZE(",
        JsonCtorKind::Agg(_) => return Err(PgError::internal("an SQL/JSON aggregate is written by its own rule")),
        JsonCtorKind::Format { explicit, encoding } => {
            if let Some(a) = e.args.first() {
                expr(ctx, a, out)?;
            }
            if explicit {
                match encoding {
                    Some(e) => {
                        out.push_str(" FORMAT JSON ENCODING UTF");
                        out.push_str(&e.to_string());
                    }
                    None => out.push_str(" FORMAT JSON"),
                }
            }
            return Ok(());
        }
        JsonCtorKind::Encode | JsonCtorKind::Output => {
            let Some(a) = e.args.first() else { return Err(PgError::internal("a conversion without its value")) };
            // The conversion belongs to the constructor under it, which shows the final type.
            let mut found: Option<&BoundExpr> = None;
            a.walk(&mut |x| {
                let is_constructor = match &x.kind {
                    ExprKind::JsonCtor(j) => !matches!(j.kind, JsonCtorKind::Encode | JsonCtorKind::Output),
                    _ => false,
                };
                if is_constructor && found.is_none() {
                    found = Some(x);
                }
                found.is_none()
            });
            return match found {
                // An aggregate carries its `RETURNING` type itself.
                Some(x) if matches!(&x.kind, ExprKind::JsonCtor(j) if matches!(j.kind, JsonCtorKind::Agg(_))) => expr(ctx, x, out),
                Some(x) => {
                    let mut x = x.clone();
                    x.ty = ty;
                    expr(ctx, &x, out)
                }
                None => expr(ctx, a, out),
            };
        }
    };
    out.push_str(head);
    for (i, a) in e.args.iter().enumerate() {
        if i > 0 {
            out.push_str(if e.kind == JsonCtorKind::Object && i % 2 == 1 { " : " } else { ", " });
        }
        match &a.kind {
            // PG leaves an untyped key literal unlabelled.
            ExprKind::Const(d) if a.ty.oid == oids::UNKNOWN => {
                let text = super::expr::deparse_const(ctx, d, a.ty)?;
                out.push_str(text.strip_suffix("::unknown").unwrap_or(&text));
            }
            _ => expr(ctx, a, out)?,
        }
    }
    if e.kind == JsonCtorKind::Object && e.absent_on_null {
        out.push_str(" ABSENT ON NULL");
    }
    if e.kind == JsonCtorKind::Array && !e.absent_on_null {
        out.push_str(" NULL ON NULL");
    }
    if e.unique_keys {
        out.push_str(" WITH UNIQUE KEYS");
    }
    if !matches!(e.kind, JsonCtorKind::Parse | JsonCtorKind::Scalar) {
        out.push_str(" RETURNING ");
        out.push_str(&type_display_name(ctx, ty)?);
    }
    out.push(')');
    Ok(())
}

fn line(out: &mut String, level: Option<i32>, depth: i32) {
    match level {
        Some(level) => {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push('\n');
            for _ in 0..level.max(0) + depth {
                out.push(' ');
            }
        }
        None => {
            if !out.ends_with(['(', ' ']) {
                out.push(' ');
            }
        }
    }
}

/// The line break before a closing parenthesis. A single-line rendering writes it straight after the
/// last token (PG `JSON_TABLE(... COLUMNS (v integer PATH '$'))`), unlike `line`, which keeps a space.
fn close_paren(out: &mut String, level: Option<i32>, depth: i32) {
    if level.is_some() {
        line(out, level, depth);
    }
}

fn columns(ctx: &DeparseCtx, t: &JsonTableLevel, level: Option<i32>, depth: i32, out: &mut String) -> Result<()> {
    line(out, level, depth);
    out.push_str("COLUMNS (");
    for (i, column) in t.columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        line(out, level, depth + 4);
        match column {
            JsonTableColumn::Ordinality { name } => {
                out.push_str(&quote_identifier(name)?);
                out.push_str(" FOR ORDINALITY");
            }
            JsonTableColumn::Value { expr: e, ty, format_json } => {
                out.push_str(&quote_identifier(e.column.as_deref().unwrap_or_default())?);
                out.push(' ');
                out.push_str(&type_display_name(ctx, *ty)?);
                if *format_json {
                    out.push_str(" FORMAT JSON");
                }
                out.push_str(if e.op == SqlJsonOp::Exists { " EXISTS PATH " } else { " PATH " });
                path(ctx, &e.path, out)?;
                options(ctx, e, out)?;
            }
            JsonTableColumn::Nested(n) => {
                out.push_str("NESTED PATH ");
                simple_quote_literal(out, &n.path);
                out.push_str(" AS ");
                out.push_str(&quote_identifier(&n.path_name)?);
                columns(ctx, n, level, depth + 4, out)?;
            }
        }
    }
    close_paren(out, level, depth);
    out.push(')');
    Ok(())
}

pub(super) fn table(ctx: &DeparseCtx, t: &JsonTableExpr, level: Option<i32>, out: &mut String) -> Result<()> {
    out.push_str("JSON_TABLE(");
    line(out, level, 4);
    expr(ctx, &t.context, out)?;
    out.push_str(", ");
    simple_quote_literal(out, &t.root.path);
    out.push_str(" AS ");
    out.push_str(&quote_identifier(&t.root.path_name)?);
    if !t.passing.is_empty() {
        line(out, level, 4);
        out.push_str("PASSING");
        for (i, one) in t.passing.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            line(out, level, 8);
            passing(ctx, std::slice::from_ref(one), out)?;
        }
    }
    columns(ctx, &t.root, level, 4, out)?;
    if matches!(t.error_on_error, Some(JsonBehavior::Error)) {
        out.push_str(" ERROR ON ERROR");
    }
    close_paren(out, level, 0);
    out.push(')');
    Ok(())
}
