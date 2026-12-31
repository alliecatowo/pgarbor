//! Pre-`setrefs` pushdown of `Partial HashAggregate` below `Parallel Append` inside `Gather [Merge]`.
//!
//! Covers PG 18.7 `partition_aggregate:1207` (sub-partitions), `1281`, `1387`, and `1424`, while
//! keeping `Partial HashAggregate -> Parallel Append` for `partition_aggregate:1463, 1497`
//! (`patype == FULL` with any nonpartial `parallel_workers = 0` partition) and whenever nonpartial
//! scheduling makes pushing more expensive than aggregating above `Parallel Append`.
//!
//! Running before `explain::annotate_plan` and `setrefs::finalize` mirrors
//! [`crate::partition_agg::split_partial`]: clearing `Append::rels` lets
//! `explain_names::name_ranges` naturally skip the parent alias, and EXPLAIN annotation computes
//! `Group Key`, `Output`, and `Sort Key` directly from each pushed-down branch's own alias.

use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode};

#[path = "parallel_post.rs"]
pub(crate) mod parallel_post;

pub(crate) use parallel_post::{
    align_nested_append_aliases, clear_append_rotation, is_simple_agg,
    nested_append_has_distinct_initplans, restore_nested_append_levels,
    split_gather_append_initplans, wrap_partitionwise_simple_agg_sort,
};

/// Push eligible `Partial HashAggregate` nodes beneath `Append` directly inside `Gather [Merge]`.
pub(crate) fn push(st: &PlannerState<'_>, root: &mut PlanNode) {
    if !st.ctx.options.enable_partitionwise_aggregate {
        return;
    }
    push_node(st, root);
}

fn push_node(st: &PlannerState<'_>, node: &mut PlanNode) {
    for child in node.children_mut() {
        push_node(st, child);
    }
    let NodeKind::Gather(g) = &mut node.kind else { return };
    if g.single_copy || !g.append_aware {
        return;
    }
    let target = match &mut g.input.kind {
        NodeKind::Sort(s) if s.limit.is_none() => &mut s.input,
        _ => &mut g.input,
    };
    let Some((is_full_pw, any_nonpartial, per_row_cost, partial_rows, partial_total, app_ref)) =
        inspect_partial_agg_append(st, target)
    else {
        return;
    };
    // PG 18.7 `planner.c:7604, 8382`: for FULL partitionwise aggregation,
    // `create_partial_grouping_paths` skips any child that has no partial path
    // (`parallel_workers = 0`), invalidating partial partitionwise grouping
    // (`partition_aggregate:1463, 1497`).
    if is_full_pw && any_nonpartial {
        target.hints.full_part_agg = false;
        return;
    }
    // When PARTIAL partitionwise aggregation mixes nonpartial and partial children (or all
    // nonpartial), compare parallel-aware Append cost of pushing vs keeping `Partial HashAggregate`
    // above `Append`.
    if any_nonpartial
        && !partial_agg_push_is_cheaper(st, app_ref, g.workers, per_row_cost, partial_rows, partial_total)
    {
        target.hints.full_part_agg = false;
        return;
    }
    let empty_app = || PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
    let mut partial = std::mem::replace(target, empty_app());
    let partial_est = partial.est;
    let partial_level = partial.level;
    let NodeKind::Aggregate(mut agg) = partial.kind else {
        *target = partial;
        return;
    };
    let raw_input = std::mem::replace(&mut agg.input, empty_app());
    let (mut app, proj_shell) = match raw_input.kind {
        NodeKind::Project(mut p) => {
            let below = std::mem::replace(&mut p.input, empty_app());
            let NodeKind::Append(app) = below.kind else {
                p.input = below;
                agg.input = PlanNode { kind: NodeKind::Project(p), ..raw_input };
                partial.kind = NodeKind::Aggregate(agg);
                *target = partial;
                return;
            };
            (
                app,
                Some(PlanNode {
                    kind: NodeKind::Project(p),
                    out: raw_input.out,
                    est: raw_input.est,
                    props: raw_input.props,
                    hints: raw_input.hints,
                    vars: raw_input.vars,
                    ordering: raw_input.ordering,
                    level: raw_input.level,
                }),
            )
        }
        NodeKind::Append(app) => (app, None),
        _ => {
            agg.input = raw_input;
            partial.kind = NodeKind::Aggregate(agg);
            *target = partial;
            return;
        }
    };
    let partial_out = std::mem::take(&mut partial.out);
    let partial_vars = std::mem::take(&mut partial.vars);
    let total_rows: f64 = app.children.iter().map(|c| c.est.rows.max(1.0)).sum::<f64>().max(1.0);
    let app_cost = app.children.iter().map(|c| c.est.total_cost).sum::<f64>();
    let agg_overhead = (partial_est.total_cost - app_cost).max(0.0);
    let mut children = Vec::with_capacity(app.children.len());
    for child in std::mem::take(&mut app.children) {
        let share = (child.est.rows.max(1.0) / total_rows).min(1.0);
        let child_est = child.est;
        let input = match &proj_shell {
            Some(proj) => {
                let mut pr = proj.clone();
                pr.est = Estimate {
                    rows: child_est.rows,
                    startup_cost: child_est.startup_cost,
                    total_cost: child_est.total_cost,
                    width: pr.est.width,
                };
                if let NodeKind::Project(pn) = &mut pr.kind {
                    pn.input = child;
                }
                pr
            }
            None => child,
        };
        let mut one_agg = agg.clone();
        one_agg.input = input;
        one_agg.expected_groups = vec![(partial_est.rows * share).ceil().max(1.0)];
        let est_total = if any_nonpartial {
            child_est.total_cost + per_row_cost * child_est.rows.max(1.0)
        } else {
            child_est.total_cost + agg_overhead * share
        };
        let mut one_node = PlanNode::new(NodeKind::Aggregate(one_agg), partial_out.clone());
        one_node.level = partial_level;
        one_node.vars = partial_vars.clone();
        one_node.ordering = Vec::new();
        one_node.est = Estimate {
            startup_cost: est_total,
            total_cost: est_total,
            rows: (partial_est.rows * share).ceil().max(1.0),
            width: partial_est.width,
        };
        children.push(one_node);
    }
    let mut app_node = PlanNode::new(
        NodeKind::Append(AppendNode {
            children,
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 0,
            partitionwise: false,
        }),
        partial_out,
    );
    app_node.level = partial_level;
    app_node.vars = partial_vars;
    app_node.ordering = Vec::new();
    app_node.est = partial_est;
    crate::parallel::dearest_first(&mut app_node);
    *target = app_node;
}

fn inspect_partial_agg_append<'a>(
    st: &PlannerState<'_>,
    partial_node: &'a PlanNode,
) -> Option<(bool, bool, f64, f64, f64, &'a AppendNode)> {
    let NodeKind::Aggregate(a) = &partial_node.kind else { return None };
    if a.split != AggSplit::Partial
        || a.strategy != AggStrategy::Hashed
        || a.group_keys.is_empty()
        || a.grouping_sets.is_some()
        || a.having.is_some()
    {
        return None;
    }
    let sub = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    if a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())).chain(&a.group_keys).any(sub) {
        return None;
    }
    let input = match &a.input.kind {
        NodeKind::Project(p)
            if p.shown.is_none()
                && p.scan.is_none()
                && !p.exprs.iter().any(|e| sub(e) || crate::pushdown::is_volatile(e)) =>
        {
            &p.input
        }
        _ => &a.input,
    };
    let NodeKind::Append(app) = &input.kind else { return None };
    if app.prune.is_some() || !app.merge.is_empty() || app.children.len() < 2 {
        return None;
    }
    let first_leaf_oid = app.children.first().and_then(|c| {
        let mut scans = Vec::new();
        c.driving_scans(&mut scans);
        scans.first().and_then(|s| match &s.kind {
            NodeKind::SeqScan(ss) => Some(ss.table.oid),
            NodeKind::IndexScan(ss) => Some(ss.table.oid),
            NodeKind::BitmapHeapScan(ss) => Some(ss.table.oid),
            _ => None,
        })
    });
    let is_full_pw = partial_node.hints.full_part_agg
        || first_leaf_oid.is_some_and(|oid| is_full_partkey_exprs(st, oid, &a.group_keys));
    let any_np = app.children.iter().any(|c| is_nonpartial_append_child(st, c));
    Some((
        is_full_pw,
        any_np,
        partial_agg_per_row_cost(st, a),
        partial_node.est.rows,
        partial_node.est.total_cost,
        app,
    ))
}

fn partial_agg_push_is_cheaper(
    st: &PlannerState<'_>,
    app: &AppendNode,
    workers: u32,
    per_row_cost: f64,
    partial_rows: f64,
    partial_total: f64,
) -> bool {
    let mut nonpartial_totals = Vec::new();
    let mut partial_sum = 0.0_f64;
    for child in &app.children {
        let c_total = child.est.total_cost + per_row_cost * child.est.rows.max(1.0);
        if is_nonpartial_append_child(st, child) {
            nonpartial_totals.push(c_total);
        } else {
            partial_sum += c_total;
        }
    }
    nonpartial_totals.sort_by(|a, b| b.total_cmp(a));
    let pushed_total = crate::append::append_nonpartial_cost(&nonpartial_totals, workers.max(1))
        + partial_sum
        + 0.5 * crate::cost::cpu_tuple_cost() * partial_rows.max(1.0);
    pushed_total < partial_total
}

fn is_nonpartial_append_child(st: &PlannerState<'_>, child: &PlanNode) -> bool {
    let mut scans = Vec::new();
    child.driving_scans(&mut scans);
    !scans.is_empty()
        && scans.iter().all(|s| match &s.kind {
            NodeKind::SeqScan(ss) => crate::parallel::workers_option_for(st, ss.table.oid) == Some(0),
            NodeKind::IndexScan(ss) => crate::parallel::workers_option_for(st, ss.table.oid) == Some(0),
            _ => false,
        })
}

fn partial_agg_per_row_cost(st: &PlannerState<'_>, agg: &AggregateNode) -> f64 {
    let work: f64 = agg
        .aggs
        .iter()
        .map(|c| {
            1.0 + c
                .args
                .iter()
                .map(|arg| crate::qual_order::per_row(st.ctx.env, &st.subplans, arg))
                .sum::<f64>()
        })
        .sum();
    (agg.group_keys.len() as f64 + work) * crate::cost::cpu_operator_cost()
}

fn is_full_partkey_exprs(st: &PlannerState<'_>, leaf_oid: Oid, group_keys: &[BoundExpr]) -> bool {
    if group_keys.is_empty() {
        return false;
    }
    let snap = st.ctx.env.snapshot();
    let mut root_oid = leaf_oid;
    let mut seen = 0usize;
    while let Some((parent, _)) = snap.relation(root_oid).and_then(|r| r.partition_of.as_ref()) {
        if *parent == root_oid || seen > 64 {
            break;
        }
        root_oid = *parent;
        seen += 1;
    }
    if root_oid == leaf_oid {
        return false;
    }
    let Some(rel) = snap.relation(root_oid) else { return false };
    let Some(pk) = &rel.partition_key else { return false };
    if pk.columns.is_empty() || pk.columns.iter().any(|&a| a <= 0) {
        return false;
    }
    pk.columns.iter().all(|&attnum| {
        group_keys.iter().any(|k| {
            let mut e = k;
            loop {
                match &e.kind {
                    ExprKind::Cast(c) if c.plan.is_noop() => e = &c.arg,
                    ExprKind::Collate(c) => e = &c.arg,
                    _ => break,
                }
            }
            matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == attnum)
        })
    })
}

#[cfg(test)]
#[path = "parallel_append_agg_tests.rs"]
mod tests;
