//! Partial and serial grouping/aggregation path planning split from `planner.rs`.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::super::costsize::{
    cost_agg, cost_group, gather_merge_cost, get_parallel_divisor, AggClauseCosts, AggCostParams, AggInputCost,
    QualCost,
};
use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::logical::LogicalAggregate;
use crate::parallel;
use crate::paths::{Path, Rel};
use crate::plan::{AggStrategy, Estimate, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

// ---------------------------------------------------------------------------------------------
// Grouping / aggregation (PG planner.c:4006, 7340, 7577, 7930, 8012)
// ---------------------------------------------------------------------------------------------

/// PG `can_partial_agg` (src/backend/optimizer/plan/planner.c:8012).
///
/// Determines whether partial grouping and/or aggregation is possible and executor-safe.
pub(crate) fn can_partial_agg(st: &PlannerState, a: &LogicalAggregate) -> bool {
    if a.aggrefs.is_empty() && a.group_exprs.is_empty() {
        return false;
    }
    if a.grouping_sets.is_some() {
        return false;
    }
    let has_correlated = |e: &BoundExpr| {
        let mut found = false;
        e.walk(&mut |x: &BoundExpr| {
            found |= matches!(&x.kind, ExprKind::SubPlan(call) if !call.args.is_empty())
                || matches!(&x.kind, ExprKind::SubLink(_));
            !found
        });
        found
    };
    if a.group_exprs.iter().chain(&a.aggrefs).chain(&a.having).any(has_correlated) {
        return false;
    }
    if a.group_exprs.iter().any(|e| !parallel::is_parallel_safe(st, e)) {
        return false;
    }
    if a.having.iter().any(|e| !parallel::is_parallel_safe(st, e)) {
        return false;
    }
    for call in &a.aggrefs {
        let ExprKind::Aggref(ag) = &call.kind else { return false };
        if ag.distinct
            || !ag.order_by.is_empty()
            || !ag.direct_args.is_empty()
            || !parallel::agg_combinable(st, ag.agg, &ag.name)
            || parallel::parallel_class(st, ag.agg) != b's'
        {
            return false;
        }
        if ag.args.iter().chain(ag.filter.iter().map(|f| f.as_ref())).any(|e| !parallel::is_parallel_safe(st, e)) {
            return false;
        }
    }
    true
}

/// PG `is_degenerate_grouping` (src/backend/optimizer/plan/planner.c:4168).
pub(crate) fn is_degenerate_grouping(a: &LogicalAggregate) -> bool {
    (!a.having.is_empty() || a.grouping_sets.is_some()) && a.aggrefs.is_empty() && a.group_exprs.is_empty()
}

/// Metadata for a planner-chosen partial aggregation candidate (before `Finalize` and `Gather`).
#[derive(Clone)]
pub(crate) struct PartialAggChoice {
    pub input: Path,
    pub partial_strategy: AggStrategy,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
    pub workers: u32,
    pub is_merge: bool,
    pub merge_order: Vec<SortKeySpec>,
    pub disabled: u32,
}

/// PG `gather_grouping_paths` (src/backend/optimizer/plan/planner.c:7930).
///
/// Chooses `Gather`, `Gather Merge` when `Sort` sits below `Partial GroupAggregate`, and
/// `Gather Merge -> Sort -> Partial HashAggregate` when a hashed partial path is unsorted
/// (`SortOp::take_partial` passes partial aggregate states through while keeping stats aligned).
///
/// Each entry in `partials` is `(raw_input_path, partial_strategy, partial_est, disabled, order, has_sort_below)`
/// so `raw_input_path` retains its true scan/join estimate when built below `Partial`.
pub(crate) fn gather_grouping_paths(
    st: &PlannerState,
    partials: Vec<(Path, AggStrategy, Estimate, u32, Vec<SortKeySpec>, bool)>,
) -> Vec<PartialAggChoice> {
    let p = &st.ctx.options.parallel;
    if partials.is_empty() || p.workers_per_gather == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(partials.len() * 2);
    for (raw_input, partial_strategy, partial_est, partial_disabled, order, has_sort_below) in partials {
        let workers = raw_input.workers;
        if workers == 0 {
            continue;
        }
        let total_groups = clamp_rows(partial_est.rows * get_parallel_divisor(st, workers));
        // Unordered Gather over partial aggregate.
        let g_startup = partial_est.startup_cost + p.setup_cost;
        let g_total = g_startup + (partial_est.total_cost - partial_est.startup_cost) + p.tuple_cost * total_groups;
        let gather_est = Estimate {
            startup_cost: g_startup,
            total_cost: g_total,
            rows: total_groups,
            width: partial_est.width,
        };
        out.push(PartialAggChoice {
            input: raw_input.clone(),
            partial_strategy,
            partial_est,
            gather_est,
            workers,
            is_merge: false,
            merge_order: Vec::new(),
            disabled: partial_disabled,
        });
        // Gather Merge when Sort sits below Partial GroupAggregate.
        if has_sort_below && !order.is_empty() {
            let p_cost = Cost { startup: partial_est.startup_cost, total: partial_est.total_cost };
            let (disabled, gm_cost) = gather_merge_cost(st, workers, total_groups, partial_disabled, p_cost);
            let gm_est = Estimate {
                startup_cost: gm_cost.startup,
                total_cost: gm_cost.total,
                rows: total_groups,
                width: partial_est.width,
            };
            out.push(PartialAggChoice {
                input: raw_input,
                partial_strategy,
                partial_est,
                gather_est: gm_est,
                workers,
                is_merge: true,
                merge_order: order,
                disabled,
            });
        } else if partial_strategy == AggStrategy::Hashed && !order.is_empty() {
            // Gather Merge -> Sort -> Partial HashAggregate (`agg::build_partial` and
            // `partition_agg::split_partial` materialize the Sort node).
            let sort_size = crate::scan_cost::SortSize {
                rows: partial_est.rows.max(1.0),
                width: f64::from(partial_est.width),
                kept: None,
                memory: st.ctx.options.work_mem,
            };
            let sorted_cost = Cost { startup: partial_est.total_cost, total: partial_est.total_cost }.sorted(sort_size);
            let sort_disabled = partial_disabled + u32::from(!st.ctx.options.enable_sort);
            let (disabled, gm_cost) = gather_merge_cost(st, workers, total_groups, sort_disabled, sorted_cost);
            let gm_est = Estimate {
                startup_cost: gm_cost.startup,
                total_cost: gm_cost.total,
                rows: total_groups,
                width: partial_est.width,
            };
            out.push(PartialAggChoice {
                input: raw_input,
                partial_strategy,
                partial_est,
                gather_est: gm_est,
                workers,
                is_merge: true,
                merge_order: order,
                disabled,
            });
        }
    }
    out
}

/// Build an [`AggClauseCosts`] summary from per-row aggregate transition work.
pub(crate) fn agg_clause_costs(work: f64) -> AggClauseCosts {
    AggClauseCosts {
        trans_cost: QualCost { startup: 0.0, per_tuple: work * cpu_operator_cost() },
        final_cost: QualCost::default(),
        transition_space: 0.0,
    }
}

/// Grouping parameters for [`create_partial_grouping_paths`].
pub(crate) struct PartialGroupingSpec<'a> {
    pub a: &'a LogicalAggregate,
    pub keys: &'a [SortKeySpec],
    pub groups: f64,
    pub width: f64,
    pub partial_costs: &'a AggClauseCosts,
    pub can_sort: bool,
    pub can_hash: bool,
}

/// PG `create_partial_grouping_paths` (src/backend/optimizer/plan/planner.c:7577).
///
/// Builds partial aggregate candidates over `input.partial` (hashed, sorted, or plain) and
/// applies [`gather_grouping_paths`] to produce gathered partial-state candidates ready for
/// `AggSplit::Final`.
pub(crate) fn create_partial_grouping_paths(
    st: &PlannerState,
    input: &Rel,
    spec: &PartialGroupingSpec<'_>,
) -> Result<Vec<PartialAggChoice>> {
    let PartialGroupingSpec {
        a,
        keys,
        groups,
        width,
        partial_costs: agg_partial_costs,
        can_sort,
        can_hash,
    } = *spec;
    if !input.consider_parallel || input.partial.is_empty() || !can_partial_agg(st, a) {
        return Ok(Vec::new());
    }
    let cheapest_partial = &input.partial[0];
    let worker_input_rows = cheapest_partial.rows.max(1.0);
    let divisor = get_parallel_divisor(st, cheapest_partial.workers);
    let partial_groups = if a.group_exprs.is_empty() {
        1.0
    } else {
        (groups / divisor).max(1.0).min(worker_input_rows)
    };
    let num_group_cols = keys.len();
    let num_trans = a.aggrefs.len();
    let mut partials: Vec<(Path, AggStrategy, Estimate, u32, Vec<SortKeySpec>, bool)> = Vec::new();

    if can_sort {
        for path in &input.partial {
            let given = input.equal.presorted(&path.order, keys);
            if keys.is_empty() {
                let est = cost_agg(
                    st,
                    &AggCostParams {
                        strategy: AggStrategy::Plain,
                        mixed: false,
                        aggcosts: Some(agg_partial_costs),
                        num_group_cols: 0,
                        num_groups: 1.0,
                        num_trans,
                        quals: &[],
                    },
                    AggInputCost {
                        disabled_nodes: path.disabled,
                        cost: path.cost,
                        tuples: path.rows.max(1.0),
                        width: path.width,
                    },
                )?;
                let partial_est = Estimate {
                    startup_cost: est.cost.startup,
                    total_cost: est.cost.total,
                    rows: 1.0,
                    width: width as u32,
                };
                partials.push((Path::clone(path), AggStrategy::Plain, partial_est, est.disabled_nodes, Vec::new(), false));
            } else if given == keys.len() || Rc::ptr_eq(path, cheapest_partial) {
                let sorted = if given == keys.len() {
                    Path::clone(path)
                } else {
                    crate::upper::sort_path(
                        st,
                        &a.input,
                        path,
                        keys,
                        if st.ctx.options.enable_incremental_sort { given } else { 0 },
                        None,
                    )?
                };
                let est = cost_agg(
                    st,
                    &AggCostParams {
                        strategy: AggStrategy::Sorted,
                        mixed: false,
                        aggcosts: Some(agg_partial_costs),
                        num_group_cols,
                        num_groups: partial_groups,
                        num_trans,
                        quals: &[],
                    },
                    AggInputCost {
                        disabled_nodes: sorted.disabled,
                        cost: sorted.cost,
                        tuples: sorted.rows.max(1.0),
                        width: sorted.width,
                    },
                )?;
                let has_sort = given != keys.len();
                let partial_est = Estimate {
                    startup_cost: est.cost.startup,
                    total_cost: est.cost.total,
                    rows: partial_groups,
                    width: width as u32,
                };
                partials.push((sorted, AggStrategy::Sorted, partial_est, est.disabled_nodes, keys.to_vec(), has_sort));
            }
        }
    }

    if can_hash && !keys.is_empty() {
        let est = cost_agg(
            st,
            &AggCostParams {
                strategy: AggStrategy::Hashed,
                mixed: false,
                aggcosts: Some(agg_partial_costs),
                num_group_cols,
                num_groups: partial_groups,
                num_trans,
                quals: &[],
            },
            AggInputCost {
                disabled_nodes: cheapest_partial.disabled,
                cost: cheapest_partial.cost,
                tuples: worker_input_rows,
                width: cheapest_partial.width,
            },
        )?;
        let partial_est = Estimate {
            startup_cost: est.cost.startup,
            total_cost: est.cost.total,
            rows: partial_groups,
            width: width as u32,
        };
        partials.push((Path::clone(cheapest_partial), AggStrategy::Hashed, partial_est, est.disabled_nodes, keys.to_vec(), false));
    }

    Ok(gather_grouping_paths(st, partials))
}

/// Native two-phase parallel aggregate specification passed to `add_partial_grouping_paths` builders.
#[derive(Clone)]
pub(crate) struct PartialAggPlan {
    pub partial_strategy: AggStrategy,
    pub final_strategy: AggStrategy,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
    pub final_est: Estimate,
    pub workers: u32,
    pub merge_order: Vec<SortKeySpec>,
}

/// Grouping target metadata for [`add_partial_grouping_paths`].
pub(crate) struct GroupingTarget<'a> {
    pub a: &'a LogicalAggregate,
    pub keys: &'a [SortKeySpec],
    pub groups: f64,
    pub width: f64,
    pub work: f64,
}

/// PG `create_grouping_paths` / `add_paths_to_grouping_rel` (src/backend/optimizer/plan/planner.c:4006, 7340).
///
/// Adds finalized native parallel two-phase grouping paths (`Partial -> Gather [Merge] -> Final`).
pub(crate) fn add_partial_grouping_paths(
    st: &PlannerState,
    input: &Rel,
    out: &mut Rel,
    target: &GroupingTarget<'_>,
    make_native: impl Fn(&Path, Cost, f64, u32, Vec<SortKeySpec>, PartialAggPlan) -> Path,
) -> Result<()> {
    let GroupingTarget { a, keys, groups, width, work } = *target;
    let can_sort = !a.group_exprs.is_empty() || keys.is_empty();
    let can_hash = !keys.is_empty() && st.ctx.options.enable_hashagg;
    let partial_costs = agg_clause_costs(work);
    let final_costs = agg_clause_costs(a.aggrefs.len() as f64);
    let spec = PartialGroupingSpec { a, keys, groups, width, partial_costs: &partial_costs, can_sort, can_hash };
    let choices = create_partial_grouping_paths(st, input, &spec)?;
    for choice in choices {
        let gather_cost = Cost {
            startup: choice.gather_est.startup_cost,
            total: choice.gather_est.total_cost,
        };
        let mut strategies = Vec::with_capacity(2);
        if keys.is_empty() {
            strategies.push(AggStrategy::Plain);
        } else {
            if can_hash && !(choice.is_merge && choice.partial_strategy == AggStrategy::Hashed) {
                strategies.push(AggStrategy::Hashed);
            }
            if can_sort && choice.is_merge {
                strategies.push(AggStrategy::Sorted);
            }
        }
        for final_strategy in strategies {
            let final_est = cost_agg(
                st,
                &AggCostParams {
                    strategy: final_strategy,
                    mixed: false,
                    aggcosts: Some(&final_costs),
                    num_group_cols: keys.len(),
                    num_groups: groups,
                    num_trans: a.aggrefs.len(),
                    quals: &a.having,
                },
                AggInputCost {
                    disabled_nodes: choice.disabled,
                    cost: gather_cost,
                    tuples: choice.gather_est.rows.max(1.0),
                    width,
                },
            )?;
            let est = Estimate {
                startup_cost: final_est.cost.startup,
                total_cost: final_est.cost.total,
                rows: final_est.rows,
                width: width as u32,
            };
            let merge_order = if choice.is_merge { choice.merge_order.clone() } else { Vec::new() };
            let order = if final_strategy == AggStrategy::Sorted { merge_order.clone() } else { Vec::new() };
            let plan = PartialAggPlan {
                partial_strategy: choice.partial_strategy,
                final_strategy,
                partial_est: choice.partial_est,
                gather_est: choice.gather_est,
                final_est: est,
                workers: choice.workers,
                merge_order,
            };
            out.add(make_native(&choice.input, final_est.cost, final_est.rows, final_est.disabled_nodes, order, plan));
        }
    }
    Ok(())
}

/// Grouping parameters for [`cost_serial_grouping`].
pub(crate) struct SerialGroupingSpec<'a> {
    pub a: &'a LogicalAggregate,
    pub strategy: AggStrategy,
    pub num_group_cols: usize,
    pub groups: f64,
    pub work: f64,
    pub having: &'a [BoundExpr],
}

/// Helper used by `create_grouping_paths` to price serial sorted/hashed grouping paths via PG 18.7
/// `cost_agg` / `cost_group`.
pub(crate) fn cost_serial_grouping(
    st: &PlannerState,
    spec: &SerialGroupingSpec<'_>,
    input: AggInputCost,
) -> Result<super::super::costsize::UpperCost> {
    let SerialGroupingSpec { a, strategy, num_group_cols, groups, work, having } = *spec;
    if a.aggrefs.is_empty() && strategy == AggStrategy::Sorted {
        cost_group(st, num_group_cols, groups, having, input.disabled_nodes, input.cost, input.tuples)
    } else {
        let costs = agg_clause_costs(work);
        cost_agg(
            st,
            &AggCostParams {
                strategy,
                mixed: false,
                aggcosts: Some(&costs),
                num_group_cols,
                num_groups: groups,
                num_trans: a.aggrefs.len(),
                quals: having,
            },
            input,
        )
    }
}
