//! Physical `Parts` builder, degenerate/plain single-group planning, and partial-agg helpers.

use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{oids, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::logical::{LogicalAggregate, LogicalPlan};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{
    AggCall, AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, GatherNode, NodeKind,
    PlanNode, Prop, PropValue, Rollup, SortKeySpec,
};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::subplan;

use super::{agg_call, grouping_mask, key_expr, output_cols, presorted};

/// What an aggregation computes from its input.
#[derive(Clone)]
pub(super) struct Parts {
    /// Of the input.
    pub(super) level: u32,
    pub(super) group_exprs: Vec<BoundExpr>,
    pub(super) grouping_sets: Option<Vec<Vec<usize>>>,
    pub(super) aggrefs: Vec<BoundExpr>,
    pub(super) having: Vec<BoundExpr>,
    pub(super) expected_groups: Vec<f64>,
    pub(super) rollups: Vec<Rollup>,
    pub(super) dependent: Vec<usize>,
    pub(super) key_order: Vec<usize>,
    pub(super) merge_ordered: bool,
    pub(super) part_key_grouped: bool,
    pub(super) full_partitionwise: bool,
}

impl Parts {
    /// The columns of the result, before a mask of the grouping set.
    fn vars(&self) -> Vec<BoundExpr> {
        self.group_exprs.iter().chain(&self.aggrefs).cloned().collect()
    }

    pub(super) fn having(&self, st: &mut PlannerState) -> Result<Option<BoundExpr>> {
        let mut vars = self.vars();
        if self.grouping_sets.is_some() {
            vars.push(grouping_mask());
        }
        let mut having = Vec::with_capacity(self.having.len());
        for h in &self.having {
            having.push(subplan::process_sublinks_over(st, &vars, h.clone())?);
        }
        Ok(crate::qual_order::filter(st, having))
    }

    pub(super) fn node(&self, st: &mut PlannerState, strategy: AggStrategy, input: impl FnOnce(&mut PlannerState) -> Result<PlanNode>) -> Result<PlanNode> {
        let node = self.node_plain(st, strategy, input)?;
        crate::partition_agg::by_partition(st, self.level, node, self.merge_ordered, self.part_key_grouped)
    }

    fn node_plain(&self, st: &mut PlannerState, strategy: AggStrategy, input: impl FnOnce(&mut PlannerState) -> Result<PlanNode>) -> Result<PlanNode> {
        let having = self.having(st)?;
        let child = input(st)?;
        self.over(st, strategy, child, having)
    }

    pub(super) fn node_partial(
        &self,
        st: &mut PlannerState,
        plan: &crate::optimizer::planner::PartialAggPlan,
        input: impl FnOnce(&mut PlannerState) -> Result<PlanNode>,
    ) -> Result<PlanNode> {
        let having = self.having(st)?;
        let child = input(st)?;
        let below_info = std::mem::take(&mut st.below);
        let mut partial = self.over(st, plan.partial_strategy, child, None)?;
        let (group_keys, aggs) = match &mut partial.kind {
            NodeKind::Aggregate(a) => {
                a.split = AggSplit::Partial;
                (a.group_keys.clone(), a.aggs.clone())
            }
            _ => return Err(PgError::internal("partial aggregation node is not an aggregate")),
        };
        partial.est = plan.partial_est;
        if self.full_partitionwise {
            partial.hints.full_part_agg = true;
        }
        let (out, vars, level) = (partial.out.clone(), partial.vars.clone(), partial.level);
        let ordering = plan.merge_order.clone();
        let combine_template = AggregateNode {
            split: AggSplit::Final,
            strategy: plan.final_strategy,
            input: PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()),
            group_keys,
            aggs,
            grouping_sets: None,
            expected_groups: self.expected_groups.clone(),
            rollups: Vec::new(),
            dependent: self.dependent.clone(),
            key_order: self.key_order.clone(),
            having: having.clone(),
        };
        if let Some(rewritten) = crate::partition_agg::split_partial(
            st,
            partial.clone(),
            crate::partition_agg::SplitPartialSpec {
                level: self.level,
                workers: plan.workers,
                merge: &plan.merge_order,
                combine_template: &combine_template,
                having: having.clone(),
                append_aware: below_info.append_aware,
            },
        )? {
            return Ok(rewritten);
        }
        let gather_input = if !plan.merge_order.is_empty() && matches!(plan.partial_strategy, AggStrategy::Hashed) {
            let p_est = partial.est;
            let sort_size = crate::scan_cost::SortSize {
                rows: p_est.rows.max(1.0),
                width: f64::from(p_est.width),
                kept: None,
                memory: st.ctx.options.work_mem,
            };
            let sort_cost = Cost { startup: p_est.total_cost, total: p_est.total_cost }.sorted(sort_size);
            let mut sort_node = st.new_node(
                NodeKind::Sort(Box::new(crate::plan::SortNode {
                    input: partial,
                    keys: plan.merge_order.clone(),
                    limit: None,
                    presorted: 0,
                })),
                out.clone(),
            );
            sort_node.vars = vars.clone();
            sort_node.ordering = ordering.clone();
            sort_node.level = level;
            sort_node.est = Estimate {
                startup_cost: sort_cost.startup,
                total_cost: sort_cost.total,
                rows: p_est.rows,
                width: p_est.width,
            };
            sort_node
        } else {
            partial
        };
        let mut gathered = st.new_node(
            NodeKind::Gather(Box::new(GatherNode {
                input: gather_input,
                workers: plan.workers,
                single_copy: false,
                merge: plan.merge_order.clone(),
                hidden: false,
                serial: below_info.serial,
                append_aware: below_info.append_aware,
            })),
            out.clone(),
        );
        gathered.vars = vars.clone();
        gathered.est = plan.gather_est;
        gathered.ordering = ordering.clone();
        gathered.level = level;
        gathered.props = vec![Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(plan.workers)) }];
        let final_kind = NodeKind::Aggregate(Box::new(AggregateNode { input: gathered, ..combine_template }));
        let mut final_node = st.new_node(final_kind, out);
        final_node.vars = vars;
        final_node.est = plan.final_est;
        final_node.level = level;
        final_node.ordering = if matches!(plan.final_strategy, AggStrategy::Sorted) { ordering } else { Vec::new() };
        Ok(final_node)
    }

    pub(super) fn over(&self, st: &mut PlannerState, strategy: AggStrategy, child: PlanNode, having: Option<BoundExpr>) -> Result<PlanNode> {
        let input = subplan::compute_keys(st, child, self.group_exprs.iter())?;
        let mut aggs: Vec<AggCall> = Vec::with_capacity(self.aggrefs.len());
        for call in &self.aggrefs {
            aggs.push(agg_call(&subplan::process_parts_over(st, &input.vars, call.clone())?)?);
        }
        let level = st.cur_level;
        let out = output_cols(st, level, &self.group_exprs, &self.aggrefs, self.grouping_sets.is_some());
        let mut vars = self.vars();
        // The mask of the grouping set is found by its position. It needs a term all the same, or those of the nodes that
        // add slots to these rows would name the wrong ones.
        if let Some(mask) = out.get(vars.len()) {
            vars.push(BoundExpr::column(0, 0, crate::index::unread_attnum(1), mask.ty));
        }
        let est = input.est;
        let kind = NodeKind::Aggregate(Box::new(AggregateNode {
            split: Default::default(),
            strategy,
            input,
            group_keys: self.group_exprs.iter().map(|g| key_expr(st, g).clone()).collect(),
            aggs,
            grouping_sets: self.grouping_sets.clone(),
            expected_groups: self.expected_groups.clone(),
            rollups: {
                let mut rollups = self.rollups.clone();
                for key in rollups.iter_mut().flat_map(|r| &mut r.keys) {
                    key.expr = key_expr(st, &key.expr).clone();
                }
                rollups
            },
            dependent: self.dependent.clone(),
            key_order: self.key_order.clone(),
            having,
        }));
        let mut node = st.new_node(kind, out);
        node.vars = vars;
        node.est = est;
        Ok(node)
    }
}

/// PG 18.7 `create_degenerate_grouping_paths` (`planner.c:4190`): when there are no aggregates
/// and no `GROUP BY` keys (only `HAVING` and/or empty grouping sets such as `GROUP BY ()`), the
/// FROM clause is discarded and replaced by a `Result` node (or an `Append` of `N` `Result` clones
/// for `N > 1` empty grouping sets), carrying `HAVING` as `one_time_filter` (`join:7528, 7549`).
pub(super) fn plan_degenerate_group(st: &mut PlannerState, lp: &LogicalPlan, a: &LogicalAggregate) -> Result<PlanNode> {
    let mut having = Vec::with_capacity(a.having.len());
    for h in &a.having {
        having.push(subplan::process_sublinks_over(st, &lp.vars, h.clone())?);
    }
    let one_time_filter = crate::qual_order::filter(st, having);
    let exprs = if a.grouping_sets.is_some() {
        vec![BoundExpr::constant(pgarbor_types::Datum::Int8(0), TypeId::INT8)]
    } else {
        Vec::new()
    };
    let width = cost::output_width(&lp.out);
    let single_est = Estimate { startup_cost: 0.0, total_cost: cost::cpu_tuple_cost(), rows: 1.0, width };
    let make_one = |st: &mut PlannerState| {
        let mut node = st.new_node(
            NodeKind::Result(crate::plan::ResultNode {
                exprs: exprs.clone(),
                one_time_filter: one_time_filter.clone(),
                unscanned: Vec::new(),
            }),
            lp.out.clone(),
        );
        node.vars.clone_from(&lp.vars);
        node.est = single_est;
        node
    };
    let nrows = a.grouping_sets.as_ref().map_or(1, Vec::len).max(1);
    if nrows == 1 {
        return Ok(make_one(st));
    }
    let children: Vec<PlanNode> = std::iter::repeat_with(|| make_one(st)).take(nrows).collect();
    let ests: Vec<Estimate> = vec![single_est; nrows];
    let mut node = st.new_node(
        NodeKind::Append(AppendNode { children, ..AppendNode::default() }),
        lp.out.clone(),
    );
    node.vars.clone_from(&lp.vars);
    node.est = cost::cost_node("append", nrows as f64, width, &ests)?;
    Ok(node)
}

/// An aggregation without `GROUP BY`: one row, from all rows of the cheapest input or by one index search for each
/// aggregate.
pub(super) fn plan_one_group(st: &mut PlannerState, a: &LogicalAggregate, goal: Goal) -> Result<PlanNode> {
    let parts = Parts {
        level: a.input.level,
        group_exprs: Vec::new(),
        grouping_sets: a.grouping_sets.clone(),
        aggrefs: a.aggrefs.clone(),
        having: a.having.clone(),
        expected_groups: vec![1.0; a.grouping_sets.as_ref().map_or(1, Vec::len)],
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
        merge_ordered: false,
        part_key_grouped: false,
        full_partitionwise: false,
    };
    let having = parts.having(st)?;
    let extra = presorted::extra_keys(st, a, &[]);
    let (child, input_rel) = if extra.is_empty() {
        let rel = crate::upper::paths(st, &a.input, Goal { fraction: 0.0, ..goal.ordered(Vec::new(), false) })?;
        let best = Rc::clone(rel.cheapest_part(0.0)?);
        (best.build(st)?, Some(rel))
    } else {
        (sorted_input(st, a, Goal { fraction: 0.0, ..goal.ordered(extra.clone(), true) }, &extra)?, None)
    };
    let work = transitions(st, a);
    if let Some(node) = crate::minmax::by_index(st, a, &child, work, having.as_ref())? {
        return Ok(node);
    }
    let input = child.est;
    // The one row comes after all input.
    let cost = Cost { startup: input.startup_cost, total: input.total_cost }.hashed(input.rows.max(1.0), 1.0, 0, work);
    let mut rows = parts.expected_groups.iter().sum::<f64>();
    if let Some(having) = &having {
        rows = clamp_rows(rows * cost::selectivity(having)?);
    }
    let mut node = parts.over(st, AggStrategy::Plain, child, having)?;
    let width = cost::output_width(&node.out);
    node.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width };
    // Consider partial aggregation via PG 18.7 `create_partial_grouping_paths` when parallel mode is active.
    if extra.is_empty() && supports_partial_agg(a) && st.parallel_mode_ok
        && let Some(rel) = input_rel.filter(|r| r.consider_parallel && !r.partial.is_empty()) {
            let mut candidates = Rel::new(false, Rc::clone(&rel.equal));
            let serial_node = node.clone();
            candidates.add(Path::new(st, cost, rows, f64::from(width), move |_| Ok(serial_node.clone())));
            crate::optimizer::planner::add_partial_grouping_paths(
                st,
                &rel,
                &mut candidates,
                &crate::optimizer::planner::GroupingTarget { a, keys: &[], groups: 1.0, width: f64::from(width), work },
                |below, cost, rows, disabled, order, plan| {
                    let parts = Rc::new(parts.clone());
                    let child = below.clone();
                    let path = Path::new(st, cost, rows, f64::from(width), move |st| {
                        parts.node_partial(st, &plan, |st| child.build(st))
                    });
                    Path { order, disabled, safe: false, workers: 0, ..path }
                },
            )?;
            if let Ok(best) = candidates.cheapest() {
                return best.build(st);
            }
        }
    Ok(node)
}

/// The cheapest way to the input of `a` in the order `keys`.
fn sorted_input(st: &mut PlannerState, a: &LogicalAggregate, goal: Goal, keys: &[SortKeySpec]) -> Result<PlanNode> {
    let input = crate::upper::paths(st, &a.input, goal)?;
    let mut out = input.next();
    for path in &input.paths {
        if let Some(sorted) = crate::upper::in_order(st, &a.input, &input, path, keys, None)? {
            out.add(sorted);
        }
    }
    out.cheapest()?.build(st)
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// PG 18.7 `prepagg.c` + `parse_agg.c` (`agg_args_support_sendreceive`): `array_agg_serialize` and
/// `array_agg_deserialize` rely on the input type's send/receive functions, and anonymous `RECORD`
/// (`record_recv`) requires a typmod that `array_agg_deserialize` does not carry. Disable partial/parallel
/// aggregation whenever built-in `array_agg` has an argument of type `RECORD` (including whole-row subquery Vars).
pub(super) fn supports_partial_agg(a: &LogicalAggregate) -> bool {
    !a.aggrefs.iter().any(|e| match &e.kind {
        ExprKind::Aggref(ag) if ag.agg < pgarbor_common::FIRST_NORMAL_OID && ag.name == "array_agg" => {
            ag.args.iter().any(|arg| arg.ty.oid == oids::RECORD)
        }
        _ => false,
    })
}

/// Operators the aggregates evaluate per row.
pub(super) fn transitions(st: &PlannerState, a: &LogicalAggregate) -> f64 {
    let per_row = |e: &BoundExpr| crate::qual_order::per_row(st.ctx.env, &st.subplans, e);
    let of_call = |e: &BoundExpr| match &e.kind {
        ExprKind::Aggref(agg) => 1.0 + agg.args.iter().map(per_row).sum::<f64>(),
        _ => 0.0,
    };
    a.aggrefs.iter().map(of_call).sum()
}
