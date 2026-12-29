//! Parallel-safety and hazard analysis for plans and expressions (PG `max_parallel_hazard` /
//! `is_parallel_safe`).

use pgarbor_catalog::model::relation::Persistence;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data::proc_costs::builtin_parallel;
use pgarbor_types::catalog_data::Volatility;

use crate::context::PlannerState;
use crate::plan::{NodeKind, Plan, PlanNode, SubPlanDef};

pub(crate) fn writes_or_locks(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::ModifyTable(_) | NodeKind::LockRows(_) | NodeKind::BindCtes(_))
        || node.children().into_iter().any(writes_or_locks)
}

pub(crate) fn parallel_class(st: &PlannerState<'_>, function: Oid) -> u8 {
    match st.ctx.env.snapshot().function(function) {
        Some(f) if function >= 16384 => f.parallel,
        _ => builtin_parallel(function),
    }
}

/// `proparallel` as `max_parallel_hazard` ranks it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Hazard {
    Safe,
    Restricted,
    Unsafe,
}

pub(crate) fn function_hazard(st: &PlannerState<'_>, function: Oid) -> Hazard {
    match parallel_class(st, function) {
        b's' => Hazard::Safe,
        b'r' => Hazard::Restricted,
        _ => Hazard::Unsafe,
    }
}

fn cast_hazard(st: &PlannerState<'_>, steps: &[CastStep]) -> Hazard {
    let step = |step: &CastStep| match step {
        CastStep::Func { proc, .. } => function_hazard(st, *proc),
        CastStep::ArrayCoerce { elem_plan } => cast_hazard(st, &elem_plan.steps),
        CastStep::DomainCheck { .. } => Hazard::Restricted,
        _ => Hazard::Safe,
    };
    steps.iter().map(step).max().unwrap_or(Hazard::Safe)
}

/// The hazard of what this node of an expression calls itself (`check_functions_in_node`), without its arguments.
pub(crate) fn node_hazard(st: &PlannerState<'_>, x: &BoundExpr) -> Hazard {
    let op = |proc: Oid| function_hazard(st, proc);
    match &x.kind {
        ExprKind::FuncCall(f) => op(f.func),
        ExprKind::Op(o) => op(o.op.proc),
        ExprKind::DistinctFrom(d) => op(d.eq.proc),
        ExprKind::NullIf(n) => op(n.eq.proc),
        ExprKind::ScalarArrayOp(a) => op(a.op.proc),
        ExprKind::RowCompare(r) => r.ops.iter().map(|o| op(o.proc)).max().unwrap_or(Hazard::Safe),
        ExprKind::Cast(c) => cast_hazard(st, &c.plan.steps),
        // The domain's constraints are not looked into (clauses.c).
        ExprKind::CoerceToDomain(_) => Hazard::Restricted,
        _ => Hazard::Safe,
    }
}

/// Whether some expression of the plan calls a parallel unsafe function, which rules out any `Gather`.
pub(crate) fn unsafe_anywhere(st: &PlannerState<'_>, plan: &Plan) -> bool {
    let mut nodes: Vec<&PlanNode> = vec![&plan.root];
    nodes.extend(plan.subplans.iter().map(|def| &def.plan));
    let mut found = false;
    while let Some(node) = nodes.pop() {
        let mut exprs = Vec::new();
        crate::setrefs::collect_exprs(&node.kind, &mut exprs);
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                found |= node_hazard(st, x) == Hazard::Unsafe;
                !found
            });
        }
        nodes.extend(node.children());
    }
    found
}

/// PG `is_parallel_safe`: `e` can be computed in a worker. A value of a row of another query level is only in the leader.
pub(crate) fn is_parallel_safe(st: &PlannerState<'_>, e: &BoundExpr) -> bool {
    let outer = |x: &BoundExpr| match &x.kind {
        ExprKind::Column(c) => c.levels_up > 0,
        ExprKind::OuterRef(_) => true,
        _ => false,
    };
    !e.any(&mut |x| outer(x)) && safe_expr(st, &st.subplans, e)
}

/// Whether a worker can run `node` as a whole.
pub(crate) fn is_node_safe(st: &PlannerState<'_>, node: &PlanNode) -> bool {
    runs_in_worker_with(st, &st.subplans, node)
}

/// Whether a worker can read `table`, and the storage parameter `parallel_workers` of it.
pub(crate) fn table_in_worker(st: &PlannerState<'_>, table: Oid) -> (bool, Option<u32>) {
    let stored = st.ctx.env.snapshot().relation(table).is_some_and(|r| r.kind.has_storage() && r.persistence != Persistence::Temp);
    (stored, crate::parallel::workers_option_for(st, table))
}

/// Whether `node` or any descendant is a `Limit`.
pub(crate) fn contains_limit(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Limit(_)) || node.children().into_iter().any(contains_limit)
}

/// Whether `e` can be computed by any participant: no sub-plan, and only parallel safe functions.
fn safe_expr(st: &PlannerState<'_>, subplans: &[SubPlanDef], e: &BoundExpr) -> bool {
    let mut safe = true;
    e.walk(&mut |x: &BoundExpr| {
        safe &= match &x.kind {
            ExprKind::SubLink(_) => false,
            ExprKind::SubPlan(call) => {
                // Correlated SubPlans receive outer-row params and cannot run safely in workers.
                call.args.is_empty()
                    && subplans.iter().find(|def| def.id == call.plan_id).is_some_and(|def| {
                        if def.volatility == Volatility::Volatile || def.n_params > 0 {
                            return false;
                        }
                        // Deterministic, parallel-safe uncorrelated InitPlans may contain a Gather
                        // (and a Limit when the leader evaluates and broadcasts the value via
                        // `node_gather.rs` `Leader::initplans`).
                        let broadcastable = matches!(
                            def.kind,
                            pgarbor_sql::ir::SubLinkKind::Exists
                                | pgarbor_sql::ir::SubLinkKind::Scalar
                                | pgarbor_sql::ir::SubLinkKind::Row
                                | pgarbor_sql::ir::SubLinkKind::Array
                        );
                        let allow_gather = def.is_initplan && def.n_params == 0 && (!contains_limit(&def.plan) || broadcastable);
                        runs_in_worker_mode(st, subplans, &def.plan, allow_gather)
                    })
            }
            _ => node_hazard(st, x) == Hazard::Safe,
        };
        safe
    });
    safe
}

/// Whether a participant can run the whole subtree.
pub(crate) fn runs_in_worker_with(st: &PlannerState<'_>, subplans: &[SubPlanDef], node: &PlanNode) -> bool {
    runs_in_worker_mode(st, subplans, node, false)
}

fn runs_in_worker_mode(st: &PlannerState<'_>, subplans: &[SubPlanDef], node: &PlanNode, allow_gather: bool) -> bool {
    let stored = |oid: Oid| {
        st.ctx.env.snapshot().relation(oid).is_some_and(|r| r.kind.has_storage() && r.persistence != Persistence::Temp)
    };
    let kind_runs = match &node.kind {
        NodeKind::SeqScan(s) => stored(s.table.oid),
        NodeKind::IndexScan(s) => stored(s.table.oid),
        NodeKind::BitmapHeapScan(s) => stored(s.table.oid),
        NodeKind::Aggregate(a) => a.aggs.iter().all(|c| parallel_class(st, c.agg) == b's'),
        NodeKind::Gather(_) => allow_gather,
        NodeKind::Result(_)
        | NodeKind::BitmapIndexScan(_)
        | NodeKind::BitmapOr(_)
        | NodeKind::BitmapAnd(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::Filter(_)
        | NodeKind::Project(_)
        | NodeKind::ProjectSet(_)
        | NodeKind::NestedLoop(_)
        | NodeKind::HashJoin(_)
        | NodeKind::MergeJoin(_)
        | NodeKind::WindowAgg(_)
        | NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Append(_)
        | NodeKind::Materialize(_)
        | NodeKind::Memoize(_) => true,
        _ => false,
    };
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    kind_runs && exprs.into_iter().all(|e| safe_expr(st, subplans, e)) && node.children().into_iter().all(|c| runs_in_worker_mode(st, subplans, c, allow_gather))
}
