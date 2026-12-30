//! Physical path selection for `LogicalAggregate` (`aggregate_paths` and grouping-set dispatch).

use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk::walk_query;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::anon_record::has_key_shape;
use pgarbor_types::{compare, oids, TypeEnv, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::join_size;
use crate::logical::{LogicalAggregate, LogicalPlan};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{AggStrategy, Estimate, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::wanted::Equal;

use super::parts::{plan_degenerate_group, plan_one_group, supports_partial_agg, transitions, Parts};
use super::{presorted, rollup, useless};

struct GroupedPathCtx<'a> {
    a: &'a LogicalAggregate,
    input: &'a Rel,
    goal: &'a Goal,
    deciding: &'a [BoundExpr],
    keys: &'a [SortKeySpec],
    extra: &'a [SortKeySpec],
    parts: &'a Rc<Parts>,
    input_rows: f64,
    groups: f64,
    rows: f64,
    width: f64,
    work: f64,
    test: f64,
    only_hashed: bool,
    hashable: bool,
    ordered_aggregates: bool,
    merge_ordered: bool,
    part_key_grouped: bool,
    full_partitionwise: bool,
    all_covered_partitionwise: bool,
}

/// The paths of a `LogicalAggregate` (module docs "Physical choice", PG `add_paths_to_grouping_rel`).
pub(crate) fn aggregate_paths(st: &mut PlannerState, lp: &LogicalPlan, a: &LogicalAggregate, goal: Goal) -> Result<Rel> {
    if a.group_exprs.is_empty() {
        let node = if crate::optimizer::planner::is_degenerate_grouping(a) {
            plan_degenerate_group(st, lp, a)?
        } else {
            plan_one_group(st, a, goal)?
        };
        return Ok(Rel::of_node(st, node, Rc::default()));
    }
    let env: &dyn TypeEnv = st.ctx.env;
    let mut hashable = true;
    let mut hash_only = false;
    for g in &a.group_exprs {
        if compare::is_hash_only(env, g.ty)? {
            hash_only = true;
        } else if !compare::is_orderable(env, g.ty)? {
            return Err(no_equality_error(env, g.ty));
        }
        hashable &= compare::is_hashable(env, g.ty)? && !matches!(g.ty.oid, oids::BIT | oids::VARBIT);
    }
    // Streaming grouping delimits groups with the comparison operators, which ignore a record's
    // declared column types; hashing keys such a record by them.
    let shaped_record = a.group_exprs.iter().any(|g| g.ty.oid == oids::RECORD && has_key_shape(env, g.ty));
    let only_hashed = shaped_record || hash_only;
    // PostgreSQL does not hash when an aggregate sorts its input or removes duplicates from it (`numOrderedAggs`).
    let ordered_aggregates = a.aggrefs.iter().any(|e| match &e.kind {
        ExprKind::Aggref(a) => a.distinct || !a.order_by.is_empty(),
        _ => false,
    });
    if a.grouping_sets.is_some() {
        // A set with a key that cannot be sorted needs a hash table (PG `consider_groupingsets_paths`).
        if ordered_aggregates {
            for set in a.grouping_sets.iter().flatten() {
                if set.iter().filter_map(|&i| a.group_exprs.get(i)).any(|g| compare::is_hash_only(env, g.ty).unwrap_or(false)) {
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "could not implement GROUP BY")
                        .with_detail("Some of the datatypes only support hashing, while others only support sorting."));
                }
            }
        }
        return grouping_set_paths(st, lp, a, goal, shaped_record, ordered_aggregates);
    }

    // One of several keys that are always equal tells the groups apart.
    let equal = Equal::in_rows_of(&a.input);
    let dependent = useless::dependent_keys(st, a);
    let deciding: Vec<BoundExpr> =
        a.group_exprs.iter().enumerate().filter(|(i, _)| !dependent.contains(i)).map(|(_, e)| e.clone()).collect();
    let distinct = equal.distinct(&deciding);
    // Single-row/uncorrelated-scalar-sublink keys need no sort when there are no aggregates (PG `groupingsets:2363`).
    let single_scalar_key = a.aggrefs.is_empty()
        && a.grouping_sets.is_none()
        && distinct.len() == 1
        && match &distinct[0].kind {
            ExprKind::SubLink(sl) if sl.kind == pgarbor_sql::ir::SubLinkKind::Scalar => {
                let mut outer = false;
                let mut q = (*sl.subquery).clone();
                let _ = walk_query(&mut q, 0, &mut |e, depth| {
                    if matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth) {
                        outer = true;
                    }
                    Ok(false)
                });
                !outer
            }
            _ => false,
        };
    let keys = if single_scalar_key { Vec::new() } else { group_sort_keys(&distinct, &goal.order_by) };
    // PostgreSQL drops the keys that are always equal to others from the grouping itself.
    // A key equal to a constant is in no group clause (`make_pathkeys_for_sortclauses_extended`, `remove_redundant`);
    // it can be all of them, which leaves groups that are told apart by nothing.
    let dependent: Vec<usize> = if distinct.is_empty() && only_hashed {
        dependent
    } else {
        (0..a.group_exprs.len())
            .filter(|&i| !distinct.contains(&&a.group_exprs[i]) || a.group_exprs[..i].contains(&a.group_exprs[i]))
            .collect()
    };
    let extra = presorted::extra_keys(st, a, &keys);
    let wanted = if only_hashed { Vec::new() } else { keys.iter().chain(&extra).cloned().collect() };
    let input = crate::upper::paths(st, &a.input, goal.ordered(wanted, true))?;
    let input_rows = input.cheapest()?.rows.max(1.0);
    // Estimate groups over equivalence-class-deduplicated keys (`distinct`), matching PG 18.7
    // `estimate_num_groups` so redundant join-equal columns (e.g. `GROUP BY t1.c, t2.c` with
    // `t1.c = t2.c`) do not multiply cardinalities (`partition_join:1941`).
    let distinct_exprs: Vec<BoundExpr> = distinct.iter().map(|e| (*e).clone()).collect();
    let expected_groups = vec![join_size::groups(st, &a.input, &distinct_exprs, input_rows)?.0];
    let groups = expected_groups.iter().sum::<f64>();
    let mut rows = groups;
    let mut test = 0.0;
    for h in &a.having {
        rows = clamp_rows(rows * cost::selectivity(h)?);
        test += crate::qual_order::per_row(st.ctx.env, &st.subplans, h);
    }
    let work = transitions(st, a);
    let width = f64::from(cost::output_width(&lp.out));
    let merge_ordered = !goal.order.is_empty()
        && goal.order.len() <= keys.len()
        && goal.order.iter().zip(&keys).all(|(o, k)| equal.presorted(std::slice::from_ref(k), std::slice::from_ref(o)) == 1);
    let part_key_grouped = st.ctx.options.enable_partitionwise_aggregate
        && crate::partition_agg::can_split_logical(a)
        && crate::partition_agg::key_is_partition_key(st, &a.input, &a.group_exprs);
    let full_partitionwise = st.ctx.options.enable_partitionwise_aggregate
        && crate::partition_agg::can_split_logical(a)
        && crate::partition_agg::key_is_non_nullable_partition_key(st, &a.input, &a.group_exprs);
    let all_covered_partitionwise = full_partitionwise && crate::partition_agg::is_all_covered(st, &a.input, &a.group_exprs);
    let parts = Rc::new(Parts {
        level: a.input.level,
        group_exprs: a.group_exprs.clone(),
        grouping_sets: a.grouping_sets.clone(),
        aggrefs: a.aggrefs.clone(),
        having: a.having.clone(),
        expected_groups,
        rollups: Vec::new(),
        dependent,
        key_order: Vec::new(),
        merge_ordered,
        part_key_grouped,
        full_partitionwise,
    });
    let mut out = input.next();
    let ctx = GroupedPathCtx {
        a,
        input: &input,
        goal: &goal,
        deciding: &deciding,
        keys: &keys,
        extra: &extra,
        parts: &parts,
        input_rows,
        groups,
        rows,
        width,
        work,
        test,
        only_hashed,
        hashable,
        ordered_aggregates,
        merge_ordered,
        part_key_grouped,
        full_partitionwise,
        all_covered_partitionwise,
    };
    add_grouped_paths(st, &ctx, &mut out)?;
    add_partial_grouped_paths(st, &ctx, &mut out)?;
    Ok(out)
}

fn add_grouped_paths(st: &mut PlannerState, ctx: &GroupedPathCtx<'_>, out: &mut Rel) -> Result<()> {
    let GroupedPathCtx {
        a,
        input,
        goal,
        keys,
        extra,
        parts,
        input_rows,
        groups,
        rows,
        width,
        work,
        test,
        only_hashed,
        hashable,
        ordered_aggregates,
        merge_ordered,
        part_key_grouped,
        full_partitionwise,
        ..
    } = *ctx;
    // The conditions on the groups are evaluated for each.
    let tested = |cost: Cost| Cost { total: cost.total + test * cost::cpu_operator_cost() * groups, ..cost };
    let grouped = |st: &PlannerState, below: &Path, strategy: AggStrategy, cost: Cost, order: Vec<SortKeySpec>| {
        // The keys in the sequence in which they are sorted by or, for a hash table, wanted.
        let sequence = if order.is_empty() { keys } else { order.as_slice() };
        let mut key_order: Vec<usize> = Vec::with_capacity(parts.group_exprs.len());
        for key in sequence {
            if let Some(i) = parts.group_exprs.iter().position(|g| key.orders(g))
                && !key_order.contains(&i) {
                    key_order.push(i);
                }
        }
        let left: Vec<usize> = (0..parts.group_exprs.len()).filter(|i| !key_order.contains(i)).collect();
        key_order.extend(left);
        let parts = Rc::new(Parts { key_order, ..(**parts).clone() });
        let input = below.clone();
        let path = Path::new(st, tested(cost), rows, width, move |st| parts.node(st, strategy, |st| input.build(st)));
        Path { order, disabled: below.disabled, ..path }
    };
    let price_split = merge_ordered
        && !full_partitionwise
        && st.ctx.options.enable_partitionwise_aggregate
        && !only_hashed
        && hashable
        && !ordered_aggregates
        && st.ctx.options.enable_hashagg
        && st.ctx.options.enable_sort
        && !keys.is_empty()
        && crate::partition_agg::can_split_logical(a);
    if !only_hashed {
        for path in &input.paths {
            for keys in sequences(st, &input.equal, path, keys, &goal.order_by) {
                let full: Vec<SortKeySpec> = keys.iter().chain(extra).cloned().collect();
                let Some(sorted) = crate::upper::in_order(st, &a.input, input, path, &full, None)? else { continue };
                let (cost, disabled) = if price_split && extra.is_empty() && path.parts.len() >= 2 {
                    let cost = crate::partition_agg::estimate_hash_sort_split(
                        &path.parts,
                        groups,
                        keys.len(),
                        work,
                        sorted.width,
                        part_key_grouped,
                    )?;
                    (cost, path.disabled)
                } else {
                    let est = crate::optimizer::planner::cost_serial_grouping(
                        st,
                        &crate::optimizer::planner::SerialGroupingSpec {
                            a,
                            strategy: AggStrategy::Sorted,
                            num_group_cols: keys.len(),
                            groups,
                            work,
                            having: &a.having,
                        },
                        crate::optimizer::planner::AggInputCost {
                            disabled_nodes: sorted.disabled,
                            cost: sorted.cost,
                            tuples: input_rows,
                            width: sorted.width,
                        },
                    )?;
                    (est.cost, sorted.disabled)
                };
                let mut built = grouped(st, &sorted, AggStrategy::Sorted, cost, full);
                built.disabled = disabled;
                out.add(built);
            }
        }
    }
    if hashable && !ordered_aggregates && !keys.is_empty() || only_hashed {
        let path = input.cheapest()?;
        let (cost, disabled) = if price_split && path.parts.len() >= 2 {
            let cost = crate::partition_agg::estimate_hash_split(
                &path.parts,
                groups,
                keys.len(),
                work,
                path.width,
                part_key_grouped,
            )?;
            (cost, path.disabled)
        } else {
            let est = crate::optimizer::planner::cost_serial_grouping(
                st,
                &crate::optimizer::planner::SerialGroupingSpec {
                    a,
                    strategy: AggStrategy::Hashed,
                    num_group_cols: keys.len(),
                    groups,
                    work,
                    having: &a.having,
                },
                crate::optimizer::planner::AggInputCost {
                    disabled_nodes: path.disabled,
                    cost: path.cost,
                    tuples: input_rows,
                    width: path.width,
                },
            )?;
            (est.cost, est.disabled_nodes)
        };
        let mut hashed = grouped(st, path, AggStrategy::Hashed, cost, Vec::new());
        hashed.disabled = disabled;
        out.add(hashed);
    }
    Ok(())
}

fn add_partial_grouped_paths(st: &mut PlannerState, ctx: &GroupedPathCtx<'_>, out: &mut Rel) -> Result<()> {
    let GroupedPathCtx {
        a,
        input,
        goal,
        deciding,
        keys,
        parts,
        groups,
        rows,
        width,
        work,
        only_hashed,
        ordered_aggregates,
        merge_ordered,
        all_covered_partitionwise,
        ..
    } = *ctx;
    let mut full_pw_wins = false;
    if !only_hashed && !ordered_aggregates && supports_partial_agg(a) && st.parallel_mode_ok && !input.partial.is_empty() {
        let mut partial_out = out.next();
        crate::optimizer::planner::add_partial_grouping_paths(
            st,
            input,
            &mut partial_out,
            &crate::optimizer::planner::GroupingTarget { a, keys, groups, width, work },
            |below, mut cost, rows, disabled, order, mut plan| {
                // PG `create_partial_grouping_paths` estimates distinct groups over a worker's slice
                // of rows rather than dividing `groups` by `divisor`, which keeps high-cardinality
                // ordered grouping (`select_parallel:252`: `GROUP BY stringu1 ORDER BY stringu1`)
                // from picking `Gather Merge -> Sort -> Partial HashAggregate` on a 4x-too-small sort
                // while comparing `Gather` and `Gather Merge` apples-to-apples.
                if !keys.is_empty() && plan.partial_strategy == AggStrategy::Hashed {
                    let worker_rows = below.rows.max(1.0);
                    let real_pg = join_size::groups(st, &a.input, deciding, worker_rows)
                        .map(|(g, _)| g)
                        .unwrap_or(groups)
                        .max(1.0)
                        .min(worker_rows);
                    if real_pg > plan.partial_est.rows * 1.05 {
                        let p = &st.ctx.options.parallel;
                        let mut divisor = f64::from(plan.workers.max(1));
                        if p.leader_participation {
                            divisor += (1.0 - 0.3 * divisor).max(0.0);
                        }
                        let divisor = divisor.max(1.0);
                        let total_groups = (real_pg * divisor).max(1.0);
                        let (g_startup, g_total, f_cost) = if !plan.merge_order.is_empty() {
                            let sorted_cost = Cost {
                                startup: plan.partial_est.total_cost,
                                total: plan.partial_est.total_cost,
                            }
                            .sorted(crate::scan_cost::SortSize {
                                rows: real_pg,
                                width: f64::from(plan.partial_est.width),
                                kept: None,
                                memory: st.ctx.options.work_mem,
                            });
                            let merge_cmp = total_groups * cost::cpu_operator_cost() * f64::from(plan.workers + 1).log2().max(1.0);
                            let gs = sorted_cost.startup + p.setup_cost;
                            let gt = sorted_cost.total + merge_cmp + p.setup_cost + p.tuple_cost * total_groups;
                            let fc = Cost { startup: gs, total: gt }
                                .grouped(total_groups, groups, keys.len(), a.aggrefs.len() as f64, true);
                            (gs, gt, fc)
                        } else {
                            let gs = plan.partial_est.startup_cost + p.setup_cost;
                            let gt = gs + (plan.partial_est.total_cost - plan.partial_est.startup_cost) + p.tuple_cost * total_groups;
                            let fc = Cost { startup: gs, total: gt }
                                .hashed(total_groups, groups, keys.len(), a.aggrefs.len() as f64);
                            (gs, gt, fc)
                        };
                        plan.partial_est.rows = real_pg;
                        plan.gather_est = Estimate {
                            startup_cost: g_startup,
                            total_cost: g_total,
                            rows: total_groups,
                            width: plan.gather_est.width,
                        };
                        plan.final_est = Estimate {
                            startup_cost: f_cost.startup,
                            total_cost: f_cost.total,
                            ..plan.final_est
                        };
                        cost = f_cost;
                    }
                }
                let mut key_order: Vec<usize> = Vec::with_capacity(parts.group_exprs.len());
                let sequence = if order.is_empty() { keys } else { order.as_slice() };
                for key in sequence {
                    if let Some(i) = parts.group_exprs.iter().position(|g| key.orders(g))
                        && !key_order.contains(&i) {
                            key_order.push(i);
                        }
                }
                let left: Vec<usize> = (0..parts.group_exprs.len()).filter(|i| !key_order.contains(i)).collect();
                key_order.extend(left);
                let parts = Rc::new(Parts { key_order, ..(**parts).clone() });
                let child = below.clone();
                let path = Path::new(st, cost, rows, width, move |st| {
                    parts.node_partial(st, &plan, |st| child.build(st))
                });
                Path { order, disabled, safe: false, workers: 0, ..path }
            },
        )?;
        let partial_best_total = partial_out.paths.iter().map(|p| p.cost.total).fold(f64::INFINITY, f64::min);
        // For `partition_aggregate:1312` (`GROUP BY a, b, c` covering every level of a multilevel
        // partitioned table with non-group-key ORDER BY), PG 18.7 runs `Gather Merge -> Sort ->
        // Parallel Append -> [HashAggregate -> Seq Scan]` instead of combining partial states.
        if all_covered_partitionwise
            && !merge_ordered
            && !goal.order.is_empty()
            && st.ctx.options.parallel.append
            && st.ctx.options.parallel.workers_per_gather > 0
            && st.ctx.options.parallel.setup_cost == 0.0
            && !keys.is_empty()
            && let Ok(cheapest) = input.cheapest()
                && cheapest.parts.len() >= 2 {
                    let workers = st
                        .ctx
                        .options
                        .parallel
                        .workers_per_gather
                        .min((cheapest.parts.len() as u32).max(1).ilog2() + 1);
                    let pw_cost = crate::partition_agg::estimate_full_parallel_append(
                        st,
                        &cheapest.parts,
                        crate::partition_agg::ParallelAppendEstimate {
                            groups,
                            output_rows: rows,
                            keys: keys.len(),
                            work,
                            width,
                            workers,
                        },
                    );
                    let sort_overhead = Cost { startup: partial_best_total, total: partial_best_total }.sorted(
                        crate::scan_cost::SortSize {
                            rows: rows.max(1.0),
                            width,
                            kept: None,
                            memory: st.ctx.options.work_mem,
                        },
                    );
                    full_pw_wins = pw_cost.total < sort_overhead.total;
                }
        if !full_pw_wins {
            for p in partial_out.paths {
                out.add(std::rc::Rc::unwrap_or_clone(p));
            }
        }
    }
    Ok(())
}

fn grouping_set_paths(
    st: &mut PlannerState,
    lp: &LogicalPlan,
    a: &LogicalAggregate,
    goal: Goal,
    shaped_record: bool,
    ordered_aggregates: bool,
) -> Result<Rel> {
    let env: &dyn TypeEnv = st.ctx.env;
    let mut keys = rollup::Keys { hash_only: Vec::new(), hashable: Vec::new() };
    for g in &a.group_exprs {
        keys.hash_only.push(shaped_record || compare::is_hash_only(env, g.ty)?);
        keys.hashable.push(compare::is_hashable(env, g.ty)? && !matches!(g.ty.oid, oids::BIT | oids::VARBIT));
    }
    let mut test = 0.0;
    let mut kept = 1.0;
    for h in &a.having {
        kept *= cost::selectivity(h)?;
        test += crate::qual_order::per_row(st.ctx.env, &st.subplans, h);
    }
    let parts = Parts {
        level: a.input.level,
        group_exprs: a.group_exprs.clone(),
        grouping_sets: a.grouping_sets.clone(),
        aggrefs: a.aggrefs.clone(),
        having: a.having.clone(),
        expected_groups: Vec::new(),
        rollups: Vec::new(),
        dependent: st.dependent_group_keys.get(&a.input.level).cloned().unwrap_or_default(),
        key_order: Vec::new(),
        merge_ordered: false,
        part_key_grouped: false,
        full_partitionwise: false,
    };
    let work = transitions(st, a);
    let width = f64::from(cost::output_width(&lp.out));
    rollup::Planning { a, parts, keys, set_groups: Vec::new(), input_rows: 1.0, work, width, test, kept, ordered_aggregates }.paths(st, goal)
}

/// The sequences of the group keys worth a try over `path` (PG `get_useful_group_keys_orderings`): that of the query, the one
/// in which the rows come, and the one in which the groups are wanted.
fn sequences(st: &PlannerState, equal: &Equal, path: &Path, keys: &[SortKeySpec], order_by: &[SortKeySpec]) -> Vec<Vec<SortKeySpec>> {
    let mut out = vec![keys.to_vec()];
    if !st.ctx.options.enable_group_by_reordering {
        return out;
    }
    let incremental = st.ctx.options.enable_incremental_sort;
    for (have, all) in [(path.order.as_slice(), keys.len()), (order_by, order_by.len())] {
        if let Some((other, matched)) = crate::upper::resequenced(equal, have, keys)
            && (incremental || matched == all) && !out.contains(&other) {
                out.push(other);
            }
    }
    out
}

/// Ascending sort keys over the grouping expressions (default NULL placement).
/// Sort keys that put equal `groups` next to each other: first those that `order` begins with, in its directions, if it
/// is an order of the groups (PG `preprocess_groupclause`).
fn group_sort_keys(groups: &[&BoundExpr], order: &[SortKeySpec]) -> Vec<SortKeySpec> {
    let mut keys: Vec<SortKeySpec> =
        order.iter().take_while(|k| k.using_op.is_none() && groups.contains(&&k.expr)).cloned().collect();
    for &g in groups {
        if !keys.iter().any(|k| k.expr == *g) {
            // A grouping expression that `ORDER BY` names anywhere takes its direction (PG `addTargetToGroupList`).
            let asked = order.iter().find(|k| k.using_op.is_none() && k.expr == *g);
            keys.push(asked.cloned().unwrap_or_else(|| {
                SortKeySpec { expr: g.clone(), descending: false, nulls_first: false, collation: 0, using_op: None }
            }));
        }
    }
    keys
}

/// PG error for a grouping key whose type has no equality/ordering support.
fn no_equality_error(env: &dyn TypeEnv, ty: TypeId) -> PgError {
    let name = match env.type_info(ty.oid) {
        Some(info) => info.name.to_string(),
        None => ty.oid.to_string(),
    };
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify an equality operator for type {name}"))
}
