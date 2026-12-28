//! Conditions that read no relation are checked once, above the joins (PG pseudoconstant quals, `create_gating_plan`).
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan};
use crate::plan::SubPlanDef;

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

/// Whether `e` is a pseudoconstant clause involving one or more non-volatile InitPlans (PG `create_scan_plan`
/// gating clauses): it reads no row of level 0 and evaluates once above the scan.
pub(crate) fn is_initplan_gate(subplans: &[SubPlanDef], e: &BoundExpr) -> bool {
    let mut has_initplan = false;
    let mut bad = false;
    e.walk(&mut |x: &BoundExpr| {
        if bad {
            return false;
        }
        match &x.kind {
            ExprKind::Column(c) if c.levels_up == 0 => bad = true,
            ExprKind::InputRef(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::SubLink(_) => bad = true,
            ExprKind::SubPlan(sp) => {
                let no_local_args = sp.args.iter().all(|a| !a.any(&mut |y: &BoundExpr| matches!(&y.kind, ExprKind::Column(c) if c.levels_up == 0)));
                let ok = no_local_args
                    && sp.test.as_ref().is_none_or(|t| !t.any(&mut |y: &BoundExpr| matches!(&y.kind, ExprKind::Column(c) if c.levels_up == 0)))
                    && subplans.get(sp.plan_id as usize).is_some_and(|d| {
                        d.is_initplan && d.volatility != pgarbor_types::catalog_data::Volatility::Volatile
                    });
                if ok {
                    has_initplan = true;
                } else {
                    bad = true;
                }
                return false;
            }
            _ => {}
        }
        !bad
    });
    has_initplan && !bad && !matches!(e.kind, ExprKind::Const(_)) && !crate::cte::expr_volatile(e)
}

/// `plan` behind the gates.
pub(crate) fn gated(plan: LogicalPlan, quals: Vec<BoundExpr>) -> LogicalPlan {
    if quals.is_empty() {
        return plan;
    }
    let (vars, out, rels, level) = (plan.vars.clone(), plan.out.clone(), plan.rels.clone(), plan.level);
    let node = LogicalNode::Filter(Box::new(LogicalFilter { input: plan, quals, above: None }));
    LogicalPlan { node, vars, out, rels, level }
}
