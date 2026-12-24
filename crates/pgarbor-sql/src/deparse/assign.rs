//! Field and element assignment as an expression (PG `get_rule_expr` for `FieldStore` and assigning
//! `SubscriptingRef`, with `processIndirection`), as the target list of an UPDATE shows it in EXPLAIN:
//! the new values of the fields as `ROW(...)`, and an element as `col[1].f := value`.

use pgarbor_common::{PgError, Result};
use pgarbor_types::text::format::quote_identifier;

use super::expr::expr;
use super::DeparseCtx;
use crate::ir::{BoundExpr, ExprKind, SubscriptItem};

fn is_assignment(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::FieldAssign(_) | ExprKind::SubscriptAssign(_))
}

/// The coercion to a domain that an assignment writes through is not shown.
fn stripped(e: &BoundExpr) -> &BoundExpr {
    match &e.kind {
        ExprKind::CoerceToDomain(c) if is_assignment(stripped(&c.arg)) => stripped(&c.arg),
        _ => e,
    }
}

/// Several fields of one value are stored at once: the new values, in the order written.
pub(super) fn field_store(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    let mut values = Vec::new();
    let mut at = e;
    while let ExprKind::FieldAssign(f) = &stripped(at).kind {
        values.push(&f.value);
        at = &f.container;
    }
    out.push_str("ROW(");
    for (i, value) in values.iter().rev().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        expr(ctx, value, out)?;
    }
    out.push(')');
    Ok(())
}

pub(super) fn element_store(ctx: &DeparseCtx, e: &BoundExpr, out: &mut String) -> Result<()> {
    let ExprKind::SubscriptAssign(store) = &e.kind else { return Err(PgError::internal("not an element assignment")) };
    let container = stripped(&store.container);
    if is_assignment(container) {
        out.push('(');
        expr(ctx, container, out)?;
        out.push(')');
    } else {
        expr(ctx, container, out)?;
    }
    subscripts(ctx, &store.subscripts, store.is_slice, out)?;
    let (mut nested, mut value) = (store.nested, &store.value);
    while nested {
        match &stripped(value).kind {
            ExprKind::FieldAssign(f) => {
                out.push('.');
                out.push_str(&quote_identifier(&f.field_name)?);
                (nested, value) = (f.nested, &f.value);
            }
            ExprKind::SubscriptAssign(s) => {
                subscripts(ctx, &s.subscripts, s.is_slice, out)?;
                (nested, value) = (s.nested, &s.value);
            }
            _ => return Err(PgError::internal("a nested assignment without one inside")),
        }
    }
    out.push_str(" := ");
    expr(ctx, value, out)
}

fn subscripts(ctx: &DeparseCtx, items: &[SubscriptItem], is_slice: bool, out: &mut String) -> Result<()> {
    for item in items {
        out.push('[');
        if let Some(lower) = &item.lower {
            expr(ctx, lower, out)?;
        }
        if is_slice {
            out.push(':');
            if let Some(upper) = &item.upper {
                expr(ctx, upper, out)?;
            }
        }
        out.push(']');
    }
    Ok(())
}
