//! Physical window planning (`window_paths`, `WindowAggNode` construction) extracted from `window`.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound, FrameExclusion, FrameUnits};

use super::{as_window_func, distinct_error, required_keys};
use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan, LogicalWindow};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{FrameSpec, NodeKind, OutCol, PlanNode, SortKeySpec, WindowAggNode, WindowCall};
use crate::subplan;
use crate::wanted::Equal;

/// WindowFunc -> executable call descriptor.
fn window_call(f: &BoundExpr) -> Result<WindowCall> {
    let wf = as_window_func(f)?;
    if wf.distinct {
        return Err(distinct_error());
    }
    Ok(WindowCall {
        func: wf.func,
        name: wf.name.clone(),
        args: wf.args.clone(),
        is_agg: wf.is_agg,
        star: wf.star,
        filter: wf.filter.as_deref().cloned(),
        ignore_nulls: wf.ignore_nulls,
        result_type: f.ty,
        arg_types: wf.args.iter().map(|a| a.ty).collect(),
    })
}

/// A frame bound with its offset computed, if it is constant.
fn constant_offset(st: &mut PlannerState, bound: &FrameBound) -> Result<FrameBound> {
    Ok(match bound {
        FrameBound::Preceding(e) => FrameBound::Preceding(crate::simplify::simplify_expr(st, e.clone())?),
        FrameBound::Following(e) => FrameBound::Following(crate::simplify::simplify_expr(st, e.clone())?),
        other => other.clone(),
    })
}

/// The paths of a `LogicalWindow` (PG `create_one_window_path`).
pub(crate) fn window_paths(st: &mut PlannerState, lp: &LogicalPlan, w: &LogicalWindow, goal: Goal) -> Result<Rel> {
    // Required input order: partition keys then ORDER BY keys. Sort only when the input does not
    // already provide it.
    let wanted = required_keys(&w.partition_by, &w.order_by, &Equal::in_rows_of(&w.input)).0;
    let input = crate::upper::paths(st, &w.input, goal.ordered(wanted, false))?;
    let (required, partition_by) = required_keys(&w.partition_by, &w.order_by, &input.equal);
    let rows = input.cheapest()?.rows;
    let width = f64::from(crate::cost::output_width(&lp.out));
    let window = Rc::new(Window::of(w, partition_by));
    let mut out = input.next();
    for path in &input.paths {
        let Some(sorted) = crate::upper::in_order(st, &w.input, &input, path, &required, None)? else { continue };
        let est = crate::optimizer::planner::cost_windowagg(
            st,
            &crate::optimizer::planner::WindowCostSpec {
                lp: &w.input,
                funcs: &w.funcs,
                partition_by: &w.partition_by,
                order_by: &w.order_by,
                units: w.units,
                end: &w.end,
            },
            sorted.disabled,
            sorted.cost,
            rows,
        )?;
        let window = Rc::clone(&window);
        let keys = required.clone();
        let made = sorted.above(st, est.cost, move |st, input| {
            let input = subplan::compute_keys(st, input, keys.iter().map(|k| &k.expr))?;
            window.node(st, input)
        });
        out.add(Path { width, disabled: est.disabled_nodes, ..made });
    }
    Ok(out)
}

/// A [`LogicalWindow`] without its input.
struct Window {
    name: String,
    partition_by: Vec<BoundExpr>,
    order_by: Vec<SortKeySpec>,
    units: FrameUnits,
    start: FrameBound,
    end: FrameBound,
    exclusion: FrameExclusion,
    frame_is_default: bool,
    between: bool,
    funcs: Vec<BoundExpr>,
    run_condition: Vec<BoundExpr>,
    /// The run conditions of the windows below, which the topmost window filters by.
    below: Vec<BoundExpr>,
    top: bool,
}

impl Window {
    fn of(w: &LogicalWindow, partition_by: Vec<BoundExpr>) -> Window {
        // PG `create_window_paths`: the topmost window checks what ends the ones below, as their rows are
        // passed on to it.
        let mut below = Vec::new();
        if w.top {
            let mut node = &w.input;
            while let LogicalNode::Window(lower) = &node.node {
                below.splice(0..0, lower.run_condition.iter().cloned());
                node = &lower.input;
            }
        }
        Window {
            name: w.name.clone(),
            partition_by,
            run_condition: w.run_condition.clone(),
            below,
            top: w.top,
            order_by: w.order_by.clone(),
            units: w.units,
            start: w.start.clone(),
            end: w.end.clone(),
            exclusion: w.exclusion,
            frame_is_default: w.frame_is_default,
            between: w.between,
            funcs: w.funcs.clone(),
        }
    }

    fn node(&self, st: &mut PlannerState, input: PlanNode) -> Result<PlanNode> {
        let w = self;
        let mut calls = Vec::with_capacity(w.funcs.len());
        for f in &w.funcs {
            calls.push(window_call(&subplan::process_parts_over(st, &input.vars, f.clone())?)?);
        }
        let mut out = input.out.clone();
        for f in &w.funcs {
            let wf = as_window_func(f)?;
            out.push(OutCol { name: wf.name.clone(), ty: f.ty });
        }
        let mut vars = input.vars.clone();
        vars.extend(w.funcs.iter().cloned());
        let ordering = input.ordering.clone();

        let mut condition = |conds: &[BoundExpr]| -> Result<Option<BoundExpr>> {
            let mut all = Vec::with_capacity(conds.len());
            for c in conds {
                // The window function is the column computed here; only the value it is compared with is
                // planned.
                let mut c = c.clone();
                if let ExprKind::Op(o) = &mut c.kind {
                    for arg in o.args.iter_mut().filter(|a| !matches!(a.kind, ExprKind::WindowFunc(_))) {
                        *arg = subplan::process_sublinks_over(st, &vars, arg.clone())?;
                    }
                }
                all.push(c);
            }
            Ok((!all.is_empty()).then(|| BoundExpr::and_all(all)))
        };
        let run_condition = condition(&w.run_condition)?;
        let filter = condition(&w.below)?;

        let start = frame_bound(st, &w.start)?;
        let start = constant_offset(st, &start)?;
        let end = frame_bound(st, &w.end)?;
        let end = constant_offset(st, &end)?;
        let node = WindowAggNode {
            input,
            partition_by: w.partition_by.clone(),
            order_by: w.order_by.clone(),
            frame: FrameSpec {
                units: w.units,
                start,
                end,
                exclusion: w.exclusion,
                is_default: w.frame_is_default,
                between: w.between,
            },
            window_name: w.name.clone(),
            funcs: calls,
            run_condition,
            filter,
            top: w.top,
        };
        let mut result = st.new_node(NodeKind::WindowAgg(Box::new(node)), out);
        result.vars = vars;
        result.ordering = ordering;
        Ok(result)
    }
}

/// A frame bound whose offset may hold sub-selects. An offset is evaluated without an input row, so it
/// cannot read a column the input computed for an equal key.
fn frame_bound(st: &mut PlannerState, bound: &FrameBound) -> Result<FrameBound> {
    let mut offset = |e: &BoundExpr| subplan::process_sublinks_over(st, &[], e.clone());
    Ok(match bound {
        FrameBound::Preceding(e) => FrameBound::Preceding(offset(e)?),
        FrameBound::Following(e) => FrameBound::Following(offset(e)?),
        other => other.clone(),
    })
}
