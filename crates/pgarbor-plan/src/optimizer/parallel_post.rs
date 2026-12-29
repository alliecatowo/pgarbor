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
        let mut found = None;
        e.walk(&mut |x: &BoundExpr| {
            if found.is_some() || matches!(x.kind, ExprKind::SubPlan(_) | ExprKind::SubLink(_)) {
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
        if found.is_some() {
            return found;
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
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{
        ForeignScan, GatherNode, IndexBounds, IndexOnly, IndexRef, IndexScan, OutCol, ResultNode,
        ScanDirection, SeqScan, SortKeySpec, SortNode, TableRef,
    };
    use pgarbor_catalog::testing;
    use pgarbor_common::{Oid, Result};
    use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::TypeId;

    pub(super) fn seq_scan(oid: Oid, name: &str, alias: &str, rows: f64, total: f64) -> PlanNode {
        let table = TableRef {
            check_as: None, select_cols: Vec::new(), select_acl: None, oid,
            schema: "public".into(), name: name.into(), alias: alias.into(),
            ncols: 1, col_types: vec![TypeId::INT4],
        };
        let mut node = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table, filter: None, with_rowid: false, system: Vec::new(),
                needed: Vec::new(), sample: None, tid: None,
            }),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        node.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 8 };
        node
    }

    fn gather_node(input: PlanNode, workers: u32, merge: Vec<SortKeySpec>) -> PlanNode {
        PlanNode::new(
            NodeKind::Gather(Box::new(GatherNode {
                input, workers, single_copy: false, merge, hidden: false,
                serial: Vec::new(), append_aware: true,
            })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        )
    }

    fn subplan_expr(plan_id: u32) -> BoundExpr {
        BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id, kind: SubLinkKind::Scalar, test: None, ops: Vec::new(),
                eq_ops: Vec::new(), args: Vec::new(), use_hash: false, unknown_eq_false: false,
            })),
            TypeId::INT4,
        )
    }

    fn make_initplan(id: u32) -> SubPlanDef {
        let plan = PlanNode::new(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            Vec::new(),
        );
        SubPlanDef {
            id, plan_num: id, kind: SubLinkKind::Scalar, plan, n_params: 0,
            is_initplan: true, volatility: Volatility::Immutable,
        }
    }

    fn make_inner_append(plan_id: u32, leaf_level: u32, alias: &str, with_vars: bool) -> PlanNode {
        let mut s1 = seq_scan(100, "listp_12_1", alias, 5.0, 10.0);
        s1.level = leaf_level;
        if with_vars {
            s1.vars = vec![BoundExpr::column(0, 1, 1, TypeId::INT4)];
        }
        if let NodeKind::SeqScan(s) = &mut s1.kind {
            s.filter = Some(subplan_expr(plan_id));
        }
        let mut inner = PlanNode::new(
            NodeKind::Append(AppendNode { children: vec![s1], ..AppendNode::default() }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        inner.est = Estimate { startup_cost: 0.0, total_cost: 10.0, rows: 5.0, width: 8 };
        inner
    }

    #[test]
    fn restore_nested_append_levels_supports_gather_merge_and_deferred() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions::default(),
            rows_written: None, notices: Default::default(), functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.subplans = vec![make_initplan(0), make_initplan(1)];
        let mk_outer = || {
            PlanNode::new(
                NodeKind::Append(AppendNode {
                    children: vec![make_inner_append(0, 1, "l1", true), make_inner_append(1, 2, "l2", true)],
                    ..AppendNode::default()
                }),
                vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            )
        };

        let mut gnode = gather_node(mk_outer(), 2, Vec::new());
        assert!(nested_append_outer(&gnode).is_some());
        restore_nested_append_levels(&st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Append(outer_app) = &g.input.kind else { panic!("expected outer Append") };
        assert_eq!((outer_app.children[0].level, outer_app.children[1].level), (2, 1));
        assert!(has_append_rotation(&g.input));

        let key = SortKeySpec { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: false, collation: 0, using_op: None };
        let sort = PlanNode::new(
            NodeKind::Sort(Box::new(SortNode { input: mk_outer(), keys: vec![key.clone()], limit: None, presorted: 0 })),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        let mut gm = gather_node(sort, 2, vec![key]);
        assert!(nested_append_outer(&gm).is_some());
        restore_nested_append_levels(&st, &mut gm);
        let NodeKind::Gather(gm_n) = &gm.kind else { panic!("expected Gather Merge") };
        let NodeKind::Sort(sn) = &gm_n.input.kind else { panic!("expected Sort") };
        let NodeKind::Append(gm_app) = &sn.input.kind else { panic!("expected Append") };
        assert_eq!((gm_app.children[0].level, gm_app.children[1].level), (2, 1));
        assert!(has_append_rotation(&sn.input));

        let mut deferred = mk_outer();
        deferred.hints.deferred_gather = Some(Box::new(crate::parallel::DeferredGatherSpec {
            workers: 2, single_copy: false, is_merge: false, hidden: false,
            serial: Vec::new(), append_aware: true, est: deferred.est, split_agg: None,
        }));
        restore_nested_append_levels(&st, &mut deferred);
        let NodeKind::Append(deferred_app) = &deferred.kind else { panic!("expected deferred Append") };
        assert_eq!((deferred_app.children[0].level, deferred_app.children[1].level), (2, 1));
        Ok(())
    }

    #[test]
    fn align_nested_append_aliases_handles_2_1_rotation_count_star_and_extra_scans() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions::default(),
            rows_written: None, notices: Default::default(), functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.subplans = vec![make_initplan(0), make_initplan(1)];
        st.range_names = vec![
            vec![],
            vec![("l2".into(), vec!["a".into()])],
            vec![("l1".into(), vec!["a".into()])],
        ];
        // Original levels [2, 1] rotate left to [1, 2] (ascending), and empty `node.vars` mirrors
        // `SELECT count(*) FROM p`.
        let outer = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![make_inner_append(0, 2, "l1", false), make_inner_append(1, 1, "l2", false)],
                ..AppendNode::default()
            }),
            vec![OutCol { name: "count".into(), ty: TypeId::INT8 }],
        );
        let mut gnode = gather_node(outer, 2, Vec::new());
        restore_nested_append_levels(&st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
        assert_eq!((app.children[0].level, app.children[1].level), (1, 2));
        assert!(has_append_rotation(&g.input));

        align_nested_append_aliases(&mut st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        assert!(!has_append_rotation(&g.input));
        let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
        assert_eq!(leaf_aliases(&app.children[0]), vec!["l1"]);
        assert_eq!(leaf_aliases(&app.children[1]), vec!["l2"]);
        assert_eq!((st.range_names[1][0].0.as_str(), st.range_names[2][0].0.as_str()), ("l1", "l2"));

        let table = TableRef {
            check_as: None, select_cols: Vec::new(), select_acl: None, oid: 100,
            schema: "public".into(), name: "p".into(), alias: "p_idx".into(),
            ncols: 1, col_types: vec![TypeId::INT4],
        };
        let mut ios = PlanNode::new(
            NodeKind::IndexScan(IndexScan {
                table: table.clone(),
                index: IndexRef { oid: 200, name: "p_i".into(), unique: false, primary: false, nulls_not_distinct: false, keys: Vec::new() },
                bounds: IndexBounds::default(), index_cond: Vec::new(), tested: Vec::new(),
                recheck_index_cond: false, filter: None, direction: ScanDirection::Forward,
                with_rowid: false, system: Vec::new(), needed: Vec::new(), method: None,
                index_only: Some(IndexOnly { columns: Vec::new(), all_returnable: true, listed: None }),
            }),
            Vec::new(),
        );
        ios.level = 1;
        let mut fscan = PlanNode::new(
            NodeKind::ForeignScan(Box::new(ForeignScan {
                table: TableRef { alias: "p_fdw".into(), ..table },
                with_rowid: false, system: Vec::new(), filter: None, explain: Vec::new(), file_size: None,
            })),
            Vec::new(),
        );
        fscan.level = 2;
        assert_eq!(leaf_aliases(&ios), vec!["p_idx"]);
        assert_eq!(leaf_aliases(&fscan), vec!["p_fdw"]);
        let (mut updates, mut idx) = (Vec::new(), 0);
        assign_leaf_aliases(&mut ios, &["p_idx_new".into()], &mut idx, &st.range_names, &mut updates);
        idx = 0;
        assign_leaf_aliases(&mut fscan, &["p_fdw_new".into()], &mut idx, &st.range_names, &mut updates);
        assert_eq!(leaf_aliases(&ios), vec!["p_idx_new"]);
        assert_eq!(leaf_aliases(&fscan), vec!["p_fdw_new"]);
        Ok(())
    }

    #[test]
    fn align_nested_append_aliases_handles_three_equal_cost_children() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.subplans = vec![make_initplan(0), make_initplan(1), make_initplan(2)];
        // Original children have levels [3, 2, 1] and aliases ["l1", "l2", "l3"].
        // `name_ranges` names entries by level, so after `rotate_left(1)` the rotated
        // children at positions [0, 1, 2] have levels [2, 1, 3] and aliases ["l2", "l3", "l1"].
        st.range_names = vec![
            vec![],
            vec![("l3".into(), vec!["a".into()])],
            vec![("l2".into(), vec!["a".into()])],
            vec![("l1".into(), vec!["a".into()])],
        ];
        let outer = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![
                    make_inner_append(0, 3, "l1", false),
                    make_inner_append(1, 2, "l2", false),
                    make_inner_append(2, 1, "l3", false),
                ],
                ..AppendNode::default()
            }),
            vec![OutCol { name: "count".into(), ty: TypeId::INT8 }],
        );
        let mut gnode = gather_node(outer, 3, Vec::new());
        restore_nested_append_levels(&st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
        assert_eq!(
            (app.children[0].level, app.children[1].level, app.children[2].level),
            (2, 1, 3)
        );
        assert!(has_append_rotation(&g.input));

        align_nested_append_aliases(&mut st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        assert!(!has_append_rotation(&g.input));
        let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
        // With the old `(i + 1) % 3` bug, these came back as ["l3", "l1", "l2"].
        assert_eq!(leaf_aliases(&app.children[0]), vec!["l1"]);
        assert_eq!(leaf_aliases(&app.children[1]), vec!["l2"]);
        assert_eq!(leaf_aliases(&app.children[2]), vec!["l3"]);
        assert_eq!(
            (
                st.range_names[2][0].0.as_str(),
                st.range_names[1][0].0.as_str(),
                st.range_names[3][0].0.as_str(),
            ),
            ("l1", "l2", "l3")
        );
        Ok(())
    }

    #[test]
    fn resolve_scan_rt_skips_subplan_interiors() {
        let range_names = vec![
            vec![],
            vec![("t1".into(), vec!["a".into()])],
        ];
        let subplan_with_inner_cols = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Any,
                test: Some(Box::new(BoundExpr::column(0, 9, 1, TypeId::INT4))),
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: vec![BoundExpr::column(0, 8, 1, TypeId::INT4)],
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        let mut scan = seq_scan(100, "t", "t1", 5.0, 10.0);
        scan.level = 1;
        if let NodeKind::SeqScan(s) = &mut scan.kind {
            s.filter = Some(subplan_with_inner_cols.clone());
        }
        assert_eq!(resolve_scan_rt(&scan, &range_names), Some(1));

        let mut scan_no_alias_match = seq_scan(100, "t", "unlisted", 5.0, 10.0);
        scan_no_alias_match.level = 1;
        if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
            s.filter = Some(subplan_with_inner_cols.clone());
        }
        assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), None);

        let and_filter = BoundExpr::new(
            ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr {
                op: pgarbor_sql::ir::BoolOp::And,
                args: vec![subplan_with_inner_cols, BoundExpr::column(0, 3, 1, TypeId::INT4)],
            })),
            TypeId::BOOL,
        );
        if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
            s.filter = Some(and_filter);
        }
        assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), Some(3));
    }
}
