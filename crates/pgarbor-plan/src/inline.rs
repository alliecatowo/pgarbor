//! Calls of SQL functions replaced by the function's body (PG `inline_function`, called by `simplify_function`).
//! A call in FROM is replaced by the query of the body (PG `inline_set_returning_function`).
//! What the body may be is decided where it is analyzed, in `pgarbor_sql::binder::inline`; here are the rules on the
//! arguments.
use std::cell::RefCell;

use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::binder::inline::{body_error, inlined_body, inlined_query, Purpose};
use pgarbor_sql::binder::inline_builtin::{builtin_with_body, is_builtin_with_body};
use pgarbor_sql::ir::{BoundExpr, ExprKind, FuncCallExpr, OpExpr, RangeFunction};
use pgarbor_sql::binder::context::BindSession;
use pgarbor_sql::BindContext;
use pgarbor_types::catalog_data::{builtin_proc, Volatility};
use pgarbor_types::context::IoConfig;
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::build_query;
use crate::context::{PlanContext, PlannerState};
use crate::logical::LogicalPlan;
use crate::scan_cost::array_length;
use crate::simplify::simplify_node;

/// What analyzing the body of a function takes besides the catalog.
pub struct BodySettings {
    session: BindSession,
    io_config: IoConfig,
    statement_timestamp: i64,
    transform_null_equals: bool,
}

impl From<BindContext<'_>> for BodySettings {
    fn from(c: BindContext<'_>) -> BodySettings {
        BodySettings {
            session: c.session,
            io_config: c.io_config,
            statement_timestamp: c.statement_timestamp,
            transform_null_equals: c.transform_null_equals,
        }
    }
}

/// Gives the settings of the calling statement.
pub type BodySettingsFn<'a> = Box<dyn Fn() -> Result<BodySettings> + 'a>;

/// Inlining of SQL functions in one statement.
#[derive(Default)]
pub struct FunctionInlining<'a> {
    /// `None`: every call is left to the executor.
    settings: Option<BodySettingsFn<'a>>,
    /// The functions whose bodies are in the plan. It depends on them although it calls none of them.
    pub(crate) used: RefCell<Vec<Oid>>,
    /// Those whose bodies are being simplified. A call of one of them stays, or a recursion would not end.
    active: RefCell<Vec<Oid>>,
    /// The calls that stayed for that reason. An expression can be simplified again, which must not unroll it further.
    recursive: RefCell<Vec<FuncCallExpr>>,
}

impl<'a> FunctionInlining<'a> {
    /// The plan depends on `function`, whose call was folded away. PG notes none for a call in an inlined body.
    pub(crate) fn note_folded(&self, function: Oid) {
        if self.active.borrow().is_empty() {
            self.used.borrow_mut().push(function);
        }
    }

    pub fn new(settings: impl Fn() -> Result<BodySettings> + 'a) -> FunctionInlining<'a> {
        FunctionInlining { settings: Some(Box::new(settings)), ..FunctionInlining::default() }
    }
}

/// What replaces an operator whose function is written in SQL (built-in such as `text || anynonarray`,
/// or a user-defined SQL operator function), as [`simplify_call`] does.
pub(crate) fn simplify_operator(ctx: &PlanContext, op: &OpExpr, result: TypeId, collation: Oid) -> Result<Option<BoundExpr>> {
    let call = if op.op.proc < FIRST_NORMAL_OID {
        if !is_builtin_with_body(op.op.proc) {
            return Ok(None);
        }
        let Some(proc) = builtin_proc(op.op.proc) else { return Ok(None) };
        FuncCallExpr {
            func: proc.oid,
            name: proc.name.to_string(),
            args: op.args.clone(),
            variadic: false,
            retset: false,
            volatility: proc.volatility,
            strict: proc.strict,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: op.op.collation,
            packed_arg: false,
            written_args: None,
        }
    } else {
        let Some(f) = ctx.env.snapshot().function(op.op.proc) else { return Ok(None) };
        if f.retset {
            return Ok(None);
        }
        FuncCallExpr {
            func: f.oid,
            name: f.name.clone(),
            args: op.args.clone(),
            variadic: false,
            retset: false,
            volatility: f.volatility.to_types(),
            strict: f.strict,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: op.op.collation,
            packed_arg: false,
            written_args: None,
        }
    };
    simplify_call(ctx, &call, result, collation)
}

/// What replaces a call of a function written in SQL with simplified arguments, simplified itself.
pub(crate) fn simplify_call(ctx: &PlanContext, call: &FuncCallExpr, result: TypeId, collation: Oid) -> Result<Option<BoundExpr>> {
    if call.retset || result.oid == oids::RECORD {
        return Ok(None);
    }
    if call.func < FIRST_NORMAL_OID {
        // Those of constants are computed by now, natively.
        let wanted = is_builtin_with_body(call.func);
        return if wanted { inline(ctx, call, result, collation, Purpose::Inline) } else { Ok(None) };
    }
    if call.strict && call.args.iter().any(|a| matches!(a.as_const(), Some(Datum::Null))) {
        return Ok(Some(BoundExpr::constant(Datum::Null, result)));
    }
    // PostgreSQL runs an IMMUTABLE function on constants while it plans. A body that does not give a constant here is
    // left to the executor.
    if call.volatility == Volatility::Immutable && call.args.iter().all(|a| a.as_const().is_some()) {
        return Ok(inline(ctx, call, result, collation, Purpose::Evaluate)?.filter(|e| e.as_const().is_some()));
    }
    inline(ctx, call, result, collation, Purpose::Inline)
}

fn bind_context<'c>(ctx: &'c PlanContext, settings: BodySettings) -> BindContext<'c> {
    BindContext {
        env: ctx.env,
        session: settings.session,
        io_config: settings.io_config,
        statement_timestamp: settings.statement_timestamp,
        declared_params: Vec::new(),
        transform_null_equals: settings.transform_null_equals,
    }
}

/// The query that takes the place of `funcs` in FROM, planned (PG `inline_set_returning_function`). `None` if they are
/// called.
pub(crate) fn plan_range_function(st: &mut PlannerState, funcs: &[RangeFunction]) -> Result<Option<LogicalPlan>> {
    let [RangeFunction { expr: BoundExpr { kind: ExprKind::FuncCall(call), .. }, columns }] = funcs else { return Ok(None) };
    let ctx = st.ctx;
    let functions = &ctx.functions;
    let Some(settings) = functions.settings.as_ref().filter(|_| call.func >= FIRST_NORMAL_OID && call.retset) else {
        return Ok(None);
    };
    if functions.active.borrow().contains(&call.func) {
        return Ok(None);
    }
    let Some(f) = ctx.env.snapshot().function(call.func) else { return Ok(None) };
    let mut call = call.clone();
    for arg in &mut call.args {
        *arg = simplify_node(ctx, arg.clone())?;
        // It would be computed for each row, or more than once.
        if arg.volatility() == Volatility::Volatile || arg.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))) {
            return Ok(None);
        }
    }
    let Some(body) = inlined_query(&bind_context(ctx, settings()?), f, &call, columns)? else { return Ok(None) };
    st.depends_on_role |= body.depends_on_role;
    ctx.notices.borrow_mut().extend(body.notices);
    functions.active.borrow_mut().push(call.func);
    let planned = build_query(st, &body.query);
    functions.active.borrow_mut().pop();
    let mut used = functions.used.borrow_mut();
    if !used.contains(&call.func) {
        used.push(call.func);
    }
    planned.map(Some)
}

fn inline(
    ctx: &PlanContext,
    call: &FuncCallExpr,
    result: TypeId,
    collation: Oid,
    purpose: Purpose,
) -> Result<Option<BoundExpr>> {
    let Some(settings) = &ctx.functions.settings else { return Ok(None) };
    if ctx.functions.recursive.borrow().contains(call) {
        return Ok(None);
    }
    if ctx.functions.active.borrow().contains(&call.func) {
        ctx.functions.recursive.borrow_mut().push(call.clone());
        return Ok(None);
    }
    let builtin = builtin_with_body(ctx.env, call.func);
    let Some(f) = builtin.as_ref().or_else(|| ctx.env.snapshot().function(call.func)) else { return Ok(None) };
    let bind = bind_context(ctx, settings()?);
    let Some(body) = inlined_body(&bind, f, call, result, collation, purpose)? else { return Ok(None) };
    if !arguments_fit(ctx, &body.value, &call.args) {
        return Ok(None);
    }
    let value = put_arguments(body.value, &call.args)?;
    // The body can be an argument alone, with a collation of its own.
    if value.collation != collation {
        return Ok(None);
    }
    ctx.notices.borrow_mut().extend(body.notices);
    ctx.functions.active.borrow_mut().push(call.func);
    let simplified = simplify_node(ctx, value);
    ctx.functions.active.borrow_mut().pop();
    let simplified = simplified.map_err(|e| body_error(e, f, purpose))?;
    let mut used = ctx.functions.used.borrow_mut();
    if builtin.is_none() && !used.contains(&call.func) {
        used.push(call.func);
    }
    Ok(Some(simplified))
}

/// An argument the body uses more than once is computed that often, so it must be cheap and always the same. None may
/// refer to the CASE around the call.
fn arguments_fit(ctx: &PlanContext, body: &BoundExpr, args: &[BoundExpr]) -> bool {
    let mut uses = vec![0usize; args.len()];
    body.walk(&mut |e| {
        if let ExprKind::Param(n) = &e.kind {
            if let Some(count) = (*n as usize).checked_sub(1).and_then(|i| uses.get_mut(i)) {
                *count += 1;
            }
        }
        true
    });
    let has = |arg: &BoundExpr, wanted: fn(&ExprKind) -> bool| arg.any(&mut |e: &BoundExpr| wanted(&e.kind));
    args.iter().zip(uses).all(|(arg, uses)| {
        let once = uses <= 1
            || (operator_calls(ctx, arg) <= 10.0
                && arg.volatility() != Volatility::Volatile
                && !has(arg, |k| matches!(k, ExprKind::SubLink(_) | ExprKind::SubPlan(_))));
        once && !has(arg, |k| matches!(k, ExprKind::CaseTestValue))
    })
}

/// The cost of `arg` in calls of a cheap operator (PG `cost_qual_eval`).
fn operator_calls(ctx: &PlanContext, arg: &BoundExpr) -> f64 {
    let mut calls = 0.0;
    arg.walk(&mut |e| {
        calls += match &e.kind {
            ExprKind::Op(_) | ExprKind::DistinctFrom(_) | ExprKind::NullIf(_) | ExprKind::Cast(_) => 1.0,
            // `SupportRequestCost` of the test library: two operators' worth.
            ExprKind::FuncCall(f) if crate::planner_support::has_test_support(ctx.env, f.func) => 2.0,
            ExprKind::FuncCall(f) => ctx.env.snapshot().function(f.func).map_or(1.0, |f| f64::from(f.cost)),
            ExprKind::ScalarArrayOp(s) => array_length(&s.right) * 0.5,
            _ => 0.0,
        };
        true
    });
    calls
}

/// `body` with argument `n` of the call for `Param(n)`. The parameters of the arguments are those of the statement.
fn put_arguments(body: BoundExpr, args: &[BoundExpr]) -> Result<BoundExpr> {
    if let ExprKind::Param(n) = &body.kind {
        let arg = (*n as usize).checked_sub(1).and_then(|i| args.get(i));
        return arg.cloned().ok_or_else(|| PgError::internal(format!("the body of a function has no parameter {n}")));
    }
    body.map_children(&mut |child| put_arguments(child, args))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::PlanOptions;
    use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::OpRef;

    #[test]
    fn simplify_operator_inlines_user_defined_sql_operator() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let f = Function {
            oid: 0,
            name: "my_int4_eq".into(),
            namespace: 2200,
            owner: 10,
            language: 14, // sql
            kind: FuncKind::Function,
            volatility: FuncVolatility::Immutable,
            strict: true,
            leakproof: false,
            security_definer: false,
            parallel: b's',
            ret: TypeId::BOOL.oid,
            retset: false,
            cost: 100.0,
            rows: 0.0,
            args: vec![
                FuncArg { name: String::new(), type_oid: TypeId::INT4.oid, mode: ArgMode::In, default: None },
                FuncArg { name: String::new(), type_oid: TypeId::INT4.oid, mode: ArgMode::In, default: None },
            ],
            support: 0,
            config: Vec::new(),
            body: "select $1 = $2".into(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        let mut fn_oid = 0;
        let (_res, env) = testing::run(&mut kv, &env, |ddl| {
            fn_oid = ddl.create_function(&f, false)?;
            Ok(())
        })?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: FunctionInlining::new(|| {
                Ok(BodySettings {
                    session: BindSession { database: "postgres".into() },
                    io_config: IoConfig::default(),
                    statement_timestamp: 0,
                    transform_null_equals: false,
                })
            }),
        };
        let op = OpExpr {
            op: OpRef {
                op: fn_oid + 1,
                proc: fn_oid,
                name: "=".into(),
                volatility: Volatility::Immutable,
                strict: true,
                collation: 0,
            },
            args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::INT4)],
        };
        let inlined = simplify_operator(&ctx, &op, TypeId::BOOL, 0)?;
        let Some(BoundExpr { kind: ExprKind::Op(inner), .. }) = inlined else {
            panic!("expected user-defined SQL operator to inline to built-in =, got {inlined:?}");
        };
        assert!(inner.op.proc < FIRST_NORMAL_OID, "expected built-in proc after inlining, got {}", inner.op.proc);
        Ok(())
    }
}
