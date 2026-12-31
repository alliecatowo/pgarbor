//! Parallel plans (PG `standard_planner` and the partial paths of `allpaths.c` / `planner.c`), as one pass over the
//! finished plan: the serial plan's shape and join order stay, and `Gather` or `Gather Merge` goes above the part
//! that several threads can run when PostgreSQL's cost parameters make that the cheaper way.
//!
//! A `Gather` mixes up the rows of its participants. Where a step above reads the order of its input, or the statement
//! has an `ORDER BY`, only `Gather Merge` over a sort goes in.
//!
//! What runs in the participants: the driving scan ([`PlanNode::driving_scans`]) hands each row to one of them,
//! the other inputs of joins are read by each. Aggregates are split into a partial and a final step.

use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
pub(crate) use crate::optimizer::parallel_safety::{
    Hazard, contains_limit, function_hazard, is_node_safe, is_parallel_safe, node_hazard,
    parallel_class, runs_in_worker_with, table_in_worker, unsafe_anywhere, writes_or_locks,
};
use crate::plan::{
    AggSplit, AggStrategy, Estimate, GatherNode, JoinType, NodeKind, Plan, PlanKind, PlanNode, Prop, PropValue, SortKeySpec, SubPlanDef,
};
use crate::relstats::RelEstimate;

/// The settings that rule parallel plans.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ParallelOptions {
    /// `max_parallel_workers_per_gather`; 0 plans no parallel query.
    pub workers_per_gather: u32,
    pub setup_cost: f64,
    pub tuple_cost: f64,
    /// `min_parallel_table_scan_size`, in pages.
    pub min_table_scan_pages: f64,
    /// `min_parallel_index_scan_size`, in pages.
    pub min_index_scan_pages: f64,
    /// `enable_parallel_hash` and `enable_gathermerge`.
    pub hash: bool,
    pub gathermerge: bool,
    pub leader_participation: bool,
    /// `enable_parallel_append`.
    pub append: bool,
    pub debug: DebugParallel,
}

impl ParallelOptions {
    /// From the session's parameters as `SHOW` gives them.
    pub fn from_settings(get: impl Fn(&str) -> Option<String>) -> ParallelOptions {
        let standard = ParallelOptions::default();
        let number = |name: &str| get(name).and_then(|v| v.parse::<f64>().ok());
        let pages = |name: &str| get(name).and_then(|v| {
            let digits = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
            let n = v[..digits].parse::<f64>().ok()?;
            Some(match &v[digits..] {
                "kB" => n / 8.0,
                "MB" => n * 128.0,
                "GB" => n * 131_072.0,
                "TB" => n * 134_217_728.0,
                _ => n,
            })
        });
        let debug = match get("debug_parallel_query").map(|v| v.to_ascii_lowercase()).as_deref() {
            Some("on" | "true" | "yes" | "1") => DebugParallel::On,
            Some("regress") => DebugParallel::Regress,
            _ => DebugParallel::Off,
        };
        ParallelOptions {
            workers_per_gather: number("max_parallel_workers_per_gather").map_or(2, |n| n as u32),
            setup_cost: number("parallel_setup_cost").unwrap_or(standard.setup_cost),
            tuple_cost: number("parallel_tuple_cost").unwrap_or(standard.tuple_cost),
            min_table_scan_pages: pages("min_parallel_table_scan_size").unwrap_or(standard.min_table_scan_pages),
            min_index_scan_pages: pages("min_parallel_index_scan_size").unwrap_or(standard.min_index_scan_pages),
            hash: get("enable_parallel_hash").is_none_or(|v| v == "on"),
            gathermerge: get("enable_gathermerge").is_none_or(|v| v == "on"),
            leader_participation: get("parallel_leader_participation").is_none_or(|v| v == "on"),
            append: get("enable_parallel_append").is_none_or(|v| v == "on"),
            debug,
        }
    }
}

/// `debug_parallel_query`.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugParallel {
    #[default]
    Off,
    On,
    Regress,
}

impl Default for ParallelOptions {
    /// No parallel plans: who plans without the session's settings runs serially.
    fn default() -> Self {
        ParallelOptions {
            workers_per_gather: 0,
            setup_cost: 1000.0,
            tuple_cost: 0.1,
            min_table_scan_pages: 1024.0,
            min_index_scan_pages: 64.0,
            hash: true,
            gathermerge: true,
            leader_participation: true,
            append: true,
            debug: DebugParallel::Off,
        }
    }
}

/// Planner-internal metadata carried on [`PlanNode`] between passes; never stored in EXPLAIN `props`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanHints {
    /// Deferred `Gather` / `Gather Merge` metadata emitted by `optimizer/planner.rs`, materialized
    /// after `narrow.rs` and `setrefs.rs` complete. Unconditionally cleared by [`parallelize`].
    pub deferred_gather: Option<Box<DeferredGatherSpec>>,
    /// True when `optimizer/planner.rs` partial-path costing already handled this subtree so
    /// [`parallelize`] skips redundant post-hoc `descend()` rewrites.
    pub planner_handled: bool,
    /// True on a `Partial HashAggregate` whose grouping keys cover the full partition key
    /// (`patype == PARTITIONWISE_AGGREGATE_FULL`), so `push_partial_agg_into_append` matches
    /// PG 18.7 `planner.c:7604, 8382` when any child lacks a partial path.
    pub full_part_agg: bool,
}

impl PlanHints {
    /// Merge hints from an elided wrapper node into its surviving child without overwriting a
    /// `deferred_gather` already attached to the child.
    pub(crate) fn merge_into(self, target: &mut PlanHints) {
        if target.deferred_gather.is_none() {
            target.deferred_gather = self.deferred_gather;
        }
        target.planner_handled |= self.planner_handled;
        target.full_part_agg |= self.full_part_agg;
    }
}

/// Planner-chosen `Gather` / `Gather Merge` metadata carried past `narrow.rs` and `setrefs.rs`.
#[derive(Clone, Debug, PartialEq)]
pub struct DeferredGatherSpec {
    pub workers: u32,
    pub single_copy: bool,
    pub is_merge: bool,
    pub hidden: bool,
    pub serial: Vec<usize>,
    pub append_aware: bool,
    pub est: Estimate,
    /// When set on an `Aggregate(Simple)` node, split it into `Final -> Gather [Merge] -> Partial`
    /// using the planner-chosen partial and gather estimates (so `setrefs.rs` sees `AggSplit::Simple`).
    pub split_agg: Option<DeferredAggSplit>,
}

/// Planner-chosen partial/final aggregate split carried inside [`DeferredGatherSpec`].
#[derive(Clone, Debug, PartialEq)]
pub struct DeferredAggSplit {
    pub partial_strategy: AggStrategy,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
}

/// Attach a deferred gather marker to the first node below `node` that `setrefs` will not elide.
pub(crate) fn attach_deferred_gather(node: &mut PlanNode, spec: &DeferredGatherSpec) {
    if let NodeKind::Project(p) = &mut node.kind {
        let identity = p.shown.is_none()
            && p.exprs.len() == p.input.vars.len()
            && p.exprs.iter().zip(&p.input.vars).all(|(a, b)| a == b);
        if identity {
            attach_deferred_gather(&mut p.input, spec);
            return;
        }
    }
    node.hints.deferred_gather = Some(Box::new(spec.clone()));
}

/// Mark `node` (at the first non-identity node) as already handled by `optimizer/planner.rs`.
pub(crate) fn mark_planner_handled(node: &mut PlanNode) {
    if let NodeKind::Project(p) = &mut node.kind {
        let identity = p.shown.is_none()
            && p.exprs.len() == p.input.vars.len()
            && p.exprs.iter().zip(&p.input.vars).all(|(a, b)| a == b);
        if identity {
            mark_planner_handled(&mut p.input);
            return;
        }
    }
    node.hints.planner_handled = true;
}

fn strip_markers(node: &mut PlanNode, clear_parallel_hash: bool) {
    node.hints = PlanHints { full_part_agg: node.hints.full_part_agg, ..PlanHints::default() };
    if clear_parallel_hash
        && let NodeKind::HashJoin(h) = &mut node.kind {
            h.parallel = false;
        }
    for child in node.children_mut() {
        strip_markers(child, clear_parallel_hash);
    }
}

fn finalize_merge_keys(node: &PlanNode, parent_agg_keys: Option<&[BoundExpr]>) -> Vec<SortKeySpec> {
    match &node.kind {
        NodeKind::Sort(s) => s.keys.clone(),
        NodeKind::Aggregate(a) if a.split == AggSplit::Partial => {
            let NodeKind::Sort(s) = &a.input.kind else { return Vec::new() };
            let mut out = Vec::with_capacity(s.keys.len());
            for key in &s.keys {
                let slot = a.group_keys.iter().position(|g| g == &key.expr);
                let expr = match (slot, parent_agg_keys) {
                    (Some(i), Some(final_keys)) => final_keys.get(i).cloned(),
                    (Some(i), None) => Some(BoundExpr::input_ref(i as u32, key.expr.ty)),
                    _ => return Vec::new(),
                };
                match expr {
                    Some(expr) => out.push(SortKeySpec { expr, ..key.clone() }),
                    None => return Vec::new(),
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Compute PG `get_parallel_divisor` for `workers` and leader participation.
pub(crate) fn parallel_divisor(workers: u32, leader_participation: bool) -> f64 {
    let mut divisor = f64::from(workers.max(1));
    if leader_participation {
        divisor += (1.0 - 0.3 * divisor).max(0.0);
    }
    divisor.max(1.0)
}

/// Apply a planner-chosen partial/final aggregate split on `node`.
fn apply_deferred_agg_split(cx: Cx<'_, '_>, node: &mut PlanNode, spec: &DeferredGatherSpec, split: &DeferredAggSplit) -> bool {
    let NodeKind::Aggregate(a) = &node.kind else { return false };
    if a.split != AggSplit::Simple || a.grouping_sets.is_some() || !crate::optimizer::parallel_fallback::splittable(cx.st, a) {
        return false;
    }
    let sorted_partial = matches!(split.partial_strategy, AggStrategy::Sorted) && !a.group_keys.is_empty();
    let merge = if spec.is_merge && sorted_partial {
        match &a.input.kind {
            NodeKind::Sort(s) if s.limit.is_none() => s.keys.clone(),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let workers = spec.workers.max(1);
    crate::optimizer::parallel_fallback::build_partial_final_agg(
        node,
        crate::optimizer::parallel_fallback::PartialFinalAggSpec {
            partial_strategy: Some(split.partial_strategy),
            divisor: parallel_divisor(workers, cx.st.ctx.options.parallel.leader_participation),
            workers,
            single_copy: spec.single_copy,
            merge,
            hidden: spec.hidden,
            serial: &spec.serial,
            append_aware: spec.append_aware,
            partial_est: split.partial_est,
            gather_est: split.gather_est,
            final_est: spec.est,
        },
    )
}

/// Materialize deferred gather markers emitted by `optimizer/planner.rs`.
/// Returns `(materialized_any, saw_handled)`.
fn materialize_deferred(cx: Cx<'_, '_>, node: &mut PlanNode, parent_agg_keys: Option<&[BoundExpr]>) -> (bool, bool) {
    let mut handled = std::mem::take(&mut node.hints.planner_handled);
    let mut materialized = false;
    let own_final_keys = match &node.kind {
        NodeKind::Aggregate(a) if a.split == AggSplit::Final => Some(a.group_keys.clone()),
        _ => None,
    };
    let child_keys = own_final_keys.as_deref();
    for child in node.children_mut() {
        let (m, h) = materialize_deferred(cx, child, child_keys);
        materialized |= m;
        handled |= h;
    }
    if let Some(spec) = node.hints.deferred_gather.take() {
        let spec = *spec;
        if let Some(split) = &spec.split_agg {
            if apply_deferred_agg_split(cx, node, &spec, split) {
                materialized = true;
                handled = true;
            }
        } else {
            let merge = if spec.is_merge { finalize_merge_keys(node, parent_agg_keys) } else { Vec::new() };
            if !spec.is_merge || !merge.is_empty() {
                let child = take(node);
                let mut g = gather(child, spec.workers.max(1), spec.single_copy, merge, spec.hidden, spec.append_aware);
                if let NodeKind::Gather(gn) = &mut g.kind {
                    gn.serial = spec.serial;
                }
                g.est = spec.est;
                *node = g;
                materialized = true;
                handled = true;
            }
        }
    }
    (materialized, handled)
}

pub(crate) fn contains_gather(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Gather(_)) || node.children().into_iter().any(contains_gather)
}

fn clear_dangling_parallel_hash(node: &mut PlanNode, under_gather: bool) {
    let under_gather = under_gather || matches!(node.kind, NodeKind::Gather(_));
    if !under_gather
        && let NodeKind::HashJoin(h) = &mut node.kind {
            h.parallel = false;
        }
    for child in node.children_mut() {
        clear_dangling_parallel_hash(child, under_gather);
    }
}

fn strip_gathers_and_markers(node: &mut PlanNode) {
    for child in node.children_mut() {
        strip_gathers_and_markers(child);
    }
    node.hints = PlanHints::default();
    if let NodeKind::HashJoin(h) = &mut node.kind {
        h.parallel = false;
    }
    if matches!(node.kind, NodeKind::Gather(_)) {
        let placeholder = PlanNode::new(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)), Vec::new());
        if let NodeKind::Gather(g) = std::mem::replace(&mut node.kind, placeholder.kind) {
            *node = g.input;
        }
    } else if matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Final && matches!(&a.input.kind, NodeKind::Aggregate(p) if p.split == AggSplit::Partial))
        && let NodeKind::Aggregate(a) = &mut node.kind {
            let placeholder = PlanNode::new(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)), Vec::new());
            let prev = std::mem::replace(&mut a.input, placeholder);
            if let NodeKind::Aggregate(p) = prev.kind {
                a.input = p.input;
                a.split = AggSplit::Simple;
                a.strategy = p.strategy;
            }
        }
}

/// Ensure native `Gather` nodes emitted before `explain::annotate_plan` (which replaces
/// `node.props`) carry `"Workers Planned"` / `"Single Copy"`, and finalize-over-gather `Group Key`
/// entries wrap expressions in parentheses matching PG EXPLAIN.
fn ensure_gather_props(node: &mut PlanNode) {
    match &mut node.kind {
        NodeKind::Gather(g) => {
            if !node.props.iter().any(|p| p.key == "Workers Planned") {
                node.props.push(Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(g.workers)) });
            }
            if g.single_copy && !node.props.iter().any(|p| p.key == "Single Copy") {
                node.props.push(Prop { key: "Single Copy".to_string(), value: PropValue::Bool(true) });
            }
            apply_gather_input_props(&mut node.props, &mut g.input);
        }
        NodeKind::Aggregate(a) if a.split == AggSplit::Final && matches!(a.input.kind, NodeKind::Gather(_)) => {
            crate::optimizer::parallel_fallback::wrap_group_key_props(&mut node.props);
        }
        _ => {}
    }
    for child in node.children_mut() {
        ensure_gather_props(child);
    }
}

/// Add the `Gather` nodes to a finished plan.
pub(crate) fn parallelize(st: &PlannerState<'_>, plan: &mut Plan) -> Result<()> {
    let options = &st.ctx.options;
    let p = &options.parallel;
    if p.workers_per_gather == 0
        || !matches!(plan.kind, PlanKind::Select | PlanKind::Populate)
        || options.cursor_scroll
        || writes_or_locks(&plan.root)
        || !plan.ctes.is_empty()
        || plan.deps.functions.iter().any(|f| parallel_class(st, *f) == b'u')
        || unsafe_anywhere(st, plan)
    {
        strip_gathers_and_markers(&mut plan.root);
        for def in &mut plan.subplans { strip_gathers_and_markers(&mut def.plan); }
        for cte in &mut plan.ctes {
            match &mut cte.body {
                crate::plan::CteBodyPlan::Query(p) | crate::plan::CteBodyPlan::Modify(p) => strip_gathers_and_markers(p),
                crate::plan::CteBodyPlan::Recursive { non_recursive: nr, recursive: r, .. } => { strip_gathers_and_markers(nr); strip_gathers_and_markers(r); }
            }
        }
        return Ok(());
    }
    // Init plans run by themselves, so each may have workers of its own.
    let subplans = plan.subplans.clone();
    let cx = Cx { st, subplans: &subplans };
    let mut gathered = false;
    for def in plan.subplans.iter_mut().filter(|def| def.is_initplan && def.n_params == 0) {
        let (mat, handled) = materialize_deferred(cx, &mut def.plan, None);
        let has_native = contains_gather(&def.plan);
        if mat || handled || has_native {
            clear_dangling_parallel_hash(&mut def.plan, false);
            ensure_gather_props(&mut def.plan);
            gathered |= mat || has_native;
        } else {
            gathered |= crate::optimizer::parallel_fallback::descend(cx.st, cx.subplans, &mut def.plan, st.orders_rows)?;
        }
    }
    for def in plan.subplans.iter_mut().filter(|def| !(def.is_initplan && def.n_params == 0)) {
        strip_markers(&mut def.plan, true);
        ensure_gather_props(&mut def.plan);
    }
    let subplans = plan.subplans.clone();
    let cx = Cx { st, subplans: &subplans };
    let (mat, handled) = materialize_deferred(cx, &mut plan.root, None);
    let has_native = contains_gather(&plan.root);
    if mat || handled || has_native {
        clear_dangling_parallel_hash(&mut plan.root, false);
        ensure_gather_props(&mut plan.root);
        gathered |= mat || has_native;
    } else {
        // Fallback for shapes not yet handled by `optimizer/planner.rs` partial paths
        // (including legacy `join.rs` fallbacks and unhandled upper shapes).
        gathered |= crate::optimizer::parallel_fallback::descend(cx.st, cx.subplans, &mut plan.root, st.orders_rows)?;
    }
    crate::optimizer::parallel_append_agg::wrap_partitionwise_simple_agg_sort(cx.st, cx.subplans, &mut plan.root);
    crate::optimizer::parallel_append_agg::split_gather_append_initplans(cx.st, cx.subplans, &mut plan.root);
    strip_full_part_agg_props(&mut plan.root);
    crate::optimizer::parallel_fallback::mark_serial(cx.st, &mut plan.root);
    for def in &mut plan.subplans {
        strip_full_part_agg_props(&mut def.plan);
    }
    ensure_gather_props(&mut plan.root);
    if !gathered && p.debug != DebugParallel::Off && plan.subplans.is_empty() && runs_in_worker_with(cx.st, cx.subplans, &plan.root) {
        let hidden = p.debug == DebugParallel::Regress;
        let child = take(&mut plan.root);
        let est = child.est;
        plan.root = gather(child, 1, true, Vec::new(), hidden, p.append);
        plan.root.est = Estimate { startup_cost: est.startup_cost + p.setup_cost, total_cost: est.total_cost + p.setup_cost + p.tuple_cost * est.rows, ..est };
    }
    Ok(())
}

/// What the pass knows of the statement.
#[derive(Clone, Copy)]
struct Cx<'s, 'a> {
    st: &'s PlannerState<'a>,
    subplans: &'s [SubPlanDef],
}

#[path = "parallel_gather.rs"]
mod parallel_gather;
pub(crate) use parallel_gather::*;

#[cfg(test)]
#[path = "parallel_tests.rs"]
mod tests;
