//! Leaving out the partitions that cannot have rows, with what is only known when a plan runs (PG `execPartition.c`):
//! parameters of the statement and stable functions when the plan starts, values of other parts of the plan whenever
//! the scan of the table starts.

use std::borrow::Cow;
use std::collections::BTreeSet;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::partprune::{PruneCalls, PruneTree};
use pgarbor_plan::plan::{CteBodyPlan, NodeKind, PlanNode};
use pgarbor_plan::Plan;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::eval;
use crate::plfunc::{call_checked_function, FIRST_USER_OID};
use crate::runtime::Executor;

/// Call a user-defined opclass support function without checking EXECUTE privilege (PG asks for none here).
fn call_user_support(
    cx: &mut ExecContext,
    proc: Oid,
    collation: Oid,
    args: [(Datum, TypeId); 2],
    result: TypeId,
) -> Result<Datum> {
    let f = cx
        .se
        .env
        .snapshot()
        .function(proc)
        .cloned()
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for function {proc}")))?;
    let (arg_vals, arg_types): (Vec<Datum>, Vec<TypeId>) = args.into_iter().unzip();
    let shape = crate::plfunc::CallShape { result_type: result, collation, want_set: false, const_args: false };
    call_checked_function(cx, f, arg_vals, arg_types, shape).map(|o| o.into_scalar())
}

/// Steps run before the operators exist.
struct AtStart<'c, 'a>(&'c mut ExecContext<'a>);

impl PruneCalls for AtStart<'_, '_> {
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>> {
        eval::eval_standalone(self.0, e, &[]).map(Some)
    }

    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>> {
        if proc >= FIRST_USER_OID {
            return call_user_support(self.0, proc, collation, args, result).map(Some);
        }
        let call = pgarbor_plan::support_call(&self.0.se.env, proc, collation, args, result);
        eval::eval_standalone(self.0, &call, &[]).map(Some)
    }
}

/// Steps run by the scan itself.
struct InScan<'e, 'r, 'c, 'a>(&'e mut Executor<'r, 'c, 'a>);

impl PruneCalls for InScan<'_, '_, '_, '_> {
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>> {
        eval::eval(self.0, e, &[]).map(Some)
    }

    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>> {
        if proc >= FIRST_USER_OID {
            return call_user_support(&mut *self.0.cx, proc, collation, args, result).map(Some);
        }
        let call = pgarbor_plan::support_call(&self.0.cx.se.env, proc, collation, args, result);
        eval::eval(self.0, &call, &[]).map(Some)
    }
}

/// The children of an `Append` with these scan steps that can have rows now.
pub(crate) fn live_children(ex: &mut Executor, tree: &PruneTree) -> Result<BTreeSet<usize>> {
    let env = ex.cx.se.env.clone();
    let mut out = BTreeSet::new();
    tree.matching(&env, false, &mut InScan(ex), &mut out)?;
    Ok(out)
}

/// `plan` without the subplans that its start steps rule out. A plan that has none is borrowed as it is.
pub(crate) fn at_start<'p>(cx: &mut ExecContext, plan: &'p Plan) -> Result<Cow<'p, Plan>> {
    let roots = std::iter::once(&plan.root)
        .chain(plan.subplans.iter().map(|s| &s.plan))
        .chain(plan.ctes.iter().filter_map(|c| match &c.body {
            CteBodyPlan::Query(node) | CteBodyPlan::Modify(node) => Some(node),
            CteBodyPlan::Recursive { .. } => None,
        }));
    if !roots.into_iter().any(has_start_steps) {
        return Ok(Cow::Borrowed(plan));
    }
    let mut plan = plan.clone();
    let env = cx.se.env.clone();
    let mut calls = AtStart(cx);
    let mut prune = |node: &mut PlanNode| pgarbor_plan::prune_at_start(&env, node, &mut calls);
    prune(&mut plan.root)?;
    for sub in &mut plan.subplans {
        prune(&mut sub.plan)?;
    }
    for cte in &mut plan.ctes {
        if let CteBodyPlan::Query(node) | CteBodyPlan::Modify(node) = &mut cte.body {
            prune(node)?;
        }
    }
    Ok(Cow::Owned(plan))
}

fn has_start_steps(node: &PlanNode) -> bool {
    matches!(&node.kind, NodeKind::Append(a) if a.prune.as_ref().is_some_and(|p| p.any_steps(true)))
        || node.children().into_iter().any(has_start_steps)
}
