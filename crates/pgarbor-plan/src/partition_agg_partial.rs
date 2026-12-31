//! Partition-wise rewrite of a partial aggregate over a multi-level partitioned Append.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode, SortKeySpec, SortNode};
use crate::scan_cost::Cost;

use super::partition_agg_split::{partitions, step, take_append};
use super::{covers, divided, table_of};

/// Options for [`split_partial`].
pub(crate) struct SplitPartialSpec<'a> {
    pub(crate) level: u32,
    pub(crate) workers: u32,
    pub(crate) merge: &'a [SortKeySpec],
    pub(crate) combine_template: &'a AggregateNode,
    pub(crate) having: Option<BoundExpr>,
    pub(crate) append_aware: bool,
}

/// Rewrite a native `Partial HashAggregate` over a partitioned `Append` (inside `Gather Merge`)
/// into per-partition `Finalize GroupAggregate -> Gather Merge -> Sort -> Partial HashAggregate -> [Append]`
/// wrapped in `Append` when `group_keys` matches level 1 (but not all sub-partition levels) and
/// `parallel_setup_cost == 0` (PG 18.7 `partition_aggregate:1207`). Keeping `Partial HashAggregate`
/// directly below `Sort` / `Gather Merge` lets `setrefs.rs` restore `Finalize`'s keys/aggs and `gather.merge`;
/// `parallel::push_partial_agg_into_append` then pushes `Partial HashAggregate` below `Append`
/// (covering `1207` sub-partitions as well as `1281`, `1387`, and `1424`).
pub(crate) fn split_partial(
    st: &mut PlannerState,
    partial: PlanNode,
    spec: SplitPartialSpec<'_>,
) -> Result<Option<PlanNode>> {
    let SplitPartialSpec { level, workers, merge, combine_template, having, append_aware } = spec;
    if !st.ctx.options.enable_partitionwise_aggregate {
        return Ok(None);
    }
    let NodeKind::Aggregate(a) = &partial.kind else { return Ok(None) };
    if a.split != AggSplit::Partial || a.strategy != AggStrategy::Hashed || a.group_keys.is_empty() || a.grouping_sets.is_some() {
        return Ok(None);
    }
    let sub_query = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    if a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())).chain(&a.group_keys).chain(&having).any(sub_query) {
        return Ok(None);
    }
    let Some((append_ref, sort_ref)) = partitions(a) else { return Ok(None) };
    if sort_ref.is_some() || append_ref.children.len() < 2 || append_ref.prune.is_some() || !append_ref.merge.is_empty() {
        return Ok(None);
    }
    let p = &st.ctx.options.parallel;
    let Some(tree) = divided(st, level, &a.group_keys, append_ref).cloned() else { return Ok(None) };
    let per_level1 = !merge.is_empty()
        && p.setup_cost == 0.0
        && covers(st, &a.group_keys, &tree)
        && tree.parts.iter().any(|sub| !sub.parts.is_empty() && !sub.all_covered(st, &a.group_keys));
    if !per_level1 {
        return Ok(None);
    }
    let mut partial = partial;
    let NodeKind::Aggregate(a_mut) = &mut partial.kind else { return Ok(None) };
    let (mut append, _sort_shell, proj_shell) = take_append(a_mut)?;
    let partial_template = a_mut.clone();
    let total_rows: f64 = append.children.iter().map(|c| c.est.rows.max(1.0)).sum::<f64>().max(1.0);
    let groups = combine_template.expected_groups.iter().sum::<f64>().max(1.0);
    let mut divisor = f64::from(workers.max(1));
    if p.leader_participation {
        divisor += (1.0 - 0.3 * divisor).max(0.0);
    }
    let divisor = divisor.max(1.0);
    let keys = partial_template.group_keys.len();
    let work = partial_template.aggs.len() as f64;
    let width = partial.est.width;

    let mut remaining = std::mem::take(&mut append.children);
    let mut branches = Vec::with_capacity(tree.parts.len());
    let mut branch_ests = Vec::with_capacity(tree.parts.len());
    for part in &tree.parts {
        let mut leaves = Vec::new();
        let mut waiting = vec![part];
        while let Some(next) = waiting.pop() {
            waiting.extend(next.parts.iter().rev());
            if next.parts.is_empty()
                && let Some(at) = remaining.iter().position(|s| table_of(s) == Some(next.table)) {
                    leaves.push(remaining.remove(at));
                }
        }
        if leaves.is_empty() {
            continue;
        }
        let leaf_rows: f64 = leaves.iter().map(|l| l.est.rows.max(1.0)).sum();
        let share = (leaf_rows / total_rows).min(1.0);
        let branch_groups = (groups * share).ceil().max(1.0);
        let raw_input = if leaves.len() == 1 {
            let Some(only) = leaves.pop() else { continue };
            only
        } else {
            let ests: Vec<Estimate> = leaves.iter().map(|c| c.est).collect();
            let max_c = ests.iter().map(|e| e.total_cost).fold(0.0_f64, f64::max);
            let sum_c: f64 = ests.iter().map(|e| e.total_cost).sum();
            let pa_rows: f64 = ests.iter().map(|e| e.rows).sum();
            let (leaf_out, leaf_vars) = leaves
                .first()
                .map(|l| (l.out.clone(), l.vars.clone()))
                .unwrap_or_else(|| (Vec::new(), Vec::new()));
            let leaf_width = ests.first().map_or(width, |e| e.width);
            let mut sub_app = st.new_node(
                NodeKind::Append(AppendNode {
                    children: leaves,
                    merge: Vec::new(),
                    rels: Vec::new(),
                    prune: None,
                    removed: 0,
                    partitionwise: false,
                }),
                leaf_out,
            );
            sub_app.vars = leaf_vars;
            sub_app.ordering = Vec::new();
            sub_app.level = partial.level;
            sub_app.est = Estimate {
                startup_cost: ests.iter().map(|e| e.startup_cost).fold(f64::INFINITY, f64::min).min(max_c),
                total_cost: max_c.max(sum_c / divisor),
                rows: pa_rows,
                width: leaf_width,
            };
            sub_app
        };
        let input = match &proj_shell {
            Some(proj) => {
                let mut projected = proj.clone();
                projected.est = Estimate {
                    rows: raw_input.est.rows,
                    startup_cost: raw_input.est.startup_cost,
                    total_cost: raw_input.est.total_cost,
                    width: projected.est.width,
                };
                if let NodeKind::Project(pr) = &mut projected.kind {
                    pr.input = raw_input;
                }
                projected
            }
            None => raw_input,
        };
        let p_in_est = input.est;
        let pg = branch_groups.min(p_in_est.rows.max(1.0));
        let p_cost = step(&p_in_est, AggStrategy::Hashed, p_in_est.rows.max(1.0), pg, keys, work);
        let mut one = partial_template.clone();
        one.expected_groups = vec![pg];
        one.having = None;
        one.input = input;
        let mut branch_partial = st.new_node(NodeKind::Aggregate(one), partial.out.clone());
        branch_partial.vars = partial.vars.clone();
        branch_partial.ordering = Vec::new();
        branch_partial.level = partial.level;
        let p_est = Estimate { startup_cost: p_cost.startup, total_cost: p_cost.total, rows: pg, width };
        branch_partial.est = p_est;

        let total_groups = (p_est.rows * divisor).max(1.0);
        let gm_cost = Cost { startup: p_est.total_cost, total: p_est.total_cost }.sorted(crate::scan_cost::SortSize {
            rows: p_est.rows.max(1.0),
            width: f64::from(width),
            kept: None,
            memory: st.ctx.options.work_mem,
        });
        let gm_total = gm_cost.total + p.setup_cost + p.tuple_cost * total_groups;
        let gather_input = if !merge.is_empty() {
            let mut sort_node = st.new_node(
                NodeKind::Sort(Box::new(SortNode {
                    input: branch_partial,
                    keys: merge.to_vec(),
                    limit: None,
                    presorted: 0,
                })),
                partial.out.clone(),
            );
            sort_node.vars = partial.vars.clone();
            sort_node.ordering = merge.to_vec();
            sort_node.level = partial.level;
            sort_node.est = Estimate {
                startup_cost: gm_cost.startup,
                total_cost: gm_cost.total,
                rows: p_est.rows,
                width,
            };
            sort_node
        } else {
            branch_partial
        };
        let mut gathered = st.new_node(
            NodeKind::Gather(Box::new(crate::plan::GatherNode {
                input: gather_input,
                workers,
                single_copy: false,
                merge: merge.to_vec(),
                hidden: false,
                serial: Vec::new(),
                append_aware,
            })),
            partial.out.clone(),
        );
        gathered.vars = partial.vars.clone();
        gathered.ordering = merge.to_vec();
        gathered.level = partial.level;
        gathered.est = Estimate {
            startup_cost: gm_cost.startup + p.setup_cost,
            total_cost: gm_total,
            rows: total_groups,
            width,
        };
        gathered.props = vec![crate::plan::Prop {
            key: "Workers Planned".to_string(),
            value: crate::plan::PropValue::Int(i64::from(workers)),
        }];
        let f_cost = step(&gathered.est, AggStrategy::Sorted, total_groups, branch_groups, keys, work);
        let mut fin = combine_template.clone();
        fin.split = AggSplit::Final;
        fin.strategy = AggStrategy::Sorted;
        fin.input = gathered;
        fin.expected_groups = vec![branch_groups];
        fin.having.clone_from(&having);
        let mut fin_node = st.new_node(NodeKind::Aggregate(Box::new(fin)), partial.out.clone());
        fin_node.vars = partial.vars.clone();
        fin_node.ordering = merge.to_vec();
        fin_node.level = partial.level;
        fin_node.est = Estimate {
            startup_cost: f_cost.startup,
            total_cost: f_cost.total,
            rows: branch_groups,
            width,
        };
        branch_ests.push(fin_node.est);
        branches.push(fin_node);
    }
    if !remaining.is_empty() || branches.len() < 2 {
        return Ok(None);
    }
    let rows: f64 = branch_ests.iter().map(|e| e.rows).sum();
    let mut top = st.new_node(
        NodeKind::Append(AppendNode {
            children: branches,
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 0,
            partitionwise: true,
        }),
        partial.out.clone(),
    );
    top.vars = partial.vars.clone();
    top.ordering = Vec::new();
    top.level = partial.level;
    top.est = cost::cost_node("append", rows, width, &branch_ests)?;
    Ok(Some(top))
}
