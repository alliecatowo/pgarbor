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

/// Whether the rows of the subtree can be shared out: each row of the result comes from one row of a driving scan.
pub(crate) fn splits(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::SeqScan(s) => s.tid.is_none() && s.sample.is_none(),
        NodeKind::IndexScan(s) => s.method.is_none(),
        NodeKind::BitmapHeapScan(_) => true,
        NodeKind::Filter(n) => splits(&n.input),
        NodeKind::Project(n) => splits(&n.input),
        NodeKind::HashJoin(n) => {
            matches!(n.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&n.outer)
        }
        NodeKind::NestedLoop(n) => {
            matches!(n.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&n.outer)
        }
        NodeKind::MergeJoin(n) => {
            matches!(n.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&n.left)
        }
        // A Merge Append reads its members in turn by their keys, which shared out rows would not allow.
        NodeKind::Append(n) => n.prune.is_none() && n.merge.is_empty() && !n.children.is_empty() && n.children.iter().all(splits),
        _ => false,
    }
}

/// How the work on a subtree that splits comes out: the workers to plan, and the cost that is not shared out.
pub(crate) struct Partial {
    pub(crate) workers: u32,
    pub(crate) divisor: f64,
    fixed_cost: f64,
}

impl Partial {
    pub(crate) fn cost(&self, serial: f64) -> f64 {
        self.fixed_cost + (serial - self.fixed_cost).max(0.0) / self.divisor
    }
}

/// `compute_parallel_worker` and `get_parallel_divisor` for the driving scans; `None` when the tables are too small.
pub(crate) fn partial(st: &PlannerState<'_>, subplans: &[SubPlanDef], node: &PlanNode) -> Result<Option<Partial>> {
    let cx = Cx { st, subplans };
    let p = &cx.st.ctx.options.parallel;
    if !splits(node) || !runs_in_worker_with(cx.st, cx.subplans, node) {
        return Ok(None);
    }
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    let (mut workers, mut io) = (0u32, 0.0);
    for scan in &scans {
        let (table, index_oid) = match &scan.kind {
            NodeKind::SeqScan(s) => (&s.table, None),
            NodeKind::IndexScan(s) => (&s.table, Some(s.index.oid)),
            NodeKind::BitmapHeapScan(s) => (&s.table, None),
            _ => continue,
        };
        let Some(rel) = RelEstimate::of(cx.st, table.oid)? else { return Ok(None) };
        let index = index_oid.is_some();
        // An index scan reads the part of the table its rows are on; its own size gates parallelism
        // against `min_parallel_index_scan_size` (PG `compute_parallel_worker`).
        let idx_pages = index_oid.and_then(|oid| {
            let snap = cx.st.ctx.env.snapshot();
            let stats = snap.relation_stats(table.oid)?;
            stats.index(oid).map(|i| f64::from(i.pages.max(0)))
        });
        let pages = if index { (rel.pages * (scan.est.rows / rel.tuples.max(1.0)).min(1.0)).ceil() } else { rel.pages };
        let gate_pages = if let Some(ip) = idx_pages { ip } else { pages };
        let min_pages = if index { p.min_index_scan_pages } else { p.min_table_scan_pages };
        // What reading costs, the part that is not shared out, is no more than the scan's cost without its rows.
        io += pages.min((scan.est.total_cost - scan.est.rows * 0.01).max(0.0));
        let option = workers_option(cx, table.oid);
        // A member of an Append is worth a worker however small it is (PG `compute_parallel_worker`).
        let member = matches!(node.kind, NodeKind::Append(_));
        workers = workers.max(match option {
            Some(n) => n,
            None if gate_pages < min_pages && !member => 0,
            None => {
                let (mut n, mut threshold) = (1, min_pages.max(1.0));
                while gate_pages >= threshold * 3.0 && n < p.workers_per_gather {
                    n += 1;
                    threshold *= 3.0;
                }
                n
            }
        });
    }
    // PG gives a parallel Append more workers the more members it has.
    if matches!(node.kind, NodeKind::Append(_)) && !p.append {
        // Without a parallel Append every member needs a partial path of its own.
        let off = |scan: &&PlanNode| match &scan.kind {
            NodeKind::SeqScan(s) => workers_option(cx, s.table.oid) == Some(0),
            NodeKind::IndexScan(s) => workers_option(cx, s.table.oid) == Some(0),
            _ => false,
        };
        if scans.iter().any(off) {
            return Ok(None);
        }
    } else if matches!(node.kind, NodeKind::Append(_)) && !scans.is_empty() {
        workers = workers.max((scans.len() as u32).max(1).ilog2() + 1);
    }
    let workers = workers.min(p.workers_per_gather);
    if workers == 0 {
        return Ok(None);
    }
    let divisor = parallel_divisor(workers, p.leader_participation);
    Ok(Some(Partial { workers, divisor, fixed_cost: io + inner_cost(node) }))
}

pub(crate) fn workers_option_for(st: &PlannerState<'_>, table: Oid) -> Option<u32> {
    let relation = st.ctx.env.snapshot().relation(table)?;
    relation.options.iter().find_map(|o| o.strip_prefix("parallel_workers=")?.parse::<u32>().ok())
}

fn workers_option(cx: Cx<'_, '_>, table: Oid) -> Option<u32> {
    workers_option_for(cx.st, table)
}

/// The cost of the join inputs that every participant reads for itself.
fn inner_cost(node: &PlanNode) -> f64 {
    match &node.kind {
        NodeKind::HashJoin(n) => n.inner.est.total_cost + inner_cost(&n.outer),
        NodeKind::NestedLoop(n) => inner_cost(&n.outer),
        NodeKind::MergeJoin(n) => n.right.est.total_cost + inner_cost(&n.left),
        _ => node.children().into_iter().map(inner_cost).sum(),
    }
}

pub(crate) fn take(node: &mut PlanNode) -> PlanNode {
    let empty = NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None));
    let mut placeholder = node.clone_without_children(empty);
    std::mem::swap(node, &mut placeholder);
    placeholder
}

/// Align `Gather`'s `Output:` with PostgreSQL `show_plan_tlist` and push projected expressions
/// from a hidden `Project` onto the underlying plain scan (PG `apply_scanjoin_target_to_paths`).
fn apply_gather_input_props(props: &mut [Prop], input: &mut PlanNode) {
    // Push the unparenthesized projected `Output:` onto the underlying plain scan first, only when
    // the projected expressions compute non-trivial values (not a narrow pass-through Project that
    // could inherit a Gather Output computed above Gather) and contain no function calls or subplans
    // (so parallel-restricted calls stay above the scan while plain ROW casts push down).
    if let NodeKind::Project(p) = &mut input.kind
        && p.shown.is_none()
        && p.exprs.iter().any(|e| !matches!(e.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_)))
        && !p.exprs.iter().any(|e| e.any(&mut |x| matches!(&x.kind, ExprKind::FuncCall(_) | ExprKind::SubPlan(_) | ExprKind::SubLink(_))))
        && let Some(out_prop) = props.iter().find(|prop| prop.key == "Output").cloned()
    {
        let mut target = &mut p.input;
        loop {
            match target.kind {
                NodeKind::Filter(ref f) if !f.gate => {
                    let NodeKind::Filter(f) = &mut target.kind else { unreachable!() };
                    target = &mut f.input;
                }
                _ => break,
            }
        }
        if matches!(target.kind, NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_))
            && let Some(existing) = target.props.iter_mut().find(|prop| prop.key == "Output") {
                existing.value = out_prop.value;
            }
    }
    // The entries of the Gather are PG Vars over those of its input, and a Var of what is no Var itself prints in
    // parentheses. A `Result` or hidden `Project` has its expressions at hand, one for each entry.
    let (projected_exprs, is_project) = match &input.kind {
        NodeKind::Result(r) => (Some(r.exprs.as_slice()), false),
        NodeKind::Project(p) if p.shown.is_none() => (Some(p.exprs.as_slice()), true),
        _ => (None, false),
    };
    if let Some(exprs) = projected_exprs {
        for prop in props {
            if prop.key != "Output" {
                continue;
            }
            if let PropValue::List(items) = &mut prop.value
                && items.len() == exprs.len()
            {
                for (item, expr) in items.iter_mut().zip(exprs) {
                    if !matches!(expr.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_))
                        && !(is_project && item.starts_with('(') && item.ends_with(')'))
                    {
                        *item = format!("({item})");
                    }
                }
            }
        }
    }
}

pub(crate) fn gather(mut input: PlanNode, workers: u32, single_copy: bool, merge: Vec<SortKeySpec>, hidden: bool, append: bool) -> PlanNode {
    // Only a parallel Append takes its members in another order than a serial one.
    if !single_copy && append {
        dearest_first(&mut input);
    }
    let mut node = input.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    node.hints = PlanHints::default();
    node.props = input.props.iter().filter(|p| p.key == "Output").cloned().collect();
    apply_gather_input_props(&mut node.props, &mut input);
    node.props.push(Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(workers)) });
    if single_copy {
        node.props.push(Prop { key: "Single Copy".to_string(), value: PropValue::Bool(true) });
    }
    node.kind = NodeKind::Gather(Box::new(GatherNode { input, workers, single_copy, merge, hidden, serial: Vec::new(), append_aware: append }));
    node
}

/// The participants of a parallel Append take its dearest members first (PG `create_append_path`).
pub(crate) fn dearest_first(node: &mut PlanNode) {
    match &mut node.kind {
        NodeKind::Append(n) if n.prune.is_none() && n.merge.is_empty() => {
            n.children.sort_by(|a, b| b.est.startup_cost.total_cmp(&a.est.startup_cost).then(b.est.total_cost.total_cmp(&a.est.total_cost)));
        }
        NodeKind::HashJoin(n) => dearest_first(&mut n.outer),
        NodeKind::NestedLoop(n) => dearest_first(&mut n.outer),
        NodeKind::MergeJoin(n) => dearest_first(&mut n.left),
        NodeKind::Project(n) => dearest_first(&mut n.input),
        NodeKind::Filter(n) => dearest_first(&mut n.input),
        NodeKind::Sort(n) => dearest_first(&mut n.input),
        NodeKind::Aggregate(n) => dearest_first(&mut n.input),
        _ => {}
    }
}

/// Whether the rows of the subtree come in an order that a plain `Gather` would lose.
pub(crate) fn has_order(node: &PlanNode) -> bool {
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    !node.ordering.is_empty() || scans.iter().any(|scan| matches!(scan.kind, NodeKind::IndexScan(_)))
}

fn strip_full_part_agg_props(node: &mut PlanNode) {
    node.hints.full_part_agg = false;
    crate::optimizer::parallel_append_agg::clear_append_rotation(node);
    for child in node.children_mut() {
        strip_full_part_agg_props(child);
    }
}

pub(crate) fn collect_subtree_exprs<'a>(node: &'a PlanNode, out: &mut Vec<&'a BoundExpr>) {
    crate::setrefs::collect_exprs(&node.kind, out);
    for child in node.children() {
        collect_subtree_exprs(child, out);
    }
}

pub(crate) fn per_worker(node: &mut PlanNode, divisor: f64) {
    node.est.rows = (node.est.rows / divisor).round().max(1.0);
}

/// Whether `agg` supports two-phase partial/final aggregation via its built-in combine method
/// or a user-defined `COMBINEFUNC` (PG `finalize_aggregate` / `can_partial_agg`).
pub(crate) fn agg_combinable(st: &PlannerState<'_>, agg: Oid, name: &str) -> bool {
    if agg < 16384 {
        return pgarbor_types::agg::combinable(name);
    }
    st.ctx.env.snapshot().aggregate_def(agg).is_some_and(|d| {
        d.kind == b'n' && d.combinefn != 0 && d.serialfn == 0 && d.deserialfn == 0
    })
}

#[cfg(test)]
#[path = "parallel_tests.rs"]
mod tests;
