//! Conditions that read no relation are checked once, above the joins (PG pseudoconstant quals, `create_gating_plan`).
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan};

/// Whether `e` reads no row of its own level and gives the same answer however often it is asked. The levels above are
/// parameters here. Constants are left to the folding of dummy relations.
pub(crate) fn is_gate(e: &BoundExpr) -> bool {
    let reads_a_row = e.any(&mut |x: &BoundExpr| {
        matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0)
            || matches!(
                x.kind,
                ExprKind::InputRef(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::SubPlan(_) | ExprKind::SubLink(_)
            )
    });
    !reads_a_row && !matches!(e.kind, ExprKind::Const(_)) && !crate::cte::expr_volatile(e)
}

/// `plan` behind the gates.
pub(crate) fn gated(plan: LogicalPlan, quals: Vec<BoundExpr>) -> LogicalPlan {
    if quals.is_empty() {
        return plan;
    }
    let (vars, out, rels, level) = (plan.vars.clone(), plan.out.clone(), plan.rels.clone(), plan.level);
    let node = LogicalNode::Filter(Box::new(LogicalFilter { input: plan, quals }));
    LogicalPlan { node, vars, out, rels, level }
}
