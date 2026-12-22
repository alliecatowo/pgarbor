//! Mutability of an expression that must be immutable (generated columns, index expressions and
//! predicates, partition keys). PG plans such an expression first (`expression_planner`), which inlines
//! simple SQL functions, so a call counts as volatile as its inlined body (PG `inline_function`).
use pgarbor_catalog::model::{ArgMode, FuncVolatility, Function};
use pgarbor_common::{Oid, Result};
use pgarbor_types::catalog_data::{builtin_proc, CastContext, Volatility};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::Statement;

use super::coerce;
use super::context::{Binder, BoundArg};
use super::routine::bind_body_statement;
use crate::ir::{BoundExpr, BoundStatement, CoercionForm, DistinctSpec, ExprKind, FuncCallExpr, QueryBody};
use crate::parser::{parse, parse_routine_body, Parsed, RawStatement};

const LANG_SQL: Oid = 14;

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

/// The volatility of one call if its function is inlined; `None` if the declared volatility stands. A body
/// that is more volatile than the function is declared is not inlined.
fn call_volatility(b: &mut Binder, call: &FuncCallExpr, active: &mut Vec<Oid>) -> Result<Option<Volatility>> {
    let env = b.env;
    let Some(f) = env.snapshot().function(call.func) else { return Ok(None) };
    let declared = match f.volatility {
        FuncVolatility::Immutable => return Ok(None),
        FuncVolatility::Stable => Volatility::Stable,
        FuncVolatility::Volatile => Volatility::Volatile,
    };
    let record = f.ret == oids::RECORD;
    if f.language != LANG_SQL || f.retset || f.security_definer || !f.config.is_empty() || record {
        return Ok(None);
    }
    if active.contains(&call.func) {
        return Ok(None);
    }
    active.push(call.func);
    let body = body_volatility(b, f, call, active);
    active.pop();
    Ok(body?.filter(|v| *v < declared))
}

fn body_volatility(
    b: &mut Binder,
    f: &Function,
    call: &FuncCallExpr,
    active: &mut Vec<Oid>,
) -> Result<Option<Volatility>> {
    let statements = match &f.sql_body {
        Some(body) => parse_routine_body(&body.sql)?,
        None => parse(&f.body)?,
    };
    let [statement] = statements.as_slice() else { return Ok(None) };
    // PG does not analyze a utility statement here. Binding DDL could ask about this same call again.
    if !is_query_or_dml(statement) {
        return Ok(None);
    }
    // A polymorphic body is analyzed with the types of this call.
    let mut actual = f.clone();
    let inputs = actual.args.iter_mut().filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic));
    for (param, arg) in inputs.zip(&call.args) {
        param.type_oid = arg.ty.oid;
    }
    let notices = b.notices.len();
    let bound = bind_body_statement(b, &actual, statement, false)
        .map_err(|e| e.with_context_line(format!("SQL function \"{}\" during inlining", f.name)));
    b.notices.truncate(notices);
    let BoundStatement::Query(query) = bound? else { return Ok(None) };
    let QueryBody::Select(select) = &query.body else { return Ok(None) };
    let plain = query.ctes.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && select.from.is_empty()
        && select.where_.is_none()
        && select.group_by.exprs.is_empty()
        && select.group_by.sets.is_none()
        && select.having.is_none()
        && matches!(select.distinct, DistinctSpec::None)
        && select.windows.is_empty()
        && !select.has_aggs
        && !select.has_windows
        && !select.has_target_srfs
        && !select.has_sublinks;
    let [target] = select.target_list.as_slice() else { return Ok(None) };
    if !plain || (f.strict && !is_strict_in_all(&target.expr, call.args.len())) {
        return Ok(None);
    }
    let mut result = target.expr.clone();
    // The body's value is converted to the declared result type as part of the inlined expression.
    if result.ty.oid != call_result(f, &result) {
        let arg = BoundArg::new(result.clone(), None);
        match coerce::try_coerce(b, &arg, TypeId::of(f.ret), CastContext::Assignment, CoercionForm::Implicit)? {
            Some(converted) => result = converted,
            None => return Ok(None),
        }
    }
    volatility(b, &result, active).map(Some)
}

fn is_query_or_dml(statement: &RawStatement) -> bool {
    let Parsed::Ast(ast) = &statement.parsed else { return false };
    matches!(**ast, Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_))
}

/// The type the body's value must have: the declared result, or its own type when that is polymorphic.
fn call_result(f: &Function, value: &BoundExpr) -> Oid {
    let polymorphic = matches!(
        f.ret,
        oids::ANYELEMENT
            | oids::ANYARRAY
            | oids::ANYNONARRAY
            | oids::ANYENUM
            | oids::ANYRANGE
            | oids::ANYMULTIRANGE
            | oids::ANYCOMPATIBLE
            | oids::ANYCOMPATIBLEARRAY
            | oids::ANYCOMPATIBLENONARRAY
            | oids::ANYCOMPATIBLERANGE
            | oids::ANYCOMPATIBLEMULTIRANGE
    );
    if polymorphic {
        value.ty.oid
    } else {
        f.ret
    }
}

/// A strict function is inlined only if its body is NULL whenever any of the `params` arguments is.
fn is_strict_in_all(body: &BoundExpr, params: usize) -> bool {
    let mut strict = true;
    let mut seen = vec![false; params];
    body.walk(&mut |e| {
        strict &= match &e.kind {
            ExprKind::Param(_) | ExprKind::Const(_) | ExprKind::Cast(_) => true,
            ExprKind::FuncCall(c) => c.strict,
            ExprKind::Op(o) => builtin_proc(o.op.proc).is_some_and(|p| p.strict),
            _ => false,
        };
        if let ExprKind::Param(p) = &e.kind {
            if let Some(slot) = (*p as usize).checked_sub(1).and_then(|i| seen.get_mut(i)) {
                *slot = true;
            }
        }
        strict
    });
    strict && seen.into_iter().all(|s| s)
}
