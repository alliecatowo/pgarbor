//! Calls written in SQL syntax print that way again (PG `get_func_sql_syntax`). `sql_normalize` marks
//! such a call; `sql_extract` beside it says that a `NORMALIZE` form was left out.

use pgarbor_common::Result;
use pgarbor_types::oids;

use super::expr::expr;
use super::DeparseCtx;
use crate::ir::{BoundExpr, ExprKind, FuncCallExpr};

/// Text before, between and after the arguments.
fn write(ctx: &DeparseCtx, out: &mut String, parts: &[(&str, &BoundExpr)], end: &str) -> Result<()> {
    for (before, arg) in parts {
        out.push_str(before);
        expr(ctx, arg, out)?;
    }
    out.push_str(end);
    Ok(())
}

/// Print `f` in the SQL syntax of its function; false when it has none.
pub(super) fn call(ctx: &DeparseCtx, f: &FuncCallExpr, out: &mut String) -> Result<bool> {
    let form = |arg: &BoundExpr| match &arg.kind {
        ExprKind::Const(value) if !f.sql_extract => value.as_str().map(|s| format!("{s} ")),
        _ => None,
    };
    match (f.name.as_str(), f.args.as_slice()) {
        ("normalize", [source, second]) => {
            let tail = form(second).map_or_else(String::new, |s| format!(", {}", s.trim_end()));
            write(ctx, out, &[("NORMALIZE(", source)], &format!("{tail})"))?;
        }
        ("is_normalized", [source, second]) => {
            let shown = form(second).unwrap_or_default();
            write(ctx, out, &[("(", source)], &format!(" IS {shown}NORMALIZED)"))?;
        }
        ("overlay", [a, b, c]) => write(ctx, out, &[("OVERLAY(", a), (" PLACING ", b), (" FROM ", c)], ")")?,
        ("overlay", [a, b, c, d]) => {
            write(ctx, out, &[("OVERLAY(", a), (" PLACING ", b), (" FROM ", c), (" FOR ", d)], ")")?;
        }
        ("position", [haystack, needle]) => {
            write(ctx, out, &[("POSITION((", needle), (") IN (", haystack)], "))")?;
        }
        ("substring", [a, b]) if b.ty.oid != oids::TEXT => write(ctx, out, &[("SUBSTRING(", a), (" FROM ", b)], ")")?,
        ("substring", [a, b, c]) if c.ty.oid == oids::TEXT => {
            write(ctx, out, &[("SUBSTRING(", a), (" SIMILAR ", b), (" ESCAPE ", c)], ")")?;
        }
        ("substring", [a, b, c]) => write(ctx, out, &[("SUBSTRING(", a), (" FROM ", b), (" FOR ", c)], ")")?,
        (name @ ("btrim" | "ltrim" | "rtrim"), [source, rest @ ..]) => {
            out.push_str(match name {
                "ltrim" => "TRIM(LEADING",
                "rtrim" => "TRIM(TRAILING",
                _ => "TRIM(BOTH",
            });
            if let Some(characters) = rest.first() {
                write(ctx, out, &[(" ", characters)], "")?;
            }
            write(ctx, out, &[(" FROM ", source)], ")")?;
        }
        ("overlaps", [a, b, c, d]) => {
            write(ctx, out, &[("((", a), (", ", b), (") OVERLAPS (", c), (", ", d)], "))")?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}
