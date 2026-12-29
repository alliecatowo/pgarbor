//! Post-planning parallel append and aggregate rewrites, plus EXPLAIN level/alias preservation
//! for nested `Parallel Append` trees with distinct uncorrelated `InitPlan`s.

use std::collections::{HashMap, HashSet};

use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::parallel::{contains_gather, contains_limit, gather, per_worker, runs_in_worker_with, take};
use crate::plan::{AggSplit, AppendNode, Estimate, NodeKind, PlanNode, Prop, PropValue, SubPlanDef, TableRef};

/// Transient property key recording the inverse equal-cost rotation (`perm[pos]` is the current
/// child index holding original position `pos`'s aliases after `rotate_left(1)`)
/// between `restore_nested_append_levels` and `align_nested_append_aliases` (kept out of
/// `PlanHints` because `explain.rs` constructs `PlanHints` with an exhaustive struct literal).
/// Consumed before `explain::annotate_all` and defensively cleared by `parallelize`.
const APPEND_ROTATION_PROP: &str = "append_rotation_perm";

fn has_append_rotation(node: &PlanNode) -> bool {
    node.props.iter().any(|p| p.key == APPEND_ROTATION_PROP)
}

fn record_append_rotation(node: &mut PlanNode, perm: Vec<usize>) {
    node.props.retain(|p| p.key != APPEND_ROTATION_PROP);
    node.props.push(Prop {
        key: APPEND_ROTATION_PROP.to_string(),
        value: PropValue::List(perm.into_iter().map(|i| i.to_string()).collect()),
    });
}

fn take_append_rotation(node: &mut PlanNode) -> Vec<usize> {
    let Some(pos) = node.props.iter().position(|p| p.key == APPEND_ROTATION_PROP) else {
        return Vec::new();
    };
    match node.props.remove(pos).value {
        PropValue::List(items) => items.into_iter().filter_map(|s| s.parse::<usize>().ok()).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn clear_append_rotation(node: &mut PlanNode) {
    node.props.retain(|p| p.key != APPEND_ROTATION_PROP);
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

#[cfg(test)]
fn nested_append_outer(node: &PlanNode) -> Option<&PlanNode> {
    let dg = node.hints.deferred_gather.as_ref().filter(|s| !s.single_copy);
    let outer_node = match &node.kind {
        NodeKind::Gather(g) if !g.single_copy && g.merge.is_empty() => &g.input,
        NodeKind::Gather(g) if !g.single_copy => match &g.input.kind {
            NodeKind::Sort(s) => &s.input,
            _ => return None,
        },
        NodeKind::Append(_) if dg.is_some_and(|s| !s.is_merge) => node,
        NodeKind::Sort(s) if dg.is_some_and(|s| s.is_merge) => &s.input,
        _ => return None,
    };
    matches!(&outer_node.kind, NodeKind::Append(outer) if is_nested_append(outer)).then_some(outer_node)
}

fn nested_append_outer_mut(node: &mut PlanNode) -> Option<&mut PlanNode> {
    let dg = node.hints.deferred_gather.as_ref().filter(|s| !s.single_copy);
    let (dg_plain, dg_merge) = (dg.is_some_and(|s| !s.is_merge), dg.is_some_and(|s| s.is_merge));
    if matches!(&node.kind, NodeKind::Append(outer) if dg_plain && is_nested_append(outer)) {
        return Some(node);
    }
    let outer_node = match &mut node.kind {
        NodeKind::Gather(g) if !g.single_copy => {
            if g.merge.is_empty() {
                &mut g.input
            } else if let NodeKind::Sort(s) = &mut g.input.kind {
                &mut s.input
            } else {
                return None;
            }
        }
        NodeKind::Sort(s) if dg_merge => &mut s.input,
        _ => return None,
    };
    matches!(&outer_node.kind, NodeKind::Append(outer) if is_nested_append(outer)).then_some(outer_node)
}

/// Return distinct uncorrelated `InitPlan` IDs referenced across at least two branches of `append`
/// (with `include` selecting eligible `SubPlanDef`s), backed by a `HashMap<u32, &SubPlanDef>`.
pub(crate) fn distinct_initplan_ids(
    subplans: &[SubPlanDef],
    append: &AppendNode,
    mut include: impl FnMut(&SubPlanDef) -> bool,
) -> Vec<u32> {
    if append.children.len() < 2 || subplans.is_empty() {
        return Vec::new();
    }
    let init_map: HashMap<u32, &SubPlanDef> = subplans
        .iter()
        .filter(|d| d.is_initplan && d.n_params == 0 && include(d))
        .map(|d| (d.id, d))
        .collect();
    if init_map.len() < 2 {
        return Vec::new();
    }
    let mut distinct = HashSet::new();
    let mut ordered = Vec::new();
    let mut branches_with_init = 0usize;
    for child in &append.children {
        let mut exprs = Vec::new();
        crate::parallel::collect_subtree_exprs(child, &mut exprs);
        let mut found_here = false;
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::SubPlan(sp) = &x.kind
                    && init_map.contains_key(&sp.plan_id)
                {
                    if distinct.insert(sp.plan_id) {
                        ordered.push(sp.plan_id);
                    }
                    found_here = true;
                }
                true
            });
        }
        if found_here {
            branches_with_init += 1;
        }
    }
    if branches_with_init >= 2 && distinct.len() >= 2 {
        ordered
    } else {
        Vec::new()
    }
}

/// Whether `outer` is a nested `Append` whose children reference at least two distinct
/// uncorrelated `InitPlan`s in `subplans` (PG `partition_prune:4371`).
pub(crate) fn nested_append_has_distinct_initplans(
    subplans: &[SubPlanDef],
    outer: &AppendNode,
) -> bool {
    is_nested_append(outer) && !distinct_initplan_ids(subplans, outer, |_| true).is_empty()
}

/// Restore distinct query levels on nested `Parallel Append` children of a `Gather [Merge -> Sort]
/// -> Parallel Append` (or a `deferred_gather`-annotated `Append` / `Sort -> Append` prior to
/// `parallel::parallelize`) when sibling inner `Append` nodes reference distinct uncorrelated
/// `InitPlan`s (PG `partition_prune:4371`), and record the inverse equal-cost rotation
/// (`perm[pos] = (pos + n - 1) % n` for `rotate_left(1)`) for [`align_nested_append_aliases`].
pub(crate) fn restore_nested_append_levels(st: &PlannerState<'_>, node: &mut PlanNode) {
    if let Some(outer_node) = nested_append_outer_mut(node) {
        restore_outer_append(st, outer_node);
    }
    for child in node.children_mut() {
        restore_nested_append_levels(st, child);
    }
}

fn restore_outer_append(st: &PlannerState<'_>, outer_node: &mut PlanNode) {
    if has_append_rotation(outer_node) {
        return;
    }
    let outer_level = outer_node.level;
    let NodeKind::Append(outer) = &mut outer_node.kind else { return };
    if distinct_initplan_ids(&st.subplans, outer, |_| true).is_empty() {
        return;
    }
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
        let n = outer.children.len();
        outer.children.rotate_left(1);
        record_append_rotation(outer_node, (0..n).map(|i| (i + n - 1) % n).collect());
    }
}

/// Align leaf scan aliases (and `st.range_names` entries) for equal-cost nested `Parallel Append`
/// children rotated by [`restore_nested_append_levels`]. Runs right after `explain_names::name_ranges`
/// and before `explain::annotate_all`, consuming the exact recorded permutation.
pub(crate) fn align_nested_append_aliases(st: &mut PlannerState<'_>, node: &mut PlanNode) {
    let perm = take_append_rotation(node);
    if !perm.is_empty()
        && let NodeKind::Append(outer) = &mut node.kind
        && perm.len() == outer.children.len()
        && perm.iter().all(|&i| i < outer.children.len())
    {
        let by_pos: Vec<Vec<String>> = outer.children.iter().map(leaf_aliases).collect();
        let target_by_pos: Vec<Vec<String>> = perm.into_iter().map(|i| by_pos[i].clone()).collect();
        let mut range_updates = Vec::new();
        for (child, target) in outer.children.iter_mut().zip(target_by_pos) {
            if leaf_aliases(child).len() == target.len() {
                let mut idx = 0usize;
                assign_leaf_aliases(child, &target, &mut idx, &st.range_names, &mut range_updates);
            }
        }
        for (level, rt_idx, new_alias) in range_updates {
            if let Some(entry) = st.range_names.get_mut(level).and_then(|lvl| lvl.get_mut(rt_idx)) {
                entry.0 = new_alias;
            }
        }
    }
    for child in node.children_mut() {
        align_nested_append_aliases(st, child);
    }
}

fn scan_table(node: &PlanNode) -> Option<&TableRef> {
    match &node.kind {
        NodeKind::SeqScan(s) => Some(&s.table),
        // Covers both `IndexScan` and `IndexOnlyScan` (`s.index_only.is_some()`).
        NodeKind::IndexScan(s) => Some(&s.table),
        NodeKind::BitmapHeapScan(s) => Some(&s.table),
        NodeKind::ForeignScan(s) => Some(&s.table),
        _ => None,
    }
}

fn scan_alias_mut(node: &mut PlanNode) -> Option<&mut String> {
    match &mut node.kind {
        NodeKind::SeqScan(s) => Some(&mut s.table.alias),
        // Covers both `IndexScan` and `IndexOnlyScan` (`s.index_only.is_some()`).
        NodeKind::IndexScan(s) => Some(&mut s.table.alias),
        NodeKind::BitmapHeapScan(s) => Some(&mut s.table.alias),
        NodeKind::ForeignScan(s) => Some(&mut s.table.alias),
        _ => None,
    }
}

fn first_local_rt(e: &BoundExpr) -> Option<u32> {
    let mut found = None;
    e.walk(&mut |x: &BoundExpr| {
        if found.is_some() || matches!(x.kind, ExprKind::SubLink(_)) {
            return false;
        }
        if let ExprKind::SubPlan(sp) = &x.kind {
            // Walk outer-level `sp.test` and `sp.args` while skipping `SubLink`.
            if let Some(test) = &sp.test
                && let Some(rt) = first_local_rt(test)
            {
                found = Some(rt);
                return false;
            }
            for arg in &sp.args {
                if let Some(rt) = first_local_rt(arg) {
                    found = Some(rt);
                    break;
                }
            }
            return false;
        }
        if let ExprKind::Column(c) = &x.kind
            && c.levels_up == 0
        {
            found = Some(c.rt_index);
            return false;
        }
        true
    });
    found
}

fn resolve_scan_rt(node: &PlanNode, range_names: &[Vec<(String, Vec<String>)>]) -> Option<u32> {
    if let Some(rt) = node.vars.iter().find_map(|v| match &v.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    }) {
        return Some(rt);
    }
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    for e in exprs {
        if let Some(rt) = first_local_rt(e) {
            return Some(rt);
        }
    }
    let alias = &scan_table(node)?.alias;
    if alias.is_empty() {
        return None;
    }
    let names = range_names.get(node.level as usize)?;
    let mut found: Option<u32> = None;
    for (idx, (name, _)) in names.iter().enumerate() {
        if name == alias {
            if found.is_some() {
                return None;
            }
            found = Some(idx as u32 + 1);
        }
    }
    found
}

fn leaf_aliases(node: &PlanNode) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(n: &PlanNode, out: &mut Vec<String>) {
        if let Some(table) = scan_table(n) {
            out.push(table.alias.clone());
        } else {
            n.children().into_iter().for_each(|c| walk(c, out));
        }
    }
    walk(node, &mut out);
    out
}

fn assign_leaf_aliases(
    node: &mut PlanNode,
    target: &[String],
    idx: &mut usize,
    range_names: &[Vec<(String, Vec<String>)>],
    range_updates: &mut Vec<(usize, usize, String)>,
) {
    if scan_table(node).is_some() {
        let rt = resolve_scan_rt(node, range_names);
        let level = node.level as usize;
        if let Some(alias) = scan_alias_mut(node)
            && let Some(new_alias) = target.get(*idx)
        {
            alias.clone_from(new_alias);
            if let Some(rt_idx) = rt.and_then(|r| r.checked_sub(1)) {
                range_updates.push((level, rt_idx as usize, new_alias.clone()));
            }
        }
        *idx += 1;
        return;
    }
    for child in node.children_mut() {
        assign_leaf_aliases(child, target, idx, range_names, range_updates);
    }
}

/// Whether `node` (possibly under hidden `Project`s) is an `AggSplit::Simple` aggregate.
pub(crate) fn is_simple_agg(node: &PlanNode) -> bool {
    matches!(&peel_hidden_project(node).kind, NodeKind::Aggregate(a) if a.split == AggSplit::Simple)
}

fn partitionwise_simple_agg(node: &PlanNode) -> Option<(u32, f64)> {
    let NodeKind::Append(n) = &peel_hidden_project(node).kind else { return None };
    if !n.partitionwise || n.prune.is_some() || !n.merge.is_empty() || n.children.len() < 2 {
        return None;
    }
    if !n.children.iter().all(is_simple_agg) {
        return None;
    }
    let max_child = n.children.iter().map(|c| c.est.total_cost).fold(0.0, f64::max);
    let workers = (n.children.len() as u32).max(1).ilog2() + 1;
    Some((workers, max_child))
}

/// Wrap a `Sort` over a partitionwise `Append` of `AggSplit::Simple` aggregates in a
/// `Gather Merge` when costing favors parallel execution (`partition_aggregate:1312`).
pub(crate) fn wrap_partitionwise_simple_agg_sort(
    st: &PlannerState<'_>,
    subplans: &[SubPlanDef],
    node: &mut PlanNode,
) {
    let p = &st.ctx.options.parallel;
    if p.append
        && p.gathermerge
        && p.workers_per_gather > 0
        && !contains_gather(node)
        && let NodeKind::Sort(s) = &node.kind
        && s.limit.is_none()
        && runs_in_worker_with(st, subplans, node)
        && let Some((wanted, max_child)) = partitionwise_simple_agg(&s.input)
    {
        let workers = wanted.min(p.workers_per_gather);
        let divisor = crate::parallel::parallel_divisor(workers, p.leader_participation);
        let (est, input) = (node.est, s.input.est);
        let worker_cost =
            max_child.max(input.total_cost / divisor) + (est.total_cost - input.total_cost).max(0.0) / divisor;
        let merge_cost = est.rows * 0.005 * f64::from(workers + 1).log2();
        let total = worker_cost + merge_cost + p.setup_cost + p.tuple_cost * 1.05 * est.rows;
        if total < est.total_cost {
            let keys = s.keys.clone();
            let mut child = take(node);
            per_worker(&mut child, divisor);
            child.est.total_cost = worker_cost;
            if let NodeKind::Sort(sn) = &mut child.kind {
                per_worker(&mut sn.input, divisor);
            }
            *node = gather(child, workers, false, keys, false, true);
            node.est = Estimate { startup_cost: worker_cost + p.setup_cost, total_cost: total, ..est };
            return;
        }
    }
    for child in node.children_mut() {
        wrap_partitionwise_simple_agg_sort(st, subplans, child);
    }
}

/// PG `select_parallel:1217`: when a `Gather` wraps a `Parallel Append` whose children reference
/// distinct uncorrelated `InitPlan`s containing `Limit` or `Gather`, split it back into
/// `Append -> [Gather -> child_i, ...]` so each branch owns its own `Gather`, `level`, and
/// `InitPlan`. Only `Output` and `Sort Key` properties are copied onto the outer `Append`.
pub(crate) fn split_gather_append_initplans(
    st: &PlannerState<'_>,
    subplans: &[SubPlanDef],
    node: &mut PlanNode,
) {
    let split = match &node.kind {
        NodeKind::Gather(g) if !g.single_copy && g.merge.is_empty() => match &g.input.kind {
            NodeKind::Append(a) if a.prune.is_none() && a.merge.is_empty() => {
                !distinct_initplan_ids(subplans, a, |d| contains_limit(&d.plan) || contains_gather(&d.plan))
                    .is_empty()
            }
            _ => false,
        },
        _ => false,
    };
    if split {
        let p = &st.ctx.options.parallel;
        let mut orig = take(node);
        let orig_est = orig.est;
        let mut orig_props = std::mem::take(&mut orig.props);
        let orig_out = std::mem::take(&mut orig.out);
        let orig_vars = std::mem::take(&mut orig.vars);
        let orig_ordering = std::mem::take(&mut orig.ordering);
        let orig_level = orig.level;
        let NodeKind::Gather(g) = orig.kind else { return };
        let workers = g.workers;
        let hidden = g.hidden;
        let append_aware = g.append_aware;
        let NodeKind::Append(mut a) = g.input.kind else { return };
        let mut branch_ests = Vec::with_capacity(a.children.len());
        let children: Vec<PlanNode> = std::mem::take(&mut a.children)
            .into_iter()
            .map(|child| {
                let est = child.est;
                let child_level = child.level;
                let mut gnode = gather(child, workers, false, Vec::new(), hidden, append_aware);
                gnode.level = child_level;
                gnode.est = Estimate {
                    startup_cost: est.startup_cost + p.setup_cost,
                    total_cost: est.total_cost + p.setup_cost + p.tuple_cost * est.rows,
                    ..est
                };
                branch_ests.push(gnode.est);
                gnode
            })
            .collect();
        let rows: f64 = branch_ests.iter().map(|e| e.rows).sum();
        let startup = branch_ests.first().map_or(0.0, |e| e.startup_cost);
        let total: f64 = branch_ests.iter().map(|e| e.total_cost).sum();
        orig_props.retain(|prop| prop.key == "Output" || prop.key == "Sort Key");
        let mut app_node = PlanNode::new(
            NodeKind::Append(AppendNode {
                children,
                merge: Vec::new(),
                rels: Vec::new(),
                prune: None,
                removed: 0,
                partitionwise: false,
            }),
            orig_out,
        );
        app_node.props = orig_props;
        app_node.vars = orig_vars;
        app_node.ordering = orig_ordering;
        app_node.level = orig_level;
        app_node.est = Estimate { startup_cost: startup, total_cost: total, rows, width: orig_est.width };
        *node = app_node;
        return;
    }
    for child in node.children_mut() {
        split_gather_append_initplans(st, subplans, child);
    }
}

#[cfg(test)]
#[path = "parallel_post_tests.rs"]
mod tests;
