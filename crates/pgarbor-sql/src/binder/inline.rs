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
use super::plhook::is_analyzed;
use super::routine::bind_called_statement;
use super::rule_walk::walk_query;
use super::scope::shift_levels;
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundStatement, CoercionForm, CteBody, DistinctSpec, ExprKind, FuncCallExpr, QueryBody, RangeColumn,
};
use crate::parser::{parse_in, parse_routine_body_in};
use crate::source::SourceMap;

pub(super) const LANG_SQL: Oid = 14;

/// `f` is of the kind PostgreSQL inlines, whatever its body is.
pub(super) fn is_candidate(f: &Function) -> bool {
    f.language == LANG_SQL
        && f.kind == FuncKind::Function
        && !f.retset
        && !f.security_definer
        && f.config.is_empty()
        && f.ret != oids::RECORD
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
pub fn inlinable_value<'s>(f: &Function, statement: &'s BoundStatement, purpose: Purpose) -> Option<&'s BoundExpr> {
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
        // A function that is run has only arguments that are not NULL if it is strict.
        && (!f.strict || matches!(purpose, Purpose::Evaluate) || is_strict_in_all(&target.expr, params));
    fits.then_some(&target.expr)
}

fn is_input(mode: ArgMode) -> bool {
    matches!(mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic)
}

/// The body of `f` as an expression over its parameters, converted to the declared result type. `None` if a call is
/// not replaced by it. Errors have the context of [`body_error`].
pub(super) fn body_value(b: &mut Binder, f: &Function, call: &FuncCallExpr, purpose: Purpose) -> Result<Option<BoundExpr>> {
    analyze_body(b, f, call, purpose).map_err(|e| body_error(e, f, purpose))
}

fn analyze_body(b: &mut Binder, f: &Function, call: &FuncCallExpr, purpose: Purpose) -> Result<Option<BoundExpr>> {
    let Some(bound) = analyze_statement(b, f, call)? else { return Ok(None) };
    // PG evaluates IMMUTABLE constant-arg SQL functions returning composite types at plan time
    // (applying each composite attribute's type/typmod coercion).
    if matches!(purpose, Purpose::Evaluate)
        && is_candidate(f)
        && pgarbor_types::TypeEnv::type_info(b.env, f.ret).is_some_and(|t| t.is_composite())
        && !pgarbor_types::registry::is_polymorphic(f.ret)
        && let Some(row) = composite_eval_row(b, f, &bound)?
    {
        return Ok(Some(row));
    }
    let Some(value) = inlinable_value(f, &bound, purpose) else { return Ok(None) };
    let result = call_result(f, value);
    // A VOID function's body must itself return VOID (PG `check_sql_fn_retval`): a body with another
    // result type is left as a call, not an error.
    if result == oids::VOID && value.ty.oid != oids::VOID {
        return Ok(None);
    }
    if value.ty.oid == result {
        return Ok(Some(value.clone()));
    }
    // PG `check_sql_fn_retval` returns a row-typed result column by column, and `inline_function` does not
    // replace a call that returns a whole row: the call runs the body and checks it then.
    if pgarbor_types::TypeEnv::type_info(b.env, result).is_some_and(|t| t.is_composite()) {
        return Ok(None);
    }
    let arg = BoundArg::new(value.clone(), None);
    match coerce::try_coerce(b, &arg, TypeId::of(result), CastContext::Assignment, CoercionForm::Implicit)? {
        Some(converted) => Ok(Some(converted)),
        None => {
            let env = b.env;
            let name = |oid: Oid| pgarbor_types::names::display_name(env, oid);
            let message = format!("return type mismatch in function declared to return {}", name(result));
            Err(PgError::new(SqlState(*b"42P13"), message)
                .with_detail(format!("Actual return type is {}.", name(value.ty.oid))))
        }
    }
}

/// Build a `Row(...)` expression coerced to composite return type `f.ret` for constant evaluation
/// of a plain single-SELECT SQL function (`Purpose::Evaluate`).
fn composite_eval_row(b: &mut Binder, f: &Function, statement: &BoundStatement) -> Result<Option<BoundExpr>> {
    let BoundStatement::Query(query) = statement else { return Ok(None) };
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
    if !plain {
        return Ok(None);
    }
    let Some(fields) = TypeEnv::composite_fields(b.env, f.ret) else { return Ok(None) };
    let live: Vec<_> = fields.iter().filter(|c| !c.dropped).collect();
    if select.target_list.len() != live.len() {
        return Ok(None);
    }
    if select.target_list.iter().any(|t| t.expr.volatility() > declared_volatility(f)) {
        return Ok(None);
    }
    let mut args = Vec::with_capacity(fields.len());
    let mut names = Vec::with_capacity(fields.len());
    let mut live_iter = select.target_list.iter();
    for field in fields.iter() {
        names.push(field.name.clone());
        if field.dropped {
            args.push(BoundExpr::null(TypeId::INT4));
            continue;
        }
        let Some(target) = live_iter.next() else { return Ok(None) };
        let expr = if has_type(target.expr.ty, field.type_id) {
            target.expr.clone()
        } else {
            let arg = BoundArg::new(target.expr.clone(), None);
            let Some(converted) = coerce::try_coerce(b, &arg, field.type_id, CastContext::Assignment, CoercionForm::Implicit)? else {
                return Ok(None);
            };
            converted
        };
        args.push(expr);
    }
    let row = crate::ir::RowExpr { args, names, explicit_cast: false, join_alias: None, version: None };
    Ok(Some(BoundExpr::new(ExprKind::Row(Box::new(row)), TypeId::of(f.ret))))
}

/// The body of `f` if it is one statement, with the argument types of `call`.
fn analyze_statement(b: &mut Binder, f: &Function, call: &FuncCallExpr) -> Result<Option<BoundStatement>> {
    let statements = match &f.sql_body {
        Some(body) => parse_routine_body_in(TypeEnv::database_text(b.env).encoding, &body.sql)?,
        None => parse_in(TypeEnv::database_text(b.env).encoding, &f.body)?,
    };
    let [statement] = statements.as_slice() else { return Ok(None) };
    if !is_analyzed(&statement.parsed) {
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
    // PG gives a call whose arguments conflict no collation: its parameters have that of their type.
    // A SQL-standard body was analyzed when the function was created, so the caller's collation is not its own.
    let none = f.sql_body.is_some() || call.input_collation == oids::INDETERMINATE_COLLATION;
    let collation = if none { 0 } else { call.input_collation };
    bind_called_statement(b, &actual, statement, false, collation).map(Some)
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
pub(super) fn is_strict_in_all(body: &BoundExpr, params: usize) -> bool {
    let mut strict = true;
    let mut seen = vec![false; params];
    body.walk(&mut |e| {
        strict &= match &e.kind {
            // PostgreSQL does not count `CURRENT_DATE` and its like among the calls that are not strict.
            ExprKind::Param(_) | ExprKind::Column(_) | ExprKind::Const(_) | ExprKind::SqlValue(_) => true,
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

/// The body that replaces `call` of `f`, whose result has type `result` and collation `collation`. `ctx` is the context of the calling
/// statement.
pub fn inlined_body(
    ctx: &BindContext,
    f: &Function,
    call: &FuncCallExpr,
    result: TypeId,
    collation: Oid,
    purpose: Purpose,
) -> Result<Option<InlinedBody>> {
    if !is_candidate(f) || !may_execute(ctx, f)? {
        return Ok(None);
    }
    let source = SourceMap::new(&f.body);
    let mut b = Binder::new(ctx, &source);
    let Some(value) = body_value(&mut b, f, call, purpose)? else { return Ok(None) };
    // PG `check_sql_fn_retval`: a result that is still a pseudo-type (`anyarray` when the argument is `anyarray`)
    // is not a value a SQL function can return. `void` and `record` are pseudo-types it does accept.
    if ![oids::VOID, oids::RECORD].contains(&result.oid)
        && pgarbor_types::TypeEnv::type_info(b.env, result.oid).is_some_and(|t| t.is_pseudo())
    {
        let name = pgarbor_types::names::display_name(b.env, result.oid);
        let e = PgError::new(SqlState(*b"42P13"), format!("return type {name} is not supported for SQL functions"));
        return Err(body_error(e, f, purpose));
    }
    // The result of a call has the collation of the call, not one the body names.
    if value.ty.oid != result.oid || value.collation != collation || value.explicit_result_collation().is_some() {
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

/// The query that replaces a call in FROM.
pub struct InlinedQuery {
    pub query: BoundQuery,
    /// The body was bound for the current role ([`super::context::BindOutput::depends_on_role`]).
    pub depends_on_role: bool,
    /// Raised while the body was analyzed.
    pub notices: Vec<PgError>,
}

/// The query that replaces `call` of `f` as the only function of a FROM item with these `columns` (PG
/// `inline_set_returning_function`). The arguments of the call are in it already, at the level they have there. The
/// caller has checked that they are the same whenever they are computed. `ctx` is the context of the calling statement.
pub fn inlined_query(
    ctx: &BindContext,
    f: &Function,
    call: &FuncCallExpr,
    columns: &[RangeColumn],
) -> Result<Option<InlinedQuery>> {
    let candidate = f.language == LANG_SQL
        && f.kind == FuncKind::Function
        && f.retset
        && !f.strict
        && !matches!(f.volatility, FuncVolatility::Volatile)
        && f.ret != oids::VOID
        && !f.security_definer
        && f.config.is_empty()
        && f.args.iter().filter(|a| is_input(a.mode)).count() == call.args.len()
        && matches!(call.input_collation, 0 | oids::DEFAULT_COLLATION);
    if !candidate || !may_execute(ctx, f)? {
        return Ok(None);
    }
    let source = SourceMap::new(&f.body);
    let mut b = Binder::new(ctx, &source);
    let context = |e| body_error(e, f, Purpose::Inline);
    let Some(BoundStatement::Query(query)) = analyze_statement(&mut b, f, call).map_err(context)? else { return Ok(None) };
    let mut query = *query;
    if query.ctes.iter().any(|c| matches!(c.body, CteBody::Modify(_))) || !returns(&mut b, f, &mut query, columns).map_err(context)? {
        return Ok(None);
    }
    walk_query(&mut query, 1, &mut |e, depth| {
        if let ExprKind::CoerceToDomain(c) = &mut e.kind {
            // Positions in the body mean nothing in the calling statement.
            c.pos = None;
        }
        let ExprKind::Param(n) = &e.kind else { return Ok(false) };
        let arg = (*n as usize).checked_sub(1).and_then(|i| call.args.get(i));
        let arg = arg.ok_or_else(|| PgError::internal(format!("the body of a function has no parameter {n}")))?;
        *e = shift_levels(arg.clone(), depth)?;
        Ok(true)
    })?;
    Ok(Some(InlinedQuery { query, depends_on_role: b.depends_on_role.get(), notices: std::mem::take(&mut b.notices) }))
}

/// Convert the output of `query` to the types of `columns` (PG `check_sql_fn_retval`). `false` if that takes more than
/// a conversion of its target list; whoever runs the call then finds what is wrong, if anything.
///
/// When `columns` contains dropped attributes, or when coercion is needed over `ORDER BY` / `DISTINCT`, wrap `query`
/// in an outer `SELECT` over a `"*SELECT*"` subquery matching PG `check_sql_stmt_retval` (`upper_tlist_nontrivial`),
/// emitting `NULL::int4` placeholders for dropped columns so attribute positions match the composite type descriptor.
fn returns(b: &mut Binder, f: &Function, query: &mut BoundQuery, columns: &[RangeColumn]) -> Result<bool> {
    let types = query.output_types();
    let live_count = columns.iter().filter(|c| !c.dropped).count();
    if types.len() != live_count {
        return Ok(false);
    }
    let has_dropped = live_count != columns.len();
    if !has_dropped && types.iter().zip(columns).all(|(ty, column)| has_type(*ty, column.ty)) {
        return Ok(true);
    }
    // What is sorted or compared is the value before the conversion.
    let sorted = !query.order_by.is_empty();
    let in_place = !has_dropped
        && !sorted
        && matches!(&query.body, QueryBody::Select(select) if matches!(select.distinct, DistinctSpec::None) && select.target_list.len() == columns.len());
    if in_place {
        let QueryBody::Select(select) = &mut query.body else { return Ok(false) };
        for (i, ((target, column), output)) in select.target_list.iter_mut().zip(columns).zip(&mut query.output).enumerate() {
            if has_type(target.expr.ty, column.ty) {
                continue;
            }
            let arg = BoundArg::new(target.expr.clone(), None);
            let converted = coerce::try_coerce(b, &arg, column.ty, CastContext::Assignment, CoercionForm::Implicit)?;
            let Some(converted) = converted else {
                if f.ret == oids::RECORD {
                    let from_name = pgarbor_types::names::display_name(b.env, target.expr.ty.oid);
                    let to_name = pgarbor_types::names::display_name(b.env, column.ty.oid);
                    return Err(PgError::new(SqlState(*b"42P13"), "return type mismatch in function declared to return record")
                        .with_detail(format!("Final statement returns {from_name} instead of {to_name} at column {}.", i + 1)));
                }
                return Ok(false);
            };
            output.ty = converted.ty;
            target.expr = converted;
        }
        return Ok(true);
    }
    if !matches!(&query.body, QueryBody::Select(_) | QueryBody::SetOp(_)) {
        return Ok(false);
    }
    // Wrap `query` in an outer SELECT reading from subquery RTE "*SELECT*" (PG `check_sql_stmt_retval`).
    let inner_output = query.output.clone();
    let mut seen_names: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let sub_cols: Vec<RangeColumn> = inner_output
        .iter()
        .map(|o| {
            let mut name = o.name.clone();
            if let Some(count) = seen_names.get(&name).copied() {
                let mut next = count + 1;
                while seen_names.contains_key(&format!("{name}_{next}")) {
                    next += 1;
                }
                seen_names.insert(name.clone(), next);
                name = format!("{name}_{next}");
            }
            seen_names.insert(name.clone(), 0);
            RangeColumn { name, ty: o.ty, dropped: false, mark: Default::default() }
        })
        .collect();
    let mut target_list = Vec::with_capacity(columns.len());
    let mut output = Vec::with_capacity(columns.len());
    let mut live_idx = 0usize;
    for col in columns {
        if col.dropped {
            let expr = BoundExpr::constant(pgarbor_types::Datum::Null, TypeId::INT4);
            target_list.push(crate::ir::TargetEntry { expr, name: String::new(), junk: false, origin: None });
            output.push(crate::ir::OutputColumn { name: col.name.clone(), ty: TypeId::INT4, origin: None });
            continue;
        }
        let Some(inner_col) = inner_output.get(live_idx) else { return Ok(false) };
        let attnum = i16::try_from(live_idx + 1).map_err(|_| PgError::internal("too many function output columns"))?;
        live_idx += 1;
        let var = BoundExpr::column(0, 1, attnum, inner_col.ty);
        let expr = if has_type(inner_col.ty, col.ty) {
            var
        } else {
            let arg = BoundArg::new(var, None);
            let Some(converted) = coerce::try_coerce(b, &arg, col.ty, CastContext::Assignment, CoercionForm::Implicit)? else {
                if f.ret == oids::RECORD {
                    let from_name = pgarbor_types::names::display_name(b.env, inner_col.ty.oid);
                    let to_name = pgarbor_types::names::display_name(b.env, col.ty.oid);
                    return Err(PgError::new(SqlState(*b"42P13"), "return type mismatch in function declared to return record")
                        .with_detail(format!("Final statement returns {from_name} instead of {to_name} at column {live_idx}.")));
                }
                return Ok(false);
            };
            converted
        };
        target_list.push(crate::ir::TargetEntry { expr: expr.clone(), name: String::new(), junk: false, origin: None });
        output.push(crate::ir::OutputColumn { name: col.name.clone(), ty: expr.ty, origin: None });
    }
    let inner = std::mem::replace(
        query,
        BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(BoundSelect::empty())),
            output: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        },
    );
    let mut outer_sel = BoundSelect::empty();
    outer_sel.range_table.push(crate::ir::RangeEntry {
        kind: crate::ir::RangeKind::Subquery { query: Box::new(inner) },
        alias: "*SELECT*".to_string(),
        written_alias: false,
        columns: sub_cols,
        lateral: false,
        visible: true,
        access: Default::default(),
    });
    outer_sel.from.push(crate::ir::FromItem::Range(1));
    outer_sel.target_list = target_list;
    query.body = QueryBody::Select(Box::new(outer_sel));
    query.output = output;
    Ok(true)
}

/// Whether a value of type `ty` is one of `column` as it is, its type modifier included (`numeric(4,2)` of a named
/// composite result rounds).
fn has_type(ty: TypeId, column: TypeId) -> bool {
    ty.oid == column.oid && (column.typmod < 0 || ty.typmod == column.typmod)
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
