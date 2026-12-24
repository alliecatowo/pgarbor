//! The input order that saves aggregates with `ORDER BY` or `DISTINCT` their own sorts (PG
//! `adjust_group_pathkeys_for_groupagg`). The aggregates still sort, which keeps rows that compare equal in input order.

use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::catalog_data::{AggKind, Volatility};

use crate::context::PlannerState;
use crate::logical::LogicalAggregate;
use crate::plan::SortKeySpec;

use super::{sort_expr_spec, key_expr};

/// The keys to sort the input by after the group keys `grouped`: those that serve the most aggregates.
pub(super) fn extra_keys(st: &PlannerState, a: &LogicalAggregate, grouped: &[SortKeySpec]) -> Vec<SortKeySpec> {
    if !st.ctx.options.enable_presorted_aggregate || a.grouping_sets.is_some() {
        return Vec::new();
    }
    let mut waiting: Vec<Vec<SortKeySpec>> = a.aggrefs.iter().filter_map(|e| wanted(st, e, grouped)).collect();
    let mut best: (usize, Vec<SortKeySpec>) = (0, Vec::new());
    while waiting.len() > best.0 {
        let mut keys: Vec<SortKeySpec> = Vec::new();
        let mut served = 0;
        waiting.retain(|other| {
            let shared = keys.iter().zip(other).all(|(x, y)| x == y);
            if served == 0 || shared {
                if other.len() > keys.len() {
                    keys = other.clone();
                }
                served += 1;
                false
            } else {
                true
            }
        });
        if served > best.0 {
            best = (served, keys);
        }
    }
    best.1
}

/// What one aggregate wants beyond the group keys, if it sorts at all and may be served.
fn wanted(st: &PlannerState, e: &BoundExpr, grouped: &[SortKeySpec]) -> Option<Vec<SortKeySpec>> {
    let ExprKind::Aggref(call) = &e.kind else { return None };
    if call.kind != AggKind::Normal || !(call.distinct || !call.order_by.is_empty()) {
        return None;
    }
    // A filter may be there to keep an argument from failing: only plain values are computed for all rows.
    let plain = |mut x: &BoundExpr| {
        while let ExprKind::Cast(cast) = &x.kind {
            if !cast.plan.is_noop() {
                break;
            }
            x = &cast.arg;
        }
        matches!(x.kind, ExprKind::Column(_) | ExprKind::Const(_))
    };
    if call.filter.is_some() && !call.args.iter().all(plain) {
        return None;
    }
    let mut keys: Vec<SortKeySpec> = call.order_by.iter().map(sort_expr_spec).collect();
    if call.distinct {
        for arg in &call.args {
            if !keys.iter().any(|k| k.expr == *arg) {
                keys.push(SortKeySpec { expr: arg.clone(), descending: false, nulls_first: false, collation: 0, using_op: None });
            }
        }
    }
    if keys.iter().any(|k| k.expr.volatility() == Volatility::Volatile || k.expr.contains_sublink()) {
        return None;
    }
    let mut seen: Vec<&BoundExpr> = grouped.iter().map(|k| &k.expr).collect();
    let mut out = Vec::new();
    for key in &keys {
        let value = key_expr(st, &key.expr);
        if !seen.contains(&&key.expr) && value.any(&mut |n: &BoundExpr| matches!(n.kind, ExprKind::Column(_))) {
            out.push(key.clone());
        }
        seen.push(&key.expr);
    }
    Some(out)
}
