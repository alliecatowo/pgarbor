//! What the queries that run once for a query level add to its plan (PostgreSQL `cost_subplan`,
//! `SS_charge_for_initplans`, `cost_ctescan`, `cost_recursive_union`).

use pgarbor_sql::ir::SubLinkKind;

use crate::context::PlannerState;
use crate::cost::{cpu_operator_cost, cpu_tuple_cost};
use crate::plan::{CteBodyPlan, Estimate, PlanNode};

/// Iterations PostgreSQL expects of a recursive query.
const RECURSIONS: f64 = 10.0;

/// The rows the working table of a recursive query is expected to hold, after `seed` rows of the first term.
pub(crate) fn worktable_rows(seed: f64) -> f64 {
    (RECURSIONS * seed).round().max(1.0)
}

/// The estimate of `non_recursive UNION [ALL] recursive`.
pub(crate) fn recursive_union(non_recursive: &Estimate, recursive: &Estimate) -> Estimate {
    let rows = non_recursive.rows + RECURSIONS * recursive.rows;
    let total_cost = non_recursive.total_cost + RECURSIONS * recursive.total_cost + cpu_tuple_cost() * rows;
    Estimate { startup_cost: non_recursive.startup_cost, total_cost, rows, width: non_recursive.width.max(recursive.width) }
}

pub(crate) fn cte_estimate(body: &CteBodyPlan) -> Estimate {
    match body {
        CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => n.est,
        CteBodyPlan::Recursive { non_recursive, recursive, .. } => recursive_union(&non_recursive.est, &recursive.est),
    }
}

/// Count the sub-plan `plan` of a sub-link of this level that reads nothing from around it. A hashed one is
/// filled once, before the first row is tested.
pub(crate) fn note_subplan(st: &mut PlannerState, kind: SubLinkKind, hashed: bool, plan: &Estimate) {
    st.initplan_cost += match kind {
        SubLinkKind::Any | SubLinkKind::All if hashed => plan.total_cost + cpu_operator_cost() * plan.rows,
        SubLinkKind::Any | SubLinkKind::All => 0.0,
        SubLinkKind::Exists => plan.startup_cost + (plan.total_cost - plan.startup_cost) / plan.rows.max(1.0),
        _ => plan.total_cost,
    };
}

/// Plan one query level with `plan` and add what its initplans cost to its topmost node.
pub(crate) fn charged(
    st: &mut PlannerState,
    plan: impl FnOnce(&mut PlannerState) -> pgarbor_common::Result<PlanNode>,
) -> pgarbor_common::Result<PlanNode> {
    let around = std::mem::take(&mut st.initplan_cost);
    let planned = plan(st);
    let own = std::mem::replace(&mut st.initplan_cost, around);
    let mut node = planned?;
    node.est.startup_cost += own;
    node.est.total_cost += own;
    Ok(node)
}
