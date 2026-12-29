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

/// Push eligible `Partial HashAggregate` nodes beneath `Append` directly inside `Gather [Merge]`.
pub(crate) fn push(st: &PlannerState<'_>, root: &mut PlanNode) {
    if !st.ctx.options.enable_partitionwise_aggregate {
        return;
    }
    push_node(st, root);
}

fn peel_hidden_project(node: &PlanNode) -> &PlanNode {
    match &node.kind {
        NodeKind::Project(p) if p.shown.is_none() => peel_hidden_project(&p.input),
        _ => node,
    }
}

fn peel_hidden_project_mut(node: &mut PlanNode) -> &mut PlanNode {
    let is_hidden = matches!(&node.kind, NodeKind::Project(p) if p.shown.is_none());
    if is_hidden {
        match &mut node.kind {
            NodeKind::Project(p) => peel_hidden_project_mut(&mut p.input),
            _ => unreachable!(),
        }
    } else {
        node
    }
}

fn nested_append_outer(node: &PlanNode) -> Option<(&AppendNode, u32)> {
    let has_dg = node.hints.deferred_gather.as_ref().is_some_and(|s| !s.single_copy && !s.is_merge);
    let (outer, level) = match &node.kind {
        NodeKind::Gather(g) if !g.single_copy && g.merge.is_empty() => match &g.input.kind {
            NodeKind::Append(outer) => (outer, g.input.level),
            _ => return None,
        },
        NodeKind::Append(outer) if has_dg => (outer, node.level),
        _ => return None,
    };
    is_nested_append(outer).then_some((outer, level))
}

fn nested_append_outer_mut(node: &mut PlanNode) -> Option<(&mut AppendNode, u32)> {
    let node_level = node.level;
    let has_dg = node.hints.deferred_gather.as_ref().is_some_and(|s| !s.single_copy && !s.is_merge);
    let (outer, level) = match &mut node.kind {
        NodeKind::Gather(g) if !g.single_copy && g.merge.is_empty() => match &mut g.input.kind {
            NodeKind::Append(outer) => (outer, g.input.level),
            _ => return None,
        },
        NodeKind::Append(outer) if has_dg => (outer, node_level),
        _ => return None,
    };
    is_nested_append(outer).then_some((outer, level))
}

fn is_nested_append(outer: &AppendNode) -> bool {
    outer.prune.is_none()
        && outer.merge.is_empty()
        && outer.children.len() >= 2
        && outer
            .children
            .iter()
            .all(|c| matches!(&peel_hidden_project(c).kind, NodeKind::Append(inner) if inner.merge.is_empty()))
}

fn children_equal_cost(outer: &AppendNode) -> bool {
    let first = outer.children[0].est;
    outer.children.iter().all(|c| {
        c.est.startup_cost.total_cmp(&first.startup_cost).is_eq()
            && c.est.total_cost.total_cmp(&first.total_cost).is_eq()
    })
}

/// Whether `outer` is a nested `Append` whose children reference at least two distinct
/// uncorrelated `InitPlan`s in `subplans` (PG `partition_prune:4371`).
pub(crate) fn nested_append_has_distinct_initplans(
    subplans: &[crate::plan::SubPlanDef],
    outer: &AppendNode,
) -> bool {
    if !is_nested_append(outer) {
        return false;
    }
    let mut distinct_inits = std::collections::HashSet::new();
    let mut per_child_inits = 0usize;
    for child in &outer.children {
        let mut exprs = Vec::new();
        crate::parallel::collect_subtree_exprs(child, &mut exprs);
        let mut here = false;
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::SubPlan(sp) = &x.kind
                    && subplans.iter().any(|d| d.id == sp.plan_id && d.is_initplan && d.n_params == 0)
                {
                    distinct_inits.insert(sp.plan_id);
                    here = true;
                }
                true
            });
        }
        if here {
            per_child_inits += 1;
        }
    }
    per_child_inits >= 2 && distinct_inits.len() >= 2
}

/// Restore distinct query levels on nested `Parallel Append` children of a `Gather -> Parallel Append`
/// (or a `deferred_gather`-annotated `Append` prior to `parallel::parallelize`) when sibling inner
/// `Append` nodes reference distinct uncorrelated `InitPlan`s (PG `partition_prune:4371`), and apply
/// PG 18.7 equal-cost tie-breaking (`partition_prune:4373`: `InitPlan 2` precedes `InitPlan 1`).
pub(crate) fn restore_nested_append_levels(st: &PlannerState<'_>, node: &mut PlanNode) {
    if let Some((outer, outer_level)) = nested_append_outer_mut(node)
        && nested_append_has_distinct_initplans(&st.subplans, outer)
    {
        let child_levels: Vec<Option<u32>> = outer
            .children
            .iter()
            .map(|c| match &peel_hidden_project(c).kind {
                NodeKind::Append(inner) => inner.children.first().map(|gc| gc.level),
                _ => None,
            })
            .collect();
        for (idx, child) in outer.children.iter_mut().enumerate() {
            let target = match child_levels.get(idx).copied().flatten() {
                Some(lvl) if lvl != outer_level => lvl,
                _ => (1u32 << 30) + idx as u32,
            };
            if child.level == outer_level {
                child.level = target;
            }
            let inner = peel_hidden_project_mut(child);
            if inner.level == outer_level {
                inner.level = target;
            }
        }
        if children_equal_cost(outer) {
            outer.children.rotate_left(1);
        }
    }
    for child in node.children_mut() {
        restore_nested_append_levels(st, child);
    }
}

/// Align leaf scan aliases (and `st.range_names` entries) for equal-cost nested `Parallel Append`
/// children rotated by [`restore_nested_append_levels`]. Runs right after `explain_names::name_ranges`
/// and before `explain::annotate_all`, so EXPLAIN properties are formatted from the final aliases.
pub(crate) fn align_nested_append_aliases(st: &mut PlannerState<'_>, node: &mut PlanNode) {
    let reordered = nested_append_outer(node).is_some_and(|(outer, _)| {
        nested_append_has_distinct_initplans(&st.subplans, outer)
            && children_equal_cost(outer)
            && outer.children.windows(2).any(|w| w[0].level > w[1].level)
    });
    if reordered
        && let Some((outer, _)) = nested_append_outer_mut(node)
    {
        let mut order: Vec<usize> = (0..outer.children.len()).collect();
        order.sort_by_key(|&i| outer.children[i].level);
        let by_pos: Vec<Vec<String>> = outer.children.iter().map(leaf_aliases).collect();
        let target_by_pos: Vec<Vec<String>> = order.into_iter().map(|i| by_pos[i].clone()).collect();
        for (child, target) in outer.children.iter_mut().zip(target_by_pos) {
            if leaf_aliases(child).len() == target.len() {
                let mut idx = 0usize;
                assign_leaf_aliases(child, &target, &mut idx, &mut st.range_names);
            }
        }
    }
    for child in node.children_mut() {
        align_nested_append_aliases(st, child);
    }
}

fn leaf_aliases(node: &PlanNode) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(n: &PlanNode, out: &mut Vec<String>) {
        match &n.kind {
            NodeKind::SeqScan(s) => out.push(s.table.alias.clone()),
            NodeKind::IndexScan(s) => out.push(s.table.alias.clone()),
            NodeKind::BitmapHeapScan(s) => out.push(s.table.alias.clone()),
            _ => n.children().into_iter().for_each(|c| walk(c, out)),
        }
    }
    walk(node, &mut out);
    out
}

fn assign_leaf_aliases(node: &mut PlanNode, target: &[String], idx: &mut usize, range_names: &mut [Vec<(String, Vec<String>)>]) {
    let rt = node.vars.iter().find_map(|v| match &v.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    });
    let level = node.level as usize;
    let alias_slot = match &mut node.kind {
        NodeKind::SeqScan(s) => Some(&mut s.table.alias),
        NodeKind::IndexScan(s) => Some(&mut s.table.alias),
        NodeKind::BitmapHeapScan(s) => Some(&mut s.table.alias),
        _ => None,
    };
    if let Some(alias) = alias_slot {
        if let Some(new_alias) = target.get(*idx) {
            alias.clone_from(new_alias);
            if let Some(rt_idx) = rt.and_then(|r| r.checked_sub(1))
                && let Some(entry) = range_names.get_mut(level).and_then(|lvl| lvl.get_mut(rt_idx as usize))
            {
                entry.0.clone_from(new_alias);
            }
        }
        *idx += 1;
        return;
    }
    for child in node.children_mut() {
        assign_leaf_aliases(child, target, idx, range_names);
    }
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
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{GatherNode, OutCol, SeqScan, SortKeySpec, SortNode, TableRef};
    use pgarbor_catalog::testing;
    use pgarbor_common::Result;
    use pgarbor_types::TypeId;

    fn seq_scan(oid: Oid, name: &str, alias: &str, rows: f64, total: f64) -> PlanNode {
        let mut node = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                    oid,
                    schema: "public".into(),
                    name: name.into(),
                    alias: alias.into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                },
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: Vec::new(),
                sample: None,
                tid: None,
            }),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        node.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 8 };
        node
    }

    fn gather_node(input: PlanNode, workers: u32, merge: Vec<SortKeySpec>) -> PlanNode {
        PlanNode::new(
            NodeKind::Gather(Box::new(GatherNode {
                input,
                workers,
                single_copy: false,
                merge,
                hidden: false,
                serial: Vec::new(),
                append_aware: true,
            })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        )
    }

    #[test]
    fn pushes_partial_agg_below_append_clears_rels_and_orders_dearest_first() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        opts.enable_partitionwise_aggregate = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let s1 = seq_scan(201, "pagg_p1", "pagg", 4000.0, 80.0);
        let s2 = seq_scan(202, "pagg_p2", "pagg", 5000.0, 100.0);
        let mut raw_app = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![s1, s2],
                merge: Vec::new(),
                rels: vec![1],
                prune: None,
                removed: 0,
                partitionwise: false,
            }),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        raw_app.est = Estimate { startup_cost: 0.0, total_cost: 180.0, rows: 9000.0, width: 8 };
        let col_x = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let mut partial = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                strategy: AggStrategy::Hashed,
                input: raw_app,
                group_keys: vec![col_x.clone()],
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: vec![30.0],
                having: None,
                split: AggSplit::Partial,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        partial.level = 3;
        partial.vars = vec![col_x.clone()];
        partial.est = Estimate { startup_cost: 200.0, total_cost: 205.0, rows: 30.0, width: 8 };
        let key = SortKeySpec { expr: col_x, descending: false, nulls_first: false, collation: 0, using_op: None };
        let sort = PlanNode::new(
            NodeKind::Sort(Box::new(SortNode { input: partial, keys: vec![key.clone()], limit: None, presorted: 0 })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        let mut gnode = gather_node(sort, 2, vec![key]);
        push(&st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Sort(sn) = &g.input.kind else { panic!("expected Sort") };
        let NodeKind::Append(pushed) = &sn.input.kind else { panic!("expected Append below Sort") };
        assert!(pushed.rels.is_empty());
        assert_eq!(sn.input.level, 3);
        assert_eq!(sn.input.vars.len(), 1);
        assert_eq!(pushed.children.len(), 2);
        // Dearest child (pagg_p2, total=100.0) is placed first.
        let names: Vec<_> = pushed
            .children
            .iter()
            .map(|c| {
                let NodeKind::Aggregate(a) = &c.kind else { panic!("expected Aggregate") };
                assert_eq!(a.split, AggSplit::Partial);
                assert_eq!(c.level, 3);
                assert_eq!(c.vars.len(), 1);
                let NodeKind::SeqScan(ss) = &a.input.kind else { panic!("expected SeqScan") };
                ss.table.name.as_str()
            })
            .collect();
        assert_eq!(names, vec!["pagg_p2", "pagg_p1"]);
        Ok(())
    }

    #[test]
    fn skips_full_with_nonpartial_and_compares_partial_cost() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_catalog::snapshot::CatalogSnapshot;

        let (mut kv, env) = testing::bootstrapped()?;
        let (mut np_oid, mut p_oid) = (0, 0);
        let mk_spec = |name: &str, options: Vec<String>| CreateTableSpec {
            namespace: 2200,
            name: name.into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4)],
            constraints: Vec::new(),
            options,
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        testing::run(&mut kv, &env, |t| {
            np_oid = t.create_table(&mk_spec("np_p1", vec!["parallel_workers=0".into()]))?.expect("np").table;
            p_oid = t.create_table(&mk_spec("par_p2", Vec::new()))?.expect("par").table;
            Ok(())
        })?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        opts.enable_partitionwise_aggregate = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);

        let mk_gather = |full_prop: bool, partial_total: f64| {
            let s1 = seq_scan(np_oid, "np_p1", "pagg_1", 12_000.0, 174.0);
            let s2 = seq_scan(p_oid, "par_p2", "pagg_2", 4_167.0, 86.67);
            let mut app = PlanNode::new(
                NodeKind::Append(AppendNode {
                    children: vec![s1, s2],
                    merge: Vec::new(),
                    rels: vec![1],
                    prune: None,
                    removed: 0,
                    partitionwise: false,
                }),
                vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            app.est = Estimate { startup_cost: 0.0, total_cost: 323.0, rows: 12_500.0, width: 8 };
            let mut partial = PlanNode::new(
                NodeKind::Aggregate(Box::new(AggregateNode {
                    strategy: AggStrategy::Hashed,
                    input: app,
                    group_keys: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
                    aggs: Vec::new(),
                    grouping_sets: None,
                    expected_groups: vec![30.0],
                    having: None,
                    split: AggSplit::Partial,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                })),
                vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            if full_prop {
                partial.hints.full_part_agg = true;
            }
            partial.est = Estimate { startup_cost: partial_total, total_cost: partial_total, rows: 30.0, width: 8 };
            gather_node(partial, 2, Vec::new())
        };

        // FULL partitionwise with a `parallel_workers = 0` child keeps `Partial HashAggregate` above `Parallel Append`.
        let mut full_g = mk_gather(true, 500.0);
        push(&st, &mut full_g);
        let NodeKind::Gather(g) = &full_g.kind else { panic!("expected Gather") };
        assert!(matches!(g.input.kind, NodeKind::Aggregate(_)));
        assert!(!g.input.hints.full_part_agg);

        // PARTIAL with mixed nonpartial/partial stays above when keeping above is cheaper than pushing.
        let mut pricey_push = mk_gather(false, 250.0);
        push(&st, &mut pricey_push);
        let NodeKind::Gather(g2) = &pricey_push.kind else { panic!("expected Gather") };
        assert!(matches!(g2.input.kind, NodeKind::Aggregate(_)));

        // PARTIAL with mixed nonpartial/partial pushes below when pushing is cheaper.
        let mut cheap_push = mk_gather(false, 350.0);
        push(&st, &mut cheap_push);
        let NodeKind::Gather(g3) = &cheap_push.kind else { panic!("expected Gather") };
        assert!(matches!(g3.input.kind, NodeKind::Append(_)));
        Ok(())
    }

    #[test]
    fn restore_nested_append_levels_separates_runtime_pruned_initplans() -> Result<()> {
        use crate::plan::{ResultNode, SubPlanDef};
        use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
        use pgarbor_types::catalog_data::Volatility;

        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions::default(), rows_written: None, notices: Default::default(), functions: Default::default() };
        let mut st = PlannerState::new(&ctx);
        for id in [0u32, 1u32] {
            st.subplans.push(SubPlanDef {
                id,
                plan_num: id,
                kind: SubLinkKind::Scalar,
                plan: PlanNode::new(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), Vec::new()),
                n_params: 0,
                is_initplan: true,
                volatility: Volatility::Immutable,
            });
        }
        let mk_inner = |plan_id: u32, leaf_level: u32| {
            let mut s1 = seq_scan(100, "listp_12_1", "l1", 5.0, 10.0);
            s1.level = leaf_level;
            if let NodeKind::SeqScan(s) = &mut s1.kind {
                s.filter = Some(BoundExpr::new(ExprKind::SubPlan(Box::new(SubPlanRef {
                    plan_id, kind: SubLinkKind::Scalar, test: None, ops: Vec::new(), eq_ops: Vec::new(), args: Vec::new(), use_hash: false, unknown_eq_false: false,
                })), TypeId::BOOL));
            }
            PlanNode::new(NodeKind::Append(AppendNode { children: vec![s1], ..AppendNode::default() }), vec![OutCol { name: "a".into(), ty: TypeId::INT4 }])
        };
        let mk_outer = || PlanNode::new(NodeKind::Append(AppendNode { children: vec![mk_inner(0, 1), mk_inner(1, 2)], ..AppendNode::default() }), vec![OutCol { name: "a".into(), ty: TypeId::INT4 }]);

        let mut gnode = gather_node(mk_outer(), 2, Vec::new());
        restore_nested_append_levels(&st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Append(outer_app) = &g.input.kind else { panic!("expected outer Append") };
        assert_eq!((outer_app.children[0].level, outer_app.children[1].level), (2, 1));

        let mut deferred = mk_outer();
        deferred.hints.deferred_gather = Some(Box::new(crate::parallel::DeferredGatherSpec {
            workers: 2, single_copy: false, is_merge: false, hidden: false, serial: Vec::new(), append_aware: true, est: deferred.est, split_agg: None,
        }));
        restore_nested_append_levels(&st, &mut deferred);
        let NodeKind::Append(deferred_app) = &deferred.kind else { panic!("expected deferred Append") };
        assert_eq!((deferred_app.children[0].level, deferred_app.children[1].level), (2, 1));
        Ok(())
    }
}
