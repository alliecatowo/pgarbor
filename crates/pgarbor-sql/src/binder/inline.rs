//! SQL functions whose call PostgreSQL replaces by the body when it plans (PG `inline_function`): the body is a
//! single SELECT of one value from nothing, as strict and as stable as the function is declared.
use pgarbor_catalog::acl::{effective_acl, has_privilege, AclObject, RoleGraph};
use pgarbor_catalog::model::{acl_mode, ArgMode, FuncKind, FuncVolatility, Function};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_proc, CastContext, Volatility};
use pgarbor_types::cast::CastStep;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{oids, TypeId};

use super::coerce;
use super::context::{BindContext, Binder, BoundArg};
use super::routine::bind_body_statement;
use crate::ir::{BoundExpr, BoundStatement, CoercionForm, DistinctSpec, ExprKind, FuncCallExpr, QueryBody};
use crate::parser::{parse_in, parse_routine_body_in, Parsed, RawStatement};
use crate::source::SourceMap;
use sqlparser::ast::Statement;

const LANG_SQL: Oid = 14;

/// `f` is of the kind PostgreSQL inlines, whatever its body is.
pub(super) fn is_candidate(f: &Function) -> bool {
    f.language == LANG_SQL
        && f.kind == FuncKind::Function
        && !f.retset
        && !f.security_definer
        && f.config.is_empty()
        && !matches!(f.ret, oids::RECORD | oids::VOID)
}

pub(super) fn declared_volatility(f: &Function) -> Volatility {
    match f.volatility {
        FuncVolatility::Immutable => Volatility::Immutable,
        FuncVolatility::Stable => Volatility::Stable,
        FuncVolatility::Volatile => Volatility::Volatile,
    }
}

/// Why the planner looks at the body of a function. An error in it says so.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Purpose {
    /// To put it in place of a call (PG `sql_inline_error_callback`).
    Inline,
    /// To compute a call with constant arguments, which PostgreSQL does by running it (PG `sql_exec_error_callback`).
    Evaluate,
}

/// `e`, raised while the body of `f` is analyzed or folded for a call of it.
pub fn body_error(mut e: PgError, f: &Function, purpose: Purpose) -> PgError {
    if let Some(p) = e.position.take() {
        e.internal_position = Some(p);
        e.internal_query = Some(f.body.clone());
    }
    let doing = match purpose {
        Purpose::Inline => "during inlining",
        Purpose::Evaluate => "statement 1",
    };
    e.with_context_line(format!("SQL function \"{}\" {doing}", f.name))
}

/// The value `statement`, the whole body of `f`, returns, if it can stand in place of a call.
pub fn inlinable_value<'s>(f: &Function, statement: &'s BoundStatement) -> Option<&'s BoundExpr> {
    let BoundStatement::Query(query) = statement else { return None };
    let QueryBody::Select(select) = &query.body else { return None };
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
    let [target] = select.target_list.as_slice() else { return None };
    let params = f.args.iter().filter(|a| is_input(a.mode)).count();
    let fits = plain
        && is_candidate(f)
        && target.expr.volatility() <= declared_volatility(f)
        && (!f.strict || is_strict_in_all(&target.expr, params));
    fits.then_some(&target.expr)
}

fn is_input(mode: ArgMode) -> bool {
    matches!(mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic)
}

/// The body of `f` as an expression over its parameters, converted to the declared result type. `None` if a call is
/// not replaced by it. Errors have the context of [`body_error`].
pub(super) fn body_value(b: &mut Binder, f: &Function, call: &FuncCallExpr, purpose: Purpose) -> Result<Option<BoundExpr>> {
    analyze_body(b, f, call).map_err(|e| body_error(e, f, purpose))
}

fn analyze_body(b: &mut Binder, f: &Function, call: &FuncCallExpr) -> Result<Option<BoundExpr>> {
    let statements = match &f.sql_body {
        Some(body) => parse_routine_body_in(TypeEnv::database_text(b.env).encoding, &body.sql)?,
        None => parse_in(TypeEnv::database_text(b.env).encoding, &f.body)?,
    };
    let [statement] = statements.as_slice() else { return Ok(None) };
    // PG does not analyze a utility statement here. Binding DDL could ask about this same call again.
    if !is_query_or_dml(statement) {
        return Ok(None);
    }
    // A polymorphic body is analyzed with the types of this call.
    let mut actual = f.clone();
    for (param, arg) in actual.args.iter_mut().filter(|a| is_input(a.mode)).zip(&call.args) {
        param.type_oid = arg.ty.oid;
    }
    let env = b.env;
    // A SQL-standard body keeps the objects it named when the function was created.
    let _stored = f.sql_body.as_ref().map(|body| {
        (env.enter_stored(&body.sql, &body.depends_on), env.enter_stored_casts(body))
    });
    let bound = bind_body_statement(b, &actual, statement, false)?;
    let Some(value) = inlinable_value(f, &bound) else { return Ok(None) };
    let result = call_result(f, value);
    if value.ty.oid == result {
        return Ok(Some(value.clone()));
    }
    let arg = BoundArg::new(value.clone(), None);
    match coerce::try_coerce(b, &arg, TypeId::of(result), CastContext::Assignment, CoercionForm::Implicit)? {
        Some(converted) => Ok(Some(converted)),
        None => {
            let name = |oid: Oid| pgarbor_types::names::display_name(env, oid);
            let message = format!("return type mismatch in function declared to return {}", name(result));
            Err(PgError::new(SqlState(*b"42P13"), message)
                .with_detail(format!("Actual return type is {}.", name(value.ty.oid))))
        }
    }
}

fn is_query_or_dml(statement: &RawStatement) -> bool {
    let Parsed::Ast(ast) = &statement.parsed else { return false };
    matches!(**ast, Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_))
}

/// The type the body's value must have: the declared result, or its own type when that is polymorphic.
fn call_result(f: &Function, value: &BoundExpr) -> Oid {
    if pgarbor_types::registry::is_polymorphic(f.ret) {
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
            ExprKind::Param(_) | ExprKind::Const(_) => true,
            ExprKind::Cast(c) => c.plan.steps.iter().all(|step| match step {
                CastStep::Func { proc, .. } => builtin_proc(*proc).is_some_and(|p| p.strict),
                _ => true,
            }),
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

/// What the planner puts in place of a call.
pub struct InlinedBody {
    /// `Param(n)` stands for argument `n` of the call.
    pub value: BoundExpr,
    /// Raised while the body was analyzed.
    pub notices: Vec<PgError>,
}

/// The body that replaces `call` of `f`, whose result has type `result`. `ctx` is the context of the calling
/// statement.
pub fn inlined_body(
    ctx: &BindContext,
    f: &Function,
    call: &FuncCallExpr,
    result: TypeId,
    purpose: Purpose,
) -> Result<Option<InlinedBody>> {
    if !is_candidate(f) || !may_execute(ctx, f)? {
        return Ok(None);
    }
    // The body would have to be analyzed with the collation of the call.
    if !matches!(call.input_collation, 0 | oids::DEFAULT_COLLATION) {
        return Ok(None);
    }
    let source = SourceMap::new(&f.body);
    let mut b = Binder::new(ctx, &source);
    let Some(value) = body_value(&mut b, f, call, purpose)? else { return Ok(None) };
    // The result of a call has the collation of the call, not one the body names.
    if value.ty.oid != result.oid || value.collation != 0 || value.explicit_result_collation().is_some() {
        return Ok(None);
    }
    // Positions in the body mean nothing in the calling statement.
    let value = value.transform(&mut |mut e: BoundExpr| {
        if let ExprKind::CoerceToDomain(c) = &mut e.kind {
            c.pos = None;
        }
        Ok(e)
    })?;
    Ok(Some(InlinedBody { value, notices: std::mem::take(&mut b.notices) }))
}

/// Without EXECUTE the call stays, to fail when it runs.
fn may_execute(ctx: &BindContext, f: &Function) -> Result<bool> {
    // By default PUBLIC has it.
    if f.acl.is_none() {
        return Ok(true);
    }
    let user = ctx.env.current_user();
    let graph = RoleGraph::build(ctx.env.snapshot(), ctx.env.database())?;
    let acl = effective_acl(AclObject::Function, f.owner, f.acl.as_ref())?;
    Ok(graph.is_superuser(user) || has_privilege(&graph, user, f.owner, &acl, acl_mode::EXECUTE)?)
}
