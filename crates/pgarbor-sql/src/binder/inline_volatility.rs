//! Mutability of an expression that must be immutable (generated columns, index expressions and
//! predicates, partition keys). PG plans such an expression first (`expression_planner`), which inlines
//! simple SQL functions, so a call counts as volatile as its inlined body (PG `inline_function`).
use pgarbor_catalog::model::Function;
use pgarbor_common::{Oid, Result};
use pgarbor_types::catalog_data::Volatility;

use super::context::Binder;
use super::inline::{body_value, declared_volatility, is_candidate, Purpose};
use crate::ir::{BoundExpr, ExprKind, FuncCallExpr};

/// The volatility of `expr` once its inlinable SQL function calls are replaced by their bodies.
pub(super) fn inlined_volatility(b: &mut Binder, expr: &BoundExpr) -> Result<Volatility> {
    volatility(b, expr, &mut Vec::new())
}

fn volatility(b: &mut Binder, expr: &BoundExpr, active: &mut Vec<Oid>) -> Result<Volatility> {
    let mut failed = None;
    let worst = expr.volatility_with(&mut |call| {
        if failed.is_some() {
            return None;
        }
        call_volatility(b, call, active).unwrap_or_else(|e| {
            failed = Some(e);
            None
        })
    });
    match failed {
        Some(e) => Err(e),
        None => Ok(worst),
    }
}

/// The volatility of one call if its function is inlined; `None` if the declared volatility stands.
fn call_volatility(b: &mut Binder, call: &FuncCallExpr, active: &mut Vec<Oid>) -> Result<Option<Volatility>> {
    let env = b.env;
    let Some(f) = env.snapshot().function(call.func) else { return Ok(None) };
    let declared = declared_volatility(f);
    if declared == Volatility::Immutable || !is_candidate(f) || active.contains(&call.func) {
        return Ok(None);
    }
    active.push(call.func);
    let body = body_volatility(b, f, call, active);
    active.pop();
    Ok(body?.filter(|v| *v < declared))
}

fn body_volatility(b: &mut Binder, f: &Function, call: &FuncCallExpr, active: &mut Vec<Oid>) -> Result<Option<Volatility>> {
    let notices = b.notices.len();
    let value = body_value(b, f, call, Purpose::Inline);
    b.notices.truncate(notices);
    match value? {
        Some(value) => volatility(b, &value, active).map(Some),
        None => Ok(None),
    }
}

/// Whether `expr` is a constant once its inlinable SQL function calls are replaced by their bodies
/// (PG `expression_planner` folds such a call to a `Const`, which a partition key may not be).
pub(super) fn inlines_to_const(b: &mut Binder, expr: &BoundExpr) -> Result<bool> {
    inlines_to_const_in(b, expr, &mut Vec::new())
}

fn inlines_to_const_in(b: &mut Binder, expr: &BoundExpr, active: &mut Vec<Oid>) -> Result<bool> {
    match &expr.kind {
        ExprKind::Const(_) => Ok(true),
        ExprKind::FuncCall(call) => {
            let env = b.env;
            let Some(f) = env.snapshot().function(call.func) else { return Ok(false) };
            if !is_candidate(f) || active.contains(&call.func) {
                return Ok(false);
            }
            active.push(call.func);
            let notices = b.notices.len();
            let value = body_value(b, f, call, Purpose::Inline);
            b.notices.truncate(notices);
            let folded = match value? {
                Some(value) => inlines_to_const_in(b, &value, active),
                None => Ok(false),
            };
            active.pop();
            folded
        }
        _ => Ok(false),
    }
}
