//! Parallel plans (PG `standard_planner` and the partial paths of `allpaths.c` / `planner.c`), as one pass over the
//! finished plan: the serial plan's shape and join order stay, and `Gather` or `Gather Merge` goes above the part
//! that several threads can run when PostgreSQL's cost parameters make that the cheaper way.
//!
//! A `Gather` mixes up the rows of its participants. Where a step above reads the order of its input, or the statement
//! has an `ORDER BY`, only `Gather Merge` over a sort goes in.
//!
//! What runs in the participants: the driving scan ([`PlanNode::driving_scans`]) hands each row to one of them,
//! the other inputs of joins are read by each. Aggregates are split into a partial and a final step.

use pgarbor_catalog::model::relation::Persistence;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data::proc_costs::builtin_parallel;
use pgarbor_types::catalog_data::Volatility;

use crate::context::PlannerState;
use crate::plan::{AggregateNode,
    AggSplit, AggStrategy, DistinctStrategy, Estimate, GatherNode, JoinType, NodeKind, Plan, PlanKind, PlanNode, Prop, PropValue, SortKeySpec, SubPlanDef,
};
use crate::relstats::RelEstimate;

mod distinct;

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

/// Internal prop marking a node where `optimizer/planner.rs` chose a `Gather` or `Gather Merge`
/// node to be materialized after `narrow.rs` and `setrefs.rs` complete. Unconditionally stripped by
/// [`parallelize`].
pub(crate) const DEFERRED_GATHER_PROP: &str = "__pgarbor_deferred_gather";

/// Internal prop marking a subtree already handled by `optimizer/planner.rs` partial-path costing
/// so `parallel::parallelize` skips redundant post-hoc `descend()` rewrites on it. Unconditionally
/// stripped by [`parallelize`].
pub(crate) const PLANNER_HANDLED_PROP: &str = "__pgarbor_planner_handled";

/// Internal prop marking a `Partial HashAggregate` whose grouping keys cover the full partition
/// key (`patype == PARTITIONWISE_AGGREGATE_FULL`), so `push_partial_agg_into_append` matches
/// PG 18.7 `planner.c:7604, 8382` when any child lacks a partial path. Unconditionally stripped.
pub(crate) const FULL_PART_AGG_PROP: &str = "__pgarbor_full_part_agg";

/// Planner-chosen `Gather` / `Gather Merge` metadata carried past `narrow.rs` and `setrefs.rs`.
#[derive(Clone, Debug)]
pub(crate) struct DeferredGatherSpec {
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
#[derive(Clone, Debug)]
pub(crate) struct DeferredAggSplit {
    pub partial_strategy: AggStrategy,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
}

fn encode_f64_bits(x: f64) -> i64 {
    x.to_bits() as i64
}

fn decode_f64_bits(bits: i64) -> f64 {
    f64::from_bits(bits as u64)
}

fn agg_strategy_code(strategy: AggStrategy) -> i64 {
    match strategy {
        AggStrategy::Plain => 0,
        AggStrategy::Sorted => 1,
        AggStrategy::Hashed => 2,
    }
}

fn decode_agg_strategy(code: i64) -> AggStrategy {
    match code {
        1 => AggStrategy::Sorted,
        2 => AggStrategy::Hashed,
        _ => AggStrategy::Plain,
    }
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
    let serial = spec.serial.iter().map(|i| i.to_string()).collect();
    let mut fields = vec![
        Prop { key: "workers".to_string(), value: PropValue::Int(i64::from(spec.workers)) },
        Prop { key: "single_copy".to_string(), value: PropValue::Bool(spec.single_copy) },
        Prop { key: "is_merge".to_string(), value: PropValue::Bool(spec.is_merge) },
        Prop { key: "hidden".to_string(), value: PropValue::Bool(spec.hidden) },
        Prop { key: "append_aware".to_string(), value: PropValue::Bool(spec.append_aware) },
        Prop { key: "serial".to_string(), value: PropValue::List(serial) },
        Prop { key: "startup".to_string(), value: PropValue::Int(encode_f64_bits(spec.est.startup_cost)) },
        Prop { key: "total".to_string(), value: PropValue::Int(encode_f64_bits(spec.est.total_cost)) },
        Prop { key: "rows".to_string(), value: PropValue::Int(encode_f64_bits(spec.est.rows)) },
        Prop { key: "width".to_string(), value: PropValue::Int(i64::from(spec.est.width)) },
    ];
    if let Some(split) = &spec.split_agg {
        fields.push(Prop { key: "split_partial_strategy".to_string(), value: PropValue::Int(agg_strategy_code(split.partial_strategy)) });
        fields.push(Prop { key: "split_partial_startup".to_string(), value: PropValue::Int(encode_f64_bits(split.partial_est.startup_cost)) });
        fields.push(Prop { key: "split_partial_total".to_string(), value: PropValue::Int(encode_f64_bits(split.partial_est.total_cost)) });
        fields.push(Prop { key: "split_partial_rows".to_string(), value: PropValue::Int(encode_f64_bits(split.partial_est.rows)) });
        fields.push(Prop { key: "split_partial_width".to_string(), value: PropValue::Int(i64::from(split.partial_est.width)) });
        fields.push(Prop { key: "split_gather_startup".to_string(), value: PropValue::Int(encode_f64_bits(split.gather_est.startup_cost)) });
        fields.push(Prop { key: "split_gather_total".to_string(), value: PropValue::Int(encode_f64_bits(split.gather_est.total_cost)) });
        fields.push(Prop { key: "split_gather_rows".to_string(), value: PropValue::Int(encode_f64_bits(split.gather_est.rows)) });
        fields.push(Prop { key: "split_gather_width".to_string(), value: PropValue::Int(i64::from(split.gather_est.width)) });
    }
    node.props.retain(|p| p.key != DEFERRED_GATHER_PROP);
    node.props.push(Prop { key: DEFERRED_GATHER_PROP.to_string(), value: PropValue::Group(fields) });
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
    if !node.props.iter().any(|p| p.key == PLANNER_HANDLED_PROP) {
        node.props.push(Prop { key: PLANNER_HANDLED_PROP.to_string(), value: PropValue::Bool(true) });
    }
}

fn take_deferred_gather(node: &mut PlanNode) -> Option<DeferredGatherSpec> {
    let at = node.props.iter().position(|p| p.key == DEFERRED_GATHER_PROP)?;
    let PropValue::Group(fields) = node.props.remove(at).value else { return None };
    let get_int = |k: &str| fields.iter().find(|p| p.key == k).and_then(|p| match p.value { PropValue::Int(v) => Some(v), _ => None });
    let get_bool = |k: &str| fields.iter().find(|p| p.key == k).and_then(|p| match p.value { PropValue::Bool(v) => Some(v), _ => None });
    let serial = fields
        .iter()
        .find(|p| p.key == "serial")
        .and_then(|p| match &p.value {
            PropValue::List(items) => Some(items.iter().filter_map(|s| s.parse::<usize>().ok()).collect()),
            _ => None,
        })
        .unwrap_or_default();
    let split_agg = get_int("split_partial_strategy").map(|code| DeferredAggSplit {
        partial_strategy: decode_agg_strategy(code),
        partial_est: Estimate {
            startup_cost: decode_f64_bits(get_int("split_partial_startup").unwrap_or(0)),
            total_cost: decode_f64_bits(get_int("split_partial_total").unwrap_or(0)),
            rows: decode_f64_bits(get_int("split_partial_rows").unwrap_or(0)),
            width: get_int("split_partial_width").unwrap_or(0).max(0) as u32,
        },
        gather_est: Estimate {
            startup_cost: decode_f64_bits(get_int("split_gather_startup").unwrap_or(0)),
            total_cost: decode_f64_bits(get_int("split_gather_total").unwrap_or(0)),
            rows: decode_f64_bits(get_int("split_gather_rows").unwrap_or(0)),
            width: get_int("split_gather_width").unwrap_or(0).max(0) as u32,
        },
    });
    Some(DeferredGatherSpec {
        workers: get_int("workers").unwrap_or(0).max(0) as u32,
        single_copy: get_bool("single_copy").unwrap_or(false),
        is_merge: get_bool("is_merge").unwrap_or(false),
        hidden: get_bool("hidden").unwrap_or(false),
        append_aware: get_bool("append_aware").unwrap_or(true),
        serial,
        est: Estimate {
            startup_cost: decode_f64_bits(get_int("startup").unwrap_or(0)),
            total_cost: decode_f64_bits(get_int("total").unwrap_or(0)),
            rows: decode_f64_bits(get_int("rows").unwrap_or(0)),
            width: get_int("width").unwrap_or(0).max(0) as u32,
        },
        split_agg,
    })
}

fn strip_markers(node: &mut PlanNode, clear_parallel_hash: bool) {
    node.props.retain(|p| p.key != DEFERRED_GATHER_PROP && p.key != PLANNER_HANDLED_PROP && p.key != FULL_PART_AGG_PROP);
    if clear_parallel_hash {
        if let NodeKind::HashJoin(h) = &mut node.kind {
            h.parallel = false;
        }
    }
    for child in node.children_mut() {
        strip_markers(child, clear_parallel_hash);
    }
}

fn take_planner_handled(node: &mut PlanNode) -> bool {
    let before = node.props.len();
    node.props.retain(|p| p.key != PLANNER_HANDLED_PROP);
    node.props.len() != before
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

/// Apply a planner-chosen partial/final aggregate split on `node`.
fn apply_deferred_agg_split(cx: Cx<'_, '_>, node: &mut PlanNode, spec: &DeferredGatherSpec, split: &DeferredAggSplit) -> bool {
    let NodeKind::Aggregate(a) = &node.kind else { return false };
    if a.split != AggSplit::Simple || a.grouping_sets.is_some() || !splittable(cx.st, a) {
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
    let mut partial_node = take(node);
    let mut final_node = partial_node.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    let NodeKind::Aggregate(a) = &mut partial_node.kind else { return false };
    let mut combine = a.clone();
    combine.split = AggSplit::Final;
    a.split = AggSplit::Partial;
    a.strategy = split.partial_strategy;
    a.having = None;
    let mut divisor = f64::from(spec.workers.max(1));
    if cx.st.ctx.options.parallel.leader_participation {
        divisor += (1.0 - 0.3 * divisor).max(0.0);
    }
    let divisor = divisor.max(1.0);
    per_worker(&mut a.input, divisor);
    if let NodeKind::Sort(s) = &mut a.input.kind {
        per_worker(&mut s.input, divisor);
    }
    partial_node.props.retain(|prop| prop.key != "Filter");
    partial_node.est = split.partial_est;
    for prop in &mut final_node.props {
        if prop.key == "Group Key" {
            if let PropValue::List(items) = &mut prop.value {
                for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('(')) {
                    *item = format!("({item})");
                }
            }
        }
    }
    let mut gathered = gather(partial_node, spec.workers.max(1), spec.single_copy, merge, spec.hidden, spec.append_aware);
    if let NodeKind::Gather(gn) = &mut gathered.kind {
        gn.serial = spec.serial.clone();
    }
    gathered.est = split.gather_est;
    combine.input = gathered;
    final_node.kind = NodeKind::Aggregate(combine);
    final_node.est = spec.est;
    *node = final_node;
    true
}

/// Materialize deferred gather markers emitted by `optimizer/planner.rs`.
/// Returns `(materialized_any, saw_handled)`.
fn materialize_deferred(cx: Cx<'_, '_>, node: &mut PlanNode, parent_agg_keys: Option<&[BoundExpr]>) -> (bool, bool) {
    let mut handled = take_planner_handled(node);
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
    if let Some(spec) = take_deferred_gather(node) {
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

fn contains_gather(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Gather(_)) || node.children().into_iter().any(contains_gather)
}

fn contains_distinct(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Distinct(_)) || node.children().into_iter().any(contains_distinct)
}

fn clear_dangling_parallel_hash(node: &mut PlanNode, under_gather: bool) {
    let under_gather = under_gather || matches!(node.kind, NodeKind::Gather(_));
    if !under_gather {
        if let NodeKind::HashJoin(h) = &mut node.kind {
            h.parallel = false;
        }
    }
    for child in node.children_mut() {
        clear_dangling_parallel_hash(child, under_gather);
    }
}

fn strip_gathers_and_markers(node: &mut PlanNode) {
    for child in node.children_mut() {
        strip_gathers_and_markers(child);
    }
    node.props.retain(|p| p.key != DEFERRED_GATHER_PROP && p.key != PLANNER_HANDLED_PROP && p.key != FULL_PART_AGG_PROP);
    if let NodeKind::HashJoin(h) = &mut node.kind {
        h.parallel = false;
    }
    if matches!(node.kind, NodeKind::Gather(_)) {
        let placeholder = PlanNode::new(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)), Vec::new());
        if let NodeKind::Gather(g) = std::mem::replace(&mut node.kind, placeholder.kind) {
            *node = g.input;
        }
    } else if matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Final && matches!(&a.input.kind, NodeKind::Aggregate(p) if p.split == AggSplit::Partial)) {
        if let NodeKind::Aggregate(a) = &mut node.kind {
            let placeholder = PlanNode::new(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)), Vec::new());
            let prev = std::mem::replace(&mut a.input, placeholder);
            if let NodeKind::Aggregate(p) = prev.kind {
                a.input = p.input;
                a.split = AggSplit::Simple;
                a.strategy = p.strategy;
            }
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
            for prop in &mut node.props {
                if prop.key == "Group Key" {
                    if let PropValue::List(items) = &mut prop.value {
                        for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('(')) {
                            *item = format!("({item})");
                        }
                    }
                }
            }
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
        for def in &mut plan.subplans {
            strip_gathers_and_markers(&mut def.plan);
        }
        return Ok(());
    }
    // Init plans run by themselves, so each may have workers of its own.
    let subplans = plan.subplans.clone();
    let cx = Cx { st, subplans: &subplans };
    let mut gathered = false;
    for def in plan.subplans.iter_mut().filter(|def| def.is_initplan && def.n_params == 0) {
        if contains_distinct(&def.plan) {
            strip_markers(&mut def.plan, true);
            if !contains_gather(&def.plan) {
                gathered |= descend(cx, &mut def.plan, st.orders_rows)?;
            } else {
                clear_dangling_parallel_hash(&mut def.plan, false);
                ensure_gather_props(&mut def.plan);
                gathered = true;
            }
            continue;
        }
        let (mat, handled) = materialize_deferred(cx, &mut def.plan, None);
        let has_native = contains_gather(&def.plan);
        if mat || handled || has_native {
            clear_dangling_parallel_hash(&mut def.plan, false);
            ensure_gather_props(&mut def.plan);
            gathered |= mat || has_native;
        } else {
            gathered |= descend(cx, &mut def.plan, st.orders_rows)?;
        }
    }
    for def in plan.subplans.iter_mut().filter(|def| !(def.is_initplan && def.n_params == 0)) {
        strip_markers(&mut def.plan, true);
        ensure_gather_props(&mut def.plan);
    }
    let subplans = plan.subplans.clone();
    let cx = Cx { st, subplans: &subplans };
    if contains_distinct(&plan.root) {
        // Keep deferred gathers placed below `DISTINCT` (e.g. `Unique -> Nested Loop -> Gather Merge -> Sort`);
        // only fall back to post-hoc `descend` when no gather was materialized below.
        let (mat, handled) = materialize_deferred(cx, &mut plan.root, None);
        let has_native = contains_gather(&plan.root);
        if mat || handled || has_native {
            clear_dangling_parallel_hash(&mut plan.root, false);
            ensure_gather_props(&mut plan.root);
            gathered |= mat || has_native;
        } else {
            strip_markers(&mut plan.root, true);
            gathered |= descend(cx, &mut plan.root, st.orders_rows)?;
        }
    } else {
        let (mat, handled) = materialize_deferred(cx, &mut plan.root, None);
        let has_native = contains_gather(&plan.root);
        if mat || handled || has_native {
            clear_dangling_parallel_hash(&mut plan.root, false);
            ensure_gather_props(&mut plan.root);
            gathered |= mat || has_native;
        } else {
            // Fallback for shapes not yet handled by `optimizer/planner.rs` partial paths
            // (including legacy `join.rs` fallbacks and unhandled upper shapes).
            gathered |= descend(cx, &mut plan.root, st.orders_rows)?;
        }
    }
    wrap_partitionwise_simple_agg_sort(cx, &mut plan.root);
    split_gather_append_initplans(cx, &mut plan.root);
    restore_nested_append_levels(cx, &mut plan.root);
    if options.enable_partitionwise_aggregate {
        push_partial_agg_into_append(cx, &mut plan.root);
    }
    strip_full_part_agg_props(&mut plan.root);
    mark_serial(cx, &mut plan.root);
    insert_partial_agg_sort(st, &mut plan.root);
    for def in &mut plan.subplans {
        strip_full_part_agg_props(&mut def.plan);
        insert_partial_agg_sort(st, &mut def.plan);
    }
    ensure_gather_props(&mut plan.root);
    if !gathered && p.debug != DebugParallel::Off && plan.subplans.is_empty() && runs_in_worker(cx, &plan.root) {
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

fn writes_or_locks(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::ModifyTable(_) | NodeKind::LockRows(_) | NodeKind::BindCtes(_))
        || node.children().into_iter().any(writes_or_locks)
}

pub(crate) fn parallel_class(st: &PlannerState<'_>, function: Oid) -> u8 {
    match st.ctx.env.snapshot().function(function) {
        Some(f) if function >= 16384 => f.parallel,
        _ => builtin_parallel(function),
    }
}

/// `proparallel` as `max_parallel_hazard` ranks it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Hazard {
    Safe,
    Restricted,
    Unsafe,
}

pub(crate) fn function_hazard(st: &PlannerState<'_>, function: Oid) -> Hazard {
    match parallel_class(st, function) {
        b's' => Hazard::Safe,
        b'r' => Hazard::Restricted,
        _ => Hazard::Unsafe,
    }
}

fn cast_hazard(st: &PlannerState<'_>, steps: &[CastStep]) -> Hazard {
    let step = |step: &CastStep| match step {
        CastStep::Func { proc, .. } => function_hazard(st, *proc),
        CastStep::ArrayCoerce { elem_plan } => cast_hazard(st, &elem_plan.steps),
        CastStep::DomainCheck { .. } => Hazard::Restricted,
        _ => Hazard::Safe,
    };
    steps.iter().map(step).max().unwrap_or(Hazard::Safe)
}

/// The hazard of what this node of an expression calls itself (`check_functions_in_node`), without its arguments.
pub(crate) fn node_hazard(st: &PlannerState<'_>, x: &BoundExpr) -> Hazard {
    let op = |proc: Oid| function_hazard(st, proc);
    match &x.kind {
        ExprKind::FuncCall(f) => op(f.func),
        ExprKind::Op(o) => op(o.op.proc),
        ExprKind::DistinctFrom(d) => op(d.eq.proc),
        ExprKind::NullIf(n) => op(n.eq.proc),
        ExprKind::ScalarArrayOp(a) => op(a.op.proc),
        ExprKind::RowCompare(r) => r.ops.iter().map(|o| op(o.proc)).max().unwrap_or(Hazard::Safe),
        ExprKind::Cast(c) => cast_hazard(st, &c.plan.steps),
        // The domain's constraints are not looked into (clauses.c).
        ExprKind::CoerceToDomain(_) => Hazard::Restricted,
        _ => Hazard::Safe,
    }
}

/// Whether some expression of the plan calls a parallel unsafe function, which rules out any `Gather`.
fn unsafe_anywhere(st: &PlannerState<'_>, plan: &Plan) -> bool {
    let mut nodes: Vec<&PlanNode> = vec![&plan.root];
    nodes.extend(plan.subplans.iter().map(|def| &def.plan));
    let mut found = false;
    while let Some(node) = nodes.pop() {
        let mut exprs = Vec::new();
        crate::setrefs::collect_exprs(&node.kind, &mut exprs);
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                found |= node_hazard(st, x) == Hazard::Unsafe;
                !found
            });
        }
        nodes.extend(node.children());
    }
    found
}

/// PG `is_parallel_safe`: `e` can be computed in a worker. A value of a row of another query level is only in the leader.
pub(crate) fn is_parallel_safe(st: &PlannerState<'_>, e: &BoundExpr) -> bool {
    let outer = |x: &BoundExpr| match &x.kind {
        ExprKind::Column(c) => c.levels_up > 0,
        ExprKind::OuterRef(_) => true,
        _ => false,
    };
    !e.any(&mut |x| outer(x)) && safe_expr(Cx { st, subplans: &st.subplans }, e)
}

/// Whether a worker can run `node` as a whole.
pub(crate) fn is_node_safe(st: &PlannerState<'_>, node: &PlanNode) -> bool {
    runs_in_worker(Cx { st, subplans: &st.subplans }, node)
}

/// Whether a worker can read `table`, and the storage parameter `parallel_workers` of it.
pub(crate) fn table_in_worker(st: &PlannerState<'_>, table: Oid) -> (bool, Option<u32>) {
    let stored = st.ctx.env.snapshot().relation(table).is_some_and(|r| r.kind.has_storage() && r.persistence != Persistence::Temp);
    (stored, workers_option(Cx { st, subplans: &[] }, table))
}

/// Whether `node` or any descendant is a `Limit`.
fn contains_limit(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Limit(_)) || node.children().into_iter().any(contains_limit)
}

/// Whether `e` can be computed by any participant: no sub-plan, and only parallel safe functions.
fn safe_expr(cx: Cx<'_, '_>, e: &BoundExpr) -> bool {
    let mut safe = true;
    e.walk(&mut |x: &BoundExpr| {
        safe &= match &x.kind {
            ExprKind::SubLink(_) => false,
            ExprKind::SubPlan(call) => {
                // Correlated SubPlans receive outer-row params and cannot run safely in workers.
                call.args.is_empty()
                    && cx.subplans.iter().find(|def| def.id == call.plan_id).is_some_and(|def| {
                        if def.volatility == Volatility::Volatile || def.n_params > 0 {
                            return false;
                        }
                        // Deterministic, parallel-safe uncorrelated InitPlans may contain a Gather
                        // (and a Limit when the leader evaluates and broadcasts the value via
                        // `node_gather.rs` `Leader::initplans`).
                        let broadcastable = matches!(
                            def.kind,
                            pgarbor_sql::ir::SubLinkKind::Exists
                                | pgarbor_sql::ir::SubLinkKind::Scalar
                                | pgarbor_sql::ir::SubLinkKind::Row
                                | pgarbor_sql::ir::SubLinkKind::Array
                        );
                        let allow_gather = def.is_initplan && def.n_params == 0 && (!contains_limit(&def.plan) || broadcastable);
                        runs_in_worker_mode(cx, &def.plan, allow_gather)
                    })
            }
            _ => node_hazard(cx.st, x) == Hazard::Safe,
        };
        safe
    });
    safe
}

fn correlated(e: &BoundExpr) -> bool {
    let mut found = false;
    e.walk(&mut |x: &BoundExpr| {
        found |= matches!(&x.kind, ExprKind::SubPlan(call) if !call.args.is_empty());
        !found
    });
    found
}

/// Whether a participant can run the whole subtree.
fn runs_in_worker(cx: Cx<'_, '_>, node: &PlanNode) -> bool {
    runs_in_worker_mode(cx, node, false)
}

fn runs_in_worker_mode(cx: Cx<'_, '_>, node: &PlanNode, allow_gather: bool) -> bool {
    let stored = |oid: Oid| {
        cx.st.ctx.env.snapshot().relation(oid).is_some_and(|r| r.kind.has_storage() && r.persistence != Persistence::Temp)
    };
    let kind_runs = match &node.kind {
        NodeKind::SeqScan(s) => stored(s.table.oid),
        NodeKind::IndexScan(s) => stored(s.table.oid),
        NodeKind::BitmapHeapScan(s) => stored(s.table.oid),
        NodeKind::Aggregate(a) => a.aggs.iter().all(|c| parallel_class(cx.st, c.agg) == b's'),
        NodeKind::Gather(_) => allow_gather,
        NodeKind::Result(_)
        | NodeKind::BitmapIndexScan(_)
        | NodeKind::BitmapOr(_)
        | NodeKind::BitmapAnd(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::Filter(_)
        | NodeKind::Project(_)
        | NodeKind::ProjectSet(_)
        | NodeKind::NestedLoop(_)
        | NodeKind::HashJoin(_)
        | NodeKind::MergeJoin(_)
        | NodeKind::WindowAgg(_)
        | NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Append(_)
        | NodeKind::Materialize(_)
        | NodeKind::Memoize(_) => true,
        _ => false,
    };
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    kind_runs && exprs.into_iter().all(|e| safe_expr(cx, e)) && node.children().into_iter().all(|c| runs_in_worker_mode(cx, c, allow_gather))
}

/// Whether the rows of the subtree can be shared out: each row of the result comes from one row of a driving scan.
fn splits(node: &PlanNode) -> bool {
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
struct Partial {
    workers: u32,
    divisor: f64,
    fixed_cost: f64,
}

impl Partial {
    fn cost(&self, serial: f64) -> f64 {
        self.fixed_cost + (serial - self.fixed_cost).max(0.0) / self.divisor
    }
}

/// `compute_parallel_worker` and `get_parallel_divisor` for the driving scans; `None` when the tables are too small.
fn partial(cx: Cx<'_, '_>, node: &PlanNode) -> Result<Option<Partial>> {
    let p = &cx.st.ctx.options.parallel;
    if !splits(node) || !runs_in_worker(cx, node) {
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
    let mut divisor = f64::from(workers);
    if p.leader_participation {
        divisor += (1.0 - 0.3 * f64::from(workers)).max(0.0);
    }
    Ok(Some(Partial { workers, divisor, fixed_cost: io + inner_cost(node) }))
}

fn workers_option(cx: Cx<'_, '_>, table: Oid) -> Option<u32> {
    let relation = cx.st.ctx.env.snapshot().relation(table)?;
    relation.options.iter().find_map(|o| o.strip_prefix("parallel_workers=")?.parse::<u32>().ok())
}

/// Note for each `Gather` which members of its parallel Append have no partial path (including
/// exclusive nonpartial whole-aggregate children), and put `parallel_workers = 0` members first
/// (PG `create_append_path`).
fn mark_serial(cx: Cx<'_, '_>, node: &mut PlanNode) {
    if let NodeKind::Gather(g) = &mut node.kind {
        let serial = |scan: &PlanNode| match &scan.kind {
            NodeKind::SeqScan(s) => workers_option(cx, s.table.oid) == Some(0),
            NodeKind::IndexScan(s) => workers_option(cx, s.table.oid) == Some(0),
            _ => false,
        };
        if g.append_aware && !g.single_copy {
            serial_first(&mut g.input, &serial);
        }
        let mut nonpartial_ptrs = std::collections::HashSet::new();
        if g.append_aware && !g.single_copy {
            collect_nonpartial_append_scans(cx.st, &g.input, &mut nonpartial_ptrs);
        }
        let mut scans = Vec::new();
        g.input.driving_scans(&mut scans);
        g.serial = scans
            .iter()
            .enumerate()
            .filter(|(_, scan)| serial(scan) || nonpartial_ptrs.contains(&(std::ptr::from_ref(**scan) as usize)))
            .map(|(at, _)| at)
            .collect();
    }
    node.children_mut().into_iter().for_each(|child| mark_serial(cx, child));
}

fn collect_nonpartial_append_scans(st: &PlannerState<'_>, node: &PlanNode, out: &mut std::collections::HashSet<usize>) {
    match &node.kind {
        NodeKind::Append(n) if n.prune.is_none() && n.merge.is_empty() => {
            for child in &n.children {
                if whole_aggregate(st, child) || is_simple_agg(child) {
                    let mut scans = Vec::new();
                    child.driving_scans(&mut scans);
                    for s in scans {
                        out.insert(std::ptr::from_ref(s) as usize);
                    }
                }
            }
        }
        NodeKind::HashJoin(n) => collect_nonpartial_append_scans(st, &n.outer, out),
        NodeKind::NestedLoop(n) => collect_nonpartial_append_scans(st, &n.outer, out),
        NodeKind::MergeJoin(n) => collect_nonpartial_append_scans(st, &n.left, out),
        NodeKind::Project(n) => collect_nonpartial_append_scans(st, &n.input, out),
        NodeKind::Filter(n) => collect_nonpartial_append_scans(st, &n.input, out),
        NodeKind::Sort(n) => collect_nonpartial_append_scans(st, &n.input, out),
        NodeKind::Aggregate(n) => collect_nonpartial_append_scans(st, &n.input, out),
        _ => {}
    }
}

fn serial_first(node: &mut PlanNode, serial: &dyn Fn(&PlanNode) -> bool) {
    if let NodeKind::Append(n) = &mut node.kind {
        if n.prune.is_none() && n.merge.is_empty() {
            n.children.sort_by_key(|child| {
                let mut scans = Vec::new();
                child.driving_scans(&mut scans);
                !scans.iter().all(|&scan| serial(scan))
            });
        }
    } else {
        node.children_mut().into_iter().for_each(|child| serial_first(child, serial));
    }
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

fn take(node: &mut PlanNode) -> PlanNode {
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
        if matches!(target.kind, NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_)) {
            if let Some(existing) = target.props.iter_mut().find(|prop| prop.key == "Output") {
                existing.value = out_prop.value;
            }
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

fn gather(mut input: PlanNode, workers: u32, single_copy: bool, merge: Vec<SortKeySpec>, hidden: bool, append: bool) -> PlanNode {
    // Only a parallel Append takes its members in another order than a serial one.
    if !single_copy && append {
        dearest_first(&mut input);
    }
    let mut node = input.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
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
fn dearest_first(node: &mut PlanNode) {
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
fn has_order(node: &PlanNode) -> bool {
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    !node.ordering.is_empty() || scans.iter().any(|scan| matches!(scan.kind, NodeKind::IndexScan(_)))
}

fn wrap_partitionwise_simple_agg_sort(cx: Cx<'_, '_>, node: &mut PlanNode) {
    let p = &cx.st.ctx.options.parallel;
    if p.append
        && p.gathermerge
        && p.workers_per_gather > 0
        && !contains_gather(node)
        && let NodeKind::Sort(s) = &node.kind
        && s.limit.is_none()
        && runs_in_worker(cx, node)
        && let Some((wanted, max_child)) = partitionwise_simple_agg(&s.input)
    {
        let workers = wanted.min(p.workers_per_gather);
        let mut divisor = f64::from(workers);
        if p.leader_participation {
            divisor += (1.0 - 0.3 * f64::from(workers)).max(0.0);
        }
        let divisor = divisor.max(1.0);
        let (est, input) = (node.est, s.input.est);
        let worker_cost = max_child.max(input.total_cost / divisor) + (est.total_cost - input.total_cost).max(0.0) / divisor;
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
        wrap_partitionwise_simple_agg_sort(cx, child);
    }
}

/// PG `select_parallel:1217`: when a `Gather` wraps a `Parallel Append` whose children reference
/// distinct uncorrelated `InitPlan`s containing `Limit` or `Gather`, split it back into
/// `Append -> [Gather -> child_i, ...]` so each branch owns its own `Gather` and `InitPlan`.
fn split_gather_append_initplans(cx: Cx<'_, '_>, node: &mut PlanNode) {
    let split = match &node.kind {
        NodeKind::Gather(g) if !g.single_copy && g.merge.is_empty() => match &g.input.kind {
            NodeKind::Append(a) if a.prune.is_none() && a.merge.is_empty() && a.children.len() >= 2 => {
                let mut distinct_ext = std::collections::HashSet::new();
                let mut branches_with_ext = 0usize;
                for child in &a.children {
                    let mut exprs = Vec::new();
                    collect_subtree_exprs(child, &mut exprs);
                    let mut found_here = false;
                    for e in exprs {
                        e.walk(&mut |x: &BoundExpr| {
                            if let ExprKind::SubPlan(sp) = &x.kind {
                                if let Some(def) = cx.subplans.iter().find(|d| d.id == sp.plan_id) {
                                    if def.is_initplan
                                        && def.n_params == 0
                                        && (contains_limit(&def.plan) || contains_gather(&def.plan))
                                    {
                                        distinct_ext.insert(def.id);
                                        found_here = true;
                                    }
                                }
                            }
                            true
                        });
                    }
                    if found_here {
                        branches_with_ext += 1;
                    }
                }
                branches_with_ext >= 2 && distinct_ext.len() >= 2
            }
            _ => false,
        },
        _ => false,
    };
    if split {
        let p = &cx.st.ctx.options.parallel;
        let mut orig = take(node);
        let orig_est = orig.est;
        let orig_props = std::mem::take(&mut orig.props);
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
                let mut gnode = gather(child, workers, false, Vec::new(), hidden, append_aware);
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
        let mut app_node = PlanNode::new(
            NodeKind::Append(crate::plan::AppendNode {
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
        app_node.props.retain(|prop| prop.key != "Workers Planned" && prop.key != "Single Copy");
        app_node.vars = orig_vars;
        app_node.ordering = orig_ordering;
        app_node.level = orig_level;
        app_node.est = Estimate { startup_cost: startup, total_cost: total, rows, width: orig_est.width };
        *node = app_node;
        return;
    }
    for child in node.children_mut() {
        split_gather_append_initplans(cx, child);
    }
}

fn strip_full_part_agg_props(node: &mut PlanNode) {
    node.props.retain(|p| p.key != FULL_PART_AGG_PROP);
    for child in node.children_mut() {
        strip_full_part_agg_props(child);
    }
}

/// Restore distinct query levels on nested `Parallel Append` children of a `Gather -> Parallel Append`
/// when sibling inner `Append` nodes reference distinct uncorrelated `InitPlan`s (PG `partition_prune:4371`),
/// so `explain_fmt::same_query_level` keeps each branch's `InitPlan` attached to its own inner `Append`
/// rather than hoisting both onto `Gather`.
fn restore_nested_append_levels(cx: Cx<'_, '_>, node: &mut PlanNode) {
    if let NodeKind::Gather(g) = &mut node.kind
        && !g.single_copy
        && g.merge.is_empty()
        && let NodeKind::Append(outer) = &mut g.input.kind
        && outer.prune.is_none()
        && outer.merge.is_empty()
        && outer.children.len() >= 2
        && outer.children.iter().all(|c| matches!(&c.kind, NodeKind::Append(inner) if inner.merge.is_empty()))
    {
        let mut distinct_inits = std::collections::HashSet::new();
        let mut per_child_inits = 0usize;
        let mut child_levels = Vec::with_capacity(outer.children.len());
        for child in &outer.children {
            let mut exprs = Vec::new();
            collect_subtree_exprs(child, &mut exprs);
            let mut here = false;
            for e in exprs {
                e.walk(&mut |x: &BoundExpr| {
                    if let ExprKind::SubPlan(sp) = &x.kind
                        && cx.subplans.iter().any(|d| d.id == sp.plan_id && d.is_initplan && d.n_params == 0)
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
            let inner_level = match &child.kind {
                NodeKind::Append(inner) => inner.children.first().map(|gc| gc.level),
                _ => None,
            };
            child_levels.push(inner_level);
        }
        if per_child_inits >= 2 && distinct_inits.len() >= 2 {
            let outer_level = g.input.level;
            for (idx, child) in outer.children.iter_mut().enumerate() {
                if child.level == outer_level {
                    child.level = match child_levels.get(idx).copied().flatten() {
                        Some(lvl) if lvl != outer_level => lvl,
                        _ => (1u32 << 30) + idx as u32,
                    };
                }
            }
            // Match PG 18.7 `create_append_path` (`append_startup_cost_compare`) tie-breaking for
            // equal-cost nested `Parallel Append` children with distinct uncorrelated `InitPlan`s
            // (`partition_prune:4373`: `InitPlan 2` precedes `InitPlan 1`, keeping positional leaf
            // scan aliases aligned with rtable order).
            let first_est = outer.children[0].est;
            let equal_cost = outer.children.iter().all(|c| {
                c.est.startup_cost.total_cmp(&first_est.startup_cost).is_eq()
                    && c.est.total_cost.total_cmp(&first_est.total_cost).is_eq()
            });
            if equal_cost {
                let before_aliases: Vec<Vec<String>> = outer.children.iter().map(collect_leaf_aliases).collect();
                outer.children.rotate_left(1);
                for (child, target_aliases) in outer.children.iter_mut().zip(before_aliases) {
                    let old_aliases = collect_leaf_aliases(child);
                    if old_aliases.len() == target_aliases.len() {
                        let pairs: Vec<(String, String)> = old_aliases
                            .into_iter()
                            .zip(target_aliases)
                            .filter(|(old, new)| old != new)
                            .collect();
                        if !pairs.is_empty() {
                            let mut idx = 0usize;
                            rewrite_leaf_aliases_and_props(child, &pairs, &mut idx);
                        }
                    }
                }
            }
        }
    }
    for child in node.children_mut() {
        restore_nested_append_levels(cx, child);
    }
}

fn collect_leaf_aliases(node: &PlanNode) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(n: &PlanNode, out: &mut Vec<String>) {
        match &n.kind {
            NodeKind::SeqScan(s) => out.push(s.table.alias.clone()),
            NodeKind::IndexScan(s) => out.push(s.table.alias.clone()),
            NodeKind::BitmapHeapScan(s) => out.push(s.table.alias.clone()),
            _ => {
                for child in n.children() {
                    walk(child, out);
                }
            }
        }
    }
    walk(node, &mut out);
    out
}

fn rewrite_leaf_aliases_and_props(node: &mut PlanNode, pairs: &[(String, String)], idx: &mut usize) {
    let mut own_alias = None;
    match &mut node.kind {
        NodeKind::SeqScan(s) => {
            if let Some((_, new_alias)) = pairs.get(*idx) {
                own_alias = Some((s.table.alias.clone(), new_alias.clone()));
                s.table.alias.clone_from(new_alias);
            }
            *idx += 1;
        }
        NodeKind::IndexScan(s) => {
            if let Some((_, new_alias)) = pairs.get(*idx) {
                own_alias = Some((s.table.alias.clone(), new_alias.clone()));
                s.table.alias.clone_from(new_alias);
            }
            *idx += 1;
        }
        NodeKind::BitmapHeapScan(s) => {
            if let Some((_, new_alias)) = pairs.get(*idx) {
                own_alias = Some((s.table.alias.clone(), new_alias.clone()));
                s.table.alias.clone_from(new_alias);
            }
            *idx += 1;
        }
        _ => {
            for child in node.children_mut() {
                rewrite_leaf_aliases_and_props(child, pairs, idx);
            }
        }
    }
    if let Some((old_alias, new_alias)) = own_alias {
        node.props = requalify_props(&node.props, &old_alias, &new_alias);
    } else if !pairs.is_empty() {
        for prop in &mut node.props {
            if !matches!(prop.key.as_str(), "Group Key" | "Output" | "Filter" | "Index Cond" | "Sort Key") {
                continue;
            }
            for (old_alias, new_alias) in pairs {
                match &mut prop.value {
                    PropValue::Text(t) => *t = requalify_alias(t, old_alias, new_alias),
                    PropValue::List(items) => {
                        for t in items {
                            *t = requalify_alias(t, old_alias, new_alias);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn collect_subtree_exprs<'a>(node: &'a PlanNode, out: &mut Vec<&'a BoundExpr>) {
    crate::setrefs::collect_exprs(&node.kind, out);
    for child in node.children() {
        collect_subtree_exprs(child, out);
    }
}

fn scan_alias_of(node: &PlanNode) -> Option<&str> {
    match &node.kind {
        NodeKind::SeqScan(s) => Some(s.table.alias.as_str()),
        NodeKind::IndexScan(s) => Some(s.table.alias.as_str()),
        NodeKind::BitmapHeapScan(s) => Some(s.table.alias.as_str()),
        _ => node.children().first().and_then(|c| scan_alias_of(c)),
    }
}

fn requalify_alias(s: &str, old_alias: &str, new_alias: &str) -> String {
    if old_alias.is_empty() || new_alias.is_empty() || old_alias == new_alias {
        return s.to_string();
    }
    let needle = format!("{old_alias}.");
    let repl = format!("{new_alias}.");
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if s[i..].starts_with(&needle) && (i == 0 || !is_ident(bytes[i - 1])) {
            out.push_str(&repl);
            i += needle.len();
        } else if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn old_alias_from_group_key(props: &[Prop]) -> Option<String> {
    let gk = props.iter().find(|p| p.key == "Group Key")?;
    let first = match &gk.value {
        PropValue::List(items) => items.first()?.as_str(),
        PropValue::Text(t) => t.as_str(),
        _ => return None,
    };
    let dot = first.find('.')?;
    let start = first[..dot]
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .map_or(0, |i| i + 1);
    let alias = &first[start..dot];
    (!alias.is_empty()).then(|| alias.to_string())
}

fn requalify_props(props: &[Prop], old_alias: &str, new_alias: &str) -> Vec<Prop> {
    props
        .iter()
        .map(|p| {
            if !matches!(p.key.as_str(), "Group Key" | "Output") {
                return p.clone();
            }
            let value = match &p.value {
                PropValue::Text(t) => PropValue::Text(requalify_alias(t, old_alias, new_alias)),
                PropValue::List(items) => PropValue::List(
                    items.iter().map(|t| requalify_alias(t, old_alias, new_alias)).collect(),
                ),
                other => other.clone(),
            };
            Prop { key: p.key.clone(), value }
        })
        .collect()
}

fn is_nonpartial_append_child(cx: Cx<'_, '_>, child: &PlanNode) -> bool {
    let mut scans = Vec::new();
    child.driving_scans(&mut scans);
    !scans.is_empty()
        && scans.iter().all(|s| match &s.kind {
            NodeKind::SeqScan(ss) => workers_option(cx, ss.table.oid) == Some(0),
            NodeKind::IndexScan(ss) => workers_option(cx, ss.table.oid) == Some(0),
            _ => false,
        })
}

fn partial_agg_per_row_cost(cx: Cx<'_, '_>, agg: &AggregateNode) -> f64 {
    let work: f64 = agg
        .aggs
        .iter()
        .map(|c| {
            1.0 + c
                .args
                .iter()
                .map(|arg| crate::qual_order::per_row(cx.st.ctx.env, cx.subplans, arg))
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

/// Check whether `push_partial_agg_into_append` will push `Partial HashAggregate` inside the
/// `Append` beneath `Gather` `node` (clearing `Append::rels`). Shared with `explain_names.rs`
/// so `name_ranges` preserves the parent RTE alias whenever `Partial HashAggregate` stays above
/// `Parallel Append` (`partition_aggregate:1466,1500`).
pub(crate) fn will_push_partial_agg_into_append(st: &PlannerState<'_>, node: &PlanNode) -> Option<*const PlanNode> {
    if !st.ctx.options.enable_partitionwise_aggregate {
        return None;
    }
    let NodeKind::Gather(g) = &node.kind else { return None };
    if g.single_copy || !g.append_aware {
        return None;
    }
    let cx = Cx { st, subplans: &st.subplans };
    let (input_ptr, is_full_pw, any_nonpartial, per_row_cost, partial_rows, partial_total, app_ref) =
        inspect_partial_agg_append(cx, &g.input)?;
    if is_full_pw && any_nonpartial {
        return None;
    }
    if any_nonpartial && !partial_agg_push_is_cheaper(cx, app_ref, g.workers, per_row_cost, partial_rows, partial_total) {
        return None;
    }
    Some(input_ptr)
}

fn inspect_partial_agg_append<'a>(
    cx: Cx<'_, '_>,
    partial_node: &'a PlanNode,
) -> Option<(*const PlanNode, bool, bool, f64, f64, f64, &'a crate::plan::AppendNode)> {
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
    let is_full_pw = partial_node.props.iter().any(|p| p.key == FULL_PART_AGG_PROP)
        || first_leaf_oid.is_some_and(|oid| {
            crate::partition_agg::is_full_partkey_grouping_prop(cx.st, oid, &partial_node.props)
                || is_full_partkey_exprs(cx.st, oid, &a.group_keys)
        });
    let any_np = app.children.iter().any(|c| is_nonpartial_append_child(cx, c));
    Some((
        std::ptr::from_ref(input),
        is_full_pw,
        any_np,
        partial_agg_per_row_cost(cx, a),
        partial_node.est.rows,
        partial_node.est.total_cost,
        app,
    ))
}

fn partial_agg_push_is_cheaper(
    cx: Cx<'_, '_>,
    app: &crate::plan::AppendNode,
    workers: u32,
    per_row_cost: f64,
    partial_rows: f64,
    partial_total: f64,
) -> bool {
    let mut nonpartial_totals = Vec::new();
    let mut partial_sum = 0.0_f64;
    for child in &app.children {
        let c_total = child.est.total_cost + per_row_cost * child.est.rows.max(1.0);
        if is_nonpartial_append_child(cx, child) {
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

/// Push `Partial HashAggregate` below an `Append` directly inside `Gather [Merge]` (running after
/// `setrefs.rs` so `Finalize` keys/aggs and `Gather.merge` are already resolved). Covers PG 18.7
/// `partition_aggregate:1207` (sub-partitions), `1281`, `1387`, and `1424`, while keeping
/// `Partial HashAggregate -> Parallel Append` for `partition_aggregate:1463, 1497` (`patype == FULL`
/// with any nonpartial `parallel_workers = 0` partition) and whenever nonpartial scheduling makes
/// pushing more expensive than aggregating above `Parallel Append`.
fn push_partial_agg_into_append(cx: Cx<'_, '_>, node: &mut PlanNode) {
    for child in node.children_mut() {
        push_partial_agg_into_append(cx, child);
    }
    let NodeKind::Gather(g) = &mut node.kind else { return };
    if g.single_copy || !g.append_aware {
        return;
    }
    let Some((_, is_full_pw, any_nonpartial, per_row_cost, partial_rows, partial_total, app_ref)) =
        inspect_partial_agg_append(cx, &g.input)
    else {
        return;
    };
    // PG 18.7 `planner.c:7604, 8382`: for FULL partitionwise aggregation, `create_partial_grouping_paths`
    // skips any child that has no partial path (`parallel_workers = 0`), invalidating partial
    // partitionwise grouping (`partition_aggregate:1463, 1497`).
    if is_full_pw && any_nonpartial {
        g.input.props.retain(|p| p.key != FULL_PART_AGG_PROP);
        return;
    }
    // When PARTIAL partitionwise aggregation mixes nonpartial and partial children (or all nonpartial),
    // compare parallel-aware Append cost of pushing vs keeping `Partial HashAggregate` above `Append`.
    if any_nonpartial
        && !partial_agg_push_is_cheaper(cx, app_ref, g.workers, per_row_cost, partial_rows, partial_total)
    {
        g.input.props.retain(|p| p.key != FULL_PART_AGG_PROP);
        return;
    }
    let mut partial = take(&mut g.input);
    let partial_est = partial.est;
    let mut partial_props = std::mem::take(&mut partial.props);
    partial_props.retain(|p| p.key != FULL_PART_AGG_PROP);
    let partial_out = std::mem::take(&mut partial.out);
    let partial_level = partial.level;
    let NodeKind::Aggregate(mut agg) = partial.kind else { return };
    let empty_node = PlanNode::new(NodeKind::Append(crate::plan::AppendNode::default()), Vec::new());
    let raw_input = std::mem::replace(&mut agg.input, empty_node);
    let (mut app, proj_shell) = match raw_input.kind {
        NodeKind::Project(mut p) => {
            let below = std::mem::replace(&mut p.input, PlanNode::new(NodeKind::Append(crate::plan::AppendNode::default()), Vec::new()));
            let NodeKind::Append(app) = below.kind else { return };
            (
                app,
                Some(PlanNode {
                    kind: NodeKind::Project(p),
                    out: raw_input.out,
                    est: raw_input.est,
                    props: raw_input.props,
                    vars: raw_input.vars,
                    ordering: raw_input.ordering,
                    level: raw_input.level,
                }),
            )
        }
        NodeKind::Append(app) => (app, None),
        _ => return,
    };
    let old_alias = old_alias_from_group_key(&partial_props)
        .or_else(|| app.children.first().and_then(scan_alias_of).map(str::to_string))
        .unwrap_or_default();
    let total_rows: f64 = app.children.iter().map(|c| c.est.rows.max(1.0)).sum::<f64>().max(1.0);
    let app_cost = app.children.iter().map(|c| c.est.total_cost).sum::<f64>();
    let agg_overhead = (partial_est.total_cost - app_cost).max(0.0);
    let mut children = Vec::with_capacity(app.children.len());
    for child in std::mem::take(&mut app.children) {
        let share = (child.est.rows.max(1.0) / total_rows).min(1.0);
        let child_alias = scan_alias_of(&child).unwrap_or("").to_string();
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
        one_node.props = requalify_props(&partial_props, &old_alias, &child_alias);
        one_node.est = Estimate {
            startup_cost: est_total,
            total_cost: est_total,
            rows: (partial_est.rows * share).ceil().max(1.0),
            width: partial_est.width,
        };
        children.push(one_node);
    }
    let out_prop = partial_props.iter().find(|p| p.key == "Output").cloned();
    let mut app_node = PlanNode::new(
        NodeKind::Append(crate::plan::AppendNode {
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
    app_node.est = partial_est;
    if let Some(out_prop) = out_prop {
        app_node.props.push(out_prop);
    }
    dearest_first(&mut app_node);
    g.input = app_node;
}

/// Insert a `Sort` node between `Gather Merge` and `Partial HashAggregate` (or an `Append` of
/// `Partial HashAggregate` children) so the plan matches PostgreSQL's
/// `Finalize GroupAggregate -> Gather Merge -> Sort -> [Parallel Append ->] Partial HashAggregate` shape.
fn insert_partial_agg_sort(st: &PlannerState<'_>, node: &mut PlanNode) {
    for child in node.children_mut() {
        insert_partial_agg_sort(st, child);
    }
    let NodeKind::Gather(g) = &mut node.kind else { return };
    if g.merge.is_empty() {
        return;
    }
    let sample_agg = match &g.input.kind {
        NodeKind::Aggregate(a) if a.split == AggSplit::Partial && a.strategy == AggStrategy::Hashed => Some(&g.input),
        NodeKind::Append(app)
            if !app.children.is_empty()
                && app.children.iter().all(|c| {
                    matches!(&c.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Partial && a.strategy == AggStrategy::Hashed)
                }) =>
        {
            app.children.first()
        }
        _ => None,
    };
    let Some(sample_agg) = sample_agg else { return };
    let merge_keys = g.merge.clone();
    let mut sort_props = Vec::new();
    if let Some(out_prop) = g.input.props.iter().find(|p| p.key == "Output") {
        sort_props.push(out_prop.clone());
    }
    if let Some(group_key) = sample_agg.props.iter().find(|p| p.key == "Group Key") {
        let mut value = group_key.value.clone();
        if let PropValue::List(items) = &mut value {
            for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('(')) {
                *item = format!("({item})");
            }
        }
        sort_props.push(Prop { key: "Sort Key".to_string(), value });
    }
    let partial = take(&mut g.input);
    let partial_est = partial.est;
    let sort_size = crate::scan_cost::SortSize {
        rows: partial_est.rows.max(1.0),
        width: f64::from(partial_est.width),
        kept: None,
        memory: st.ctx.options.work_mem,
    };
    let sort_cost = crate::scan_cost::Cost { startup: partial_est.total_cost, total: partial_est.total_cost }.sorted(sort_size);
    let mut sort_node = partial.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    sort_node.props = sort_props;
    sort_node.ordering = merge_keys.clone();
    sort_node.est = Estimate {
        startup_cost: sort_cost.startup,
        total_cost: sort_cost.total,
        rows: partial_est.rows,
        width: partial_est.width,
    };
    sort_node.kind = NodeKind::Sort(Box::new(crate::plan::SortNode {
        input: partial,
        keys: merge_keys,
        limit: None,
        presorted: 0,
    }));
    g.input = sort_node;
}

/// Whether `node` is a partitionwise `Append` whose children are all non-splittable whole
/// aggregates that can run exclusively one-per-worker under `Gather -> Parallel Append`.
fn partitionwise_whole_agg(st: &PlannerState<'_>, node: &PlanNode) -> Option<(u32, f64)> {
    let NodeKind::Append(n) = &node.kind else { return None };
    if !n.partitionwise || n.prune.is_some() || !n.merge.is_empty() || n.children.len() < 2 {
        return None;
    }
    if !n.children.iter().all(|c| whole_aggregate(st, c)) {
        return None;
    }
    let max_child = n.children.iter().map(|c| c.est.total_cost).fold(0.0, f64::max);
    let workers = (n.children.len() as u32).max(1).ilog2() + 1;
    Some((workers, max_child))
}

/// Whether `node` (possibly under a hidden `Project`) is a partitionwise `Append` whose children
/// are all `AggSplit::Simple` aggregates (e.g. `partition_aggregate:1312`:
/// `Gather Merge -> Sort -> Parallel Append -> HashAggregate`).
fn is_simple_agg(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Aggregate(a) => a.split == AggSplit::Simple,
        NodeKind::Project(p) if p.shown.is_none() => is_simple_agg(&p.input),
        _ => false,
    }
}

fn partitionwise_simple_agg(node: &PlanNode) -> Option<(u32, f64)> {
    let inner = match &node.kind {
        NodeKind::Project(p) if p.shown.is_none() => &p.input,
        _ => node,
    };
    let NodeKind::Append(n) = &inner.kind else { return None };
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

/// Look for the highest node from which work can be shared out. True if a `Gather` went in. `ordered`: a step above may
/// read the order of these rows.
fn descend(cx: Cx<'_, '_>, node: &mut PlanNode, ordered: bool) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    if !ordered
        && p.append
        && p.workers_per_gather > 0
        && runs_in_worker(cx, node)
        && let Some((wanted, max_child)) = partitionwise_whole_agg(cx.st, node)
    {
        let workers = wanted.min(p.workers_per_gather);
        let mut divisor = f64::from(workers);
        if p.leader_participation {
            divisor += (1.0 - 0.3 * f64::from(workers)).max(0.0);
        }
        let est = node.est;
        let parallel_total = max_child.max(est.total_cost / divisor.max(1.0));
        let total = parallel_total + p.setup_cost + p.tuple_cost * est.rows;
        if total < est.total_cost {
            let child = take(node);
            *node = gather(child, workers, false, Vec::new(), false, true);
            node.est = Estimate { startup_cost: p.setup_cost, total_cost: total, ..est };
            return Ok(true);
        }
    }
    // What cannot run in a worker may still have an input that can.
    if let Some(shared) = if splits(node) && !(ordered && has_order(node)) { partial(cx, node)? } else { None } {
        let est = node.est;
        let total = shared.cost(est.total_cost) + p.setup_cost + p.tuple_cost * est.rows;
        if total >= est.total_cost {
            return Ok(false);
        }
        let mut child = take(node);
        per_worker(&mut child, shared.divisor);
        child.est.total_cost = shared.cost(est.total_cost);
        *node = gather(child, shared.workers, false, Vec::new(), false, p.append);
        node.est = Estimate { startup_cost: est.startup_cost + p.setup_cost, total_cost: total, ..est };
        return Ok(true);
    }
    if let NodeKind::Aggregate(_) = node.kind {
        if split_aggregate(cx, node)? {
            return Ok(true);
        }
    }
    if let NodeKind::Distinct(_) = node.kind {
        if distinct::split_distinct(cx, node)? {
            return Ok(true);
        }
    }
    if let NodeKind::Sort(_) = node.kind {
        if merge_sorted(cx, node)? {
            return Ok(true);
        }
    }
    // What the inputs of this step are read for.
    let ordered = match &node.kind {
        NodeKind::Sort(s) => s.presorted > 0,
        NodeKind::Aggregate(a) => {
            matches!(a.strategy, AggStrategy::Sorted)
                // What such an aggregate gives depends on the order it reads its rows in.
                || a.aggs.iter().any(|c| !pgarbor_types::agg::combinable(&c.name))
        }
        NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Sorted),
        NodeKind::SetOp(s) => s.sorted,
        // Without keys a window takes its rows as they come.
        NodeKind::WindowAgg(w) => !w.partition_by.is_empty() || !w.order_by.is_empty(),
        NodeKind::Append(n) => !n.merge.is_empty(),
        _ => ordered,
    };
    Ok(match &mut node.kind {
        // A limit stops early, which a gathered input would not — except a `Limit 1` from constant-keyed
        // DISTINCT when the scan is expected to produce at most ~1 row (PG `create_partial_distinct_paths`),
        // or a Limit over Sort/Aggregate/Distinct.
        NodeKind::Limit(n) if matches!(n.input.kind, NodeKind::Sort(_) | NodeKind::Aggregate(_) | NodeKind::Distinct(_)) => {
            descend(cx, &mut n.input, ordered)?
        }
        NodeKind::Limit(n)
            if !ordered
                && !n.with_ties
                && n.offset.is_none()
                && n.count.as_ref().and_then(BoundExpr::as_const).is_some_and(|d| matches!(d, pgarbor_types::Datum::Int8(1) | pgarbor_types::Datum::Int4(1)))
                && n.input.est.rows <= 1.5 =>
        {
            split_limit_one(cx, n)?
        }
        NodeKind::Limit(_) => false,
        // The inner side of a nested loop starts over for each outer row.
        NodeKind::NestedLoop(n) => descend(cx, &mut n.outer, ordered)?,
        // Its input is read only as far as the first row each needs.
        NodeKind::MergeJoin(_) | NodeKind::Memoize(_) => false,
        _ => {
            // PG gathers nothing for a member of an appendrel (`set_rel_pathlist`), so an aggregate of one that
            // cannot be split into partial and final steps reads its rows without workers.
            let members = matches!(&node.kind, NodeKind::Append(n) if n.partitionwise);
            let mut any = false;
            for child in node.children_mut() {
                if members && whole_aggregate(cx.st, child) {
                    continue;
                }
                any |= descend(cx, child, ordered)?;
            }
            if let NodeKind::Distinct(d) = &node.kind {
                if matches!(d.input.kind, NodeKind::Gather(_)) {
                    for prop in node.props.iter_mut().filter(|prop| prop.key == "Group Key") {
                        passed_up(&mut prop.value);
                    }
                }
            }
            any
        }
    })
}

fn per_worker(node: &mut PlanNode, divisor: f64) {
    node.est.rows = (node.est.rows / divisor).round().max(1.0);
}

/// Whether `node` computes, perhaps under a projection, an aggregate that cannot be split.
fn whole_aggregate(st: &PlannerState<'_>, node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Aggregate(a) => !splittable(st, a),
        NodeKind::Project(p) => whole_aggregate(st, &p.input),
        _ => false,
    }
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

/// Whether each call of `a` can be computed in partial and final steps.
fn splittable(st: &PlannerState<'_>, a: &AggregateNode) -> bool {
    a.aggs.iter().all(|c| {
        !c.distinct && c.order_by.is_empty() && c.direct_args.is_empty() && agg_combinable(st, c.agg, &c.name) && parallel_class(st, c.agg) == b's'
    })
}

fn split_aggregate(cx: Cx<'_, '_>, node: &mut PlanNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let NodeKind::Aggregate(a) = &node.kind else { return Ok(false) };
    // PG computes a correlated sub-select of an aggregate or a group key above the Gather.
    let correlated = a.group_keys.iter().chain(a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter()))).any(correlated);
    if correlated || a.split != AggSplit::Simple || a.grouping_sets.is_some() || !splittable(cx.st, a) || !runs_in_worker(cx, node) {
        return Ok(false);
    }
    // A sorted aggregate reads a sort, which each participant does for its own rows.
    let sorted = matches!(a.strategy, AggStrategy::Sorted) && !a.group_keys.is_empty();
    let (below, merge) = match (&a.input.kind, sorted) {
        (NodeKind::Sort(s), true) if s.limit.is_none() => (&s.input, s.keys.clone()),
        (_, true) => return Ok(false),
        _ => (&a.input, Vec::new()),
    };
    let Some(shared) = partial(cx, below)? else { return Ok(false) };
    let est = node.est;
    let input = a.input.est;
    let partial_cost = shared.cost(input.total_cost) + (est.total_cost - input.total_cost).max(0.0) / shared.divisor;
    let groups = (est.rows * shared.divisor).min(input.rows).max(1.0);
    let final_cost = groups * 0.0025 * (a.group_keys.len() + a.aggs.len()) as f64 + est.rows * 0.01;
    let gather_cost = partial_cost + p.setup_cost + p.tuple_cost * groups;
    if gather_cost + final_cost >= est.total_cost {
        return Ok(false);
    }
    let mut partial_node = take(node);
    let mut final_node = partial_node.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    let NodeKind::Aggregate(a) = &mut partial_node.kind else { return Ok(false) };
    let mut combine = a.clone();
    combine.split = AggSplit::Final;
    a.split = AggSplit::Partial;
    a.having = None;
    per_worker(&mut a.input, shared.divisor);
    if let NodeKind::Sort(s) = &mut a.input.kind {
        per_worker(&mut s.input, shared.divisor);
    }
    partial_node.props.retain(|prop| prop.key != "Filter");
    // Groups come out of a sorted input as it is read; a plain or hashed step reads all of it first.
    let startup_cost = if sorted { est.startup_cost.min(partial_cost) } else { partial_cost };
    partial_node.est = Estimate { startup_cost, total_cost: partial_cost, rows: (groups / shared.divisor).round().max(1.0), ..est };
    // The final step names the group keys as columns of what it reads.
    for prop in &mut final_node.props {
        if prop.key == "Group Key" {
            if let PropValue::List(items) = &mut prop.value {
                for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('(')) {
                    *item = format!("({item})");
                }
            }
        }
    }
    let mut gathered = gather(partial_node, shared.workers, false, merge, false, p.append);
    gathered.est = Estimate { startup_cost: p.setup_cost, total_cost: gather_cost, rows: groups.round(), ..est };
    combine.input = gathered;
    final_node.kind = NodeKind::Aggregate(combine);
    final_node.est = Estimate { startup_cost: gather_cost, total_cost: gather_cost + final_cost, ..est };
    *node = final_node;
    Ok(true)
}

/// The names of keys as a step shows them that gets them passed up from below: what is computed has a pair of
/// parentheses around its own, which a column does not.
fn passed_up(value: &mut PropValue) {
    if let PropValue::List(items) = value {
        for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('"')) {
            *item = format!("({item})");
        }
    }
}

/// `Limit 1 -> Gather -> Limit 1 -> Parallel Scan` when a single row is wanted from a scan expected
/// to visit all rows (e.g. `SELECT DISTINCT four FROM tenk1 WHERE four = 10`).
fn split_limit_one(cx: Cx<'_, '_>, limit: &mut crate::plan::LimitNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let Some(shared) = partial(cx, &limit.input)? else { return Ok(false) };
    let est = limit.input.est;
    let worker_cost = shared.cost(est.total_cost);
    let gather_cost = worker_cost + p.setup_cost + p.tuple_cost * 1.0_f64;
    if gather_cost >= est.total_cost {
        return Ok(false);
    }
    let mut scan = take(&mut limit.input);
    per_worker(&mut scan, shared.divisor);
    scan.est.total_cost = worker_cost;
    let mut inner_limit = scan.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    inner_limit.props.retain(|prop| prop.key == "Output");
    inner_limit.est = Estimate { rows: 1.0, total_cost: worker_cost, ..est };
    inner_limit.kind = NodeKind::Limit(Box::new(crate::plan::LimitNode {
        input: scan,
        count: limit.count.clone(),
        offset: None,
        with_ties: false,
        ties_keys: Vec::new(),
    }));
    let mut gathered = gather(inner_limit, shared.workers, false, Vec::new(), false, p.append);
    gathered.est = Estimate { startup_cost: est.startup_cost + p.setup_cost, total_cost: gather_cost, rows: f64::from(shared.workers + 1).min(est.rows.max(1.0)), ..est };
    limit.input = gathered;
    Ok(true)
}

/// `Sort` over a subtree that splits: each participant sorts its rows and `Gather Merge` merges them.
fn merge_sorted(cx: Cx<'_, '_>, node: &mut PlanNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let NodeKind::Sort(s) = &node.kind else { return Ok(false) };
    if !runs_in_worker(cx, node) {
        return Ok(false);
    }
    let Some(shared) = partial(cx, &s.input)? else { return Ok(false) };
    let (est, input) = (node.est, s.input.est);
    let worker_cost = shared.cost(input.total_cost) + (est.total_cost - input.total_cost).max(0.0) / shared.divisor;
    let merge_cost = est.rows * 0.005 * f64::from(shared.workers + 1).log2();
    let total = worker_cost + merge_cost + p.setup_cost + p.tuple_cost * 1.05 * est.rows;
    if total >= est.total_cost {
        return Ok(false);
    }
    let keys = s.keys.clone();
    let mut child = take(node);
    per_worker(&mut child, shared.divisor);
    child.est.total_cost = worker_cost;
    if let NodeKind::Sort(s) = &mut child.kind {
        per_worker(&mut s.input, shared.divisor);
    }
    *node = gather(child, shared.workers, false, keys, false, p.append);
    node.est = Estimate { startup_cost: worker_cost + p.setup_cost, total_cost: total, ..est };
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{LimitNode, ResultNode, SubPlanDef};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
    use pgarbor_types::TypeId;

    fn subplan_expr(plan_id: u32) -> BoundExpr {
        BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id,
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::INT4,
        )
    }

    fn gathered_result() -> PlanNode {
        let input = PlanNode::new(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            Vec::new(),
        );
        gather(input, 2, false, Vec::new(), false, true)
    }

    #[test]
    fn initplan_with_gather_and_limit_is_parallel_safe_when_broadcastable() -> Result<()> {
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
        let safe_def = SubPlanDef {
            id: 0,
            plan_num: 0,
            kind: SubLinkKind::Scalar,
            plan: gathered_result(),
            n_params: 0,
            is_initplan: true,
            volatility: Volatility::Immutable,
        };
        let limited_scalar = SubPlanDef {
            id: 1,
            plan_num: 1,
            kind: SubLinkKind::Scalar,
            plan: PlanNode::new(
                NodeKind::Limit(Box::new(LimitNode {
                    input: gathered_result(),
                    count: Some(BoundExpr::constant(pgarbor_types::Datum::Int8(1), TypeId::INT8)),
                    offset: None,
                    with_ties: false,
                    ties_keys: Vec::new(),
                })),
                Vec::new(),
            ),
            n_params: 0,
            is_initplan: true,
            volatility: Volatility::Immutable,
        };
        let limited_any = SubPlanDef {
            id: 2,
            plan_num: 2,
            kind: SubLinkKind::Any,
            plan: limited_scalar.plan.clone(),
            n_params: 0,
            is_initplan: true,
            volatility: Volatility::Immutable,
        };
        st.subplans = vec![safe_def, limited_scalar, limited_any];
        assert!(is_parallel_safe(&st, &subplan_expr(0)));
        assert!(is_parallel_safe(&st, &subplan_expr(1)));
        assert!(!is_parallel_safe(&st, &subplan_expr(2)));
        Ok(())
    }

    #[test]
    fn correlated_subplan_is_not_parallel_safe() -> Result<()> {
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
        let result = || {
            PlanNode::new(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                Vec::new(),
            )
        };
        st.subplans = vec![
            SubPlanDef {
                id: 0,
                plan_num: 0,
                kind: SubLinkKind::Exists,
                plan: result(),
                n_params: 0,
                is_initplan: false,
                volatility: Volatility::Immutable,
            },
            SubPlanDef {
                id: 1,
                plan_num: 1,
                kind: SubLinkKind::Exists,
                plan: result(),
                n_params: 1,
                is_initplan: false,
                volatility: Volatility::Immutable,
            },
        ];
        let with_args = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)],
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert!(!is_parallel_safe(&st, &with_args));
        assert!(!is_parallel_safe(&st, &subplan_expr(1)));
        assert!(is_parallel_safe(&st, &subplan_expr(0)));
        Ok(())
    }

    fn simple_seq_scan(oid: u32, name: &str, alias: &str, rows: f64, total: f64) -> PlanNode {
        let mut n = PlanNode::new(
            NodeKind::SeqScan(crate::plan::SeqScan {
                table: crate::plan::TableRef {
                    oid,
                    schema: "public".into(),
                    name: name.into(),
                    alias: alias.into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true],
                sample: None,
                tid: None,
            }),
            vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        n.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 4 };
        n
    }

    #[test]
    fn split_gather_append_initplans_only_splits_distinct_limit_or_gather_initplans() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 4;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let limited_def = |id: u32| SubPlanDef {
            id,
            plan_num: id,
            kind: SubLinkKind::Scalar,
            plan: PlanNode::new(
                NodeKind::Limit(Box::new(LimitNode {
                    input: gathered_result(),
                    count: Some(BoundExpr::constant(pgarbor_types::Datum::Int8(1), TypeId::INT8)),
                    offset: None,
                    with_ties: false,
                    ties_keys: Vec::new(),
                })),
                Vec::new(),
            ),
            n_params: 0,
            is_initplan: true,
            volatility: Volatility::Immutable,
        };
        let plain_def = |id: u32| SubPlanDef {
            id,
            plan_num: id,
            kind: SubLinkKind::Scalar,
            plan: PlanNode::new(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                Vec::new(),
            ),
            n_params: 0,
            is_initplan: true,
            volatility: Volatility::Immutable,
        };
        let make_tree = |p0: u32, p1: u32| {
            let mut s0 = simple_seq_scan(100, "tenk1", "tenk1", 10.0, 50.0);
            if let NodeKind::SeqScan(s) = &mut s0.kind {
                s.filter = Some(subplan_expr(p0));
            }
            let mut s1 = simple_seq_scan(100, "tenk1", "tenk1_1", 10.0, 50.0);
            if let NodeKind::SeqScan(s) = &mut s1.kind {
                s.filter = Some(subplan_expr(p1));
            }
            let app = PlanNode::new(
                NodeKind::Append(crate::plan::AppendNode {
                    children: vec![s0, s1],
                    merge: Vec::new(),
                    rels: Vec::new(),
                    prune: None,
                    removed: 0,
                    partitionwise: false,
                }),
                vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            gather(app, 4, false, Vec::new(), false, true)
        };

        // Constant InitPlans stay under a single Gather -> Parallel Append (`wave8_8f`).
        let const_subs = vec![plain_def(0), plain_def(1)];
        let mut const_tree = make_tree(0, 1);
        split_gather_append_initplans(Cx { st: &st, subplans: &const_subs }, &mut const_tree);
        assert!(matches!(const_tree.kind, NodeKind::Gather(_)));

        // Distinct Limit/Gather InitPlans split into Append -> [Gather, Gather] (`select_parallel:1217`).
        st.subplans = vec![limited_def(0), limited_def(1)];
        let limit_subs = st.subplans.clone();
        let mut limit_tree = make_tree(0, 1);
        split_gather_append_initplans(Cx { st: &st, subplans: &limit_subs }, &mut limit_tree);
        let NodeKind::Append(app) = &limit_tree.kind else {
            panic!("expected Append, got {:?}", limit_tree.kind);
        };
        assert_eq!(app.children.len(), 2);
        assert!(app.children.iter().all(|c| matches!(c.kind, NodeKind::Gather(_))));
        Ok(())
    }

    #[test]
    fn wrap_partitionwise_simple_agg_sort_and_push_partial_agg_requalifies_aliases() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        opts.parallel.append = true;
        opts.parallel.gathermerge = true;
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
        let make_simple = |alias: &str, rows: f64, total: f64| {
            let scan = simple_seq_scan(1259, "p", alias, rows, total);
            let mut agg = PlanNode::new(
                NodeKind::Aggregate(Box::new(AggregateNode {
                    strategy: AggStrategy::Hashed,
                    input: scan,
                    group_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
                    aggs: Vec::new(),
                    grouping_sets: None,
                    expected_groups: vec![10.0],
                    having: None,
                    split: AggSplit::Simple,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                })),
                vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            agg.est = Estimate { startup_cost: total, total_cost: total + 5.0, rows: 10.0, width: 8 };
            let mut proj = PlanNode::new(
                NodeKind::Project(Box::new(crate::plan::ProjectNode::new(agg, vec![BoundExpr::input_ref(0, TypeId::INT4)]))),
                vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            proj.est = Estimate { startup_cost: total, total_cost: total + 5.0, rows: 10.0, width: 8 };
            proj
        };
        let mut app = PlanNode::new(
            NodeKind::Append(crate::plan::AppendNode {
                children: vec![make_simple("p_1", 1000.0, 100.0), make_simple("p_2", 2000.0, 200.0)],
                merge: Vec::new(),
                rels: Vec::new(),
                prune: None,
                removed: 0,
                partitionwise: true,
            }),
            vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        app.est = Estimate { startup_cost: 0.0, total_cost: 320.0, rows: 20.0, width: 8 };
        let key = SortKeySpec {
            expr: BoundExpr::input_ref(0, TypeId::INT4),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };
        let mut sort = PlanNode::new(
            NodeKind::Sort(Box::new(crate::plan::SortNode { input: app, keys: vec![key.clone()], limit: None, presorted: 0 })),
            vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        sort.est = Estimate { startup_cost: 330.0, total_cost: 335.0, rows: 20.0, width: 8 };
        wrap_partitionwise_simple_agg_sort(Cx { st: &st, subplans: &[] }, &mut sort);
        assert!(matches!(&sort.kind, NodeKind::Gather(g) if !g.merge.is_empty()));

        // Verify `push_partial_agg_into_append` pushes Partial HashAggregate below Append and requalifies aliases.
        let s1 = simple_seq_scan(201, "pagg_p1", "pagg_1", 5000.0, 100.0);
        let s2 = simple_seq_scan(202, "pagg_p2", "pagg_2", 4000.0, 80.0);
        let mut raw_app = PlanNode::new(
            NodeKind::Append(crate::plan::AppendNode {
                children: vec![s1, s2],
                merge: Vec::new(),
                rels: Vec::new(),
                prune: None,
                removed: 0,
                partitionwise: false,
            }),
            vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        raw_app.est = Estimate { startup_cost: 0.0, total_cost: 180.0, rows: 9000.0, width: 8 };
        let mut partial = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                strategy: AggStrategy::Hashed,
                input: raw_app,
                group_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: vec![30.0],
                having: None,
                split: AggSplit::Partial,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        partial.props.push(Prop { key: "Group Key".into(), value: PropValue::List(vec!["pagg.x".into()]) });
        partial.est = Estimate { startup_cost: 200.0, total_cost: 205.0, rows: 30.0, width: 8 };
        let mut gnode = gather(partial, 2, false, vec![key], false, true);
        push_partial_agg_into_append(Cx { st: &st, subplans: &[] }, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Append(pushed) = &g.input.kind else { panic!("expected Append below Gather") };
        assert_eq!(pushed.children.len(), 2);
        let gks: Vec<_> = pushed
            .children
            .iter()
            .filter_map(|c| c.props.iter().find(|p| p.key == "Group Key"))
            .map(|p| &p.value)
            .collect();
        assert_eq!(gks, vec![&PropValue::List(vec!["pagg_1.x".into()]), &PropValue::List(vec!["pagg_2.x".into()])]);
        Ok(())
    }

    #[test]
    fn push_partial_agg_skips_full_with_nonpartial_and_compares_partial_cost() -> Result<()> {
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
            let s1 = simple_seq_scan(np_oid, "np_p1", "pagg_1", 12_000.0, 174.0);
            let s2 = simple_seq_scan(p_oid, "par_p2", "pagg_2", 4_167.0, 86.67);
            let mut app = PlanNode::new(
                NodeKind::Append(crate::plan::AppendNode {
                    children: vec![s1, s2],
                    merge: Vec::new(),
                    rels: Vec::new(),
                    prune: None,
                    removed: 0,
                    partitionwise: false,
                }),
                vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            app.est = Estimate { startup_cost: 0.0, total_cost: 323.0, rows: 12_500.0, width: 8 };
            let mut partial = PlanNode::new(
                NodeKind::Aggregate(Box::new(AggregateNode {
                    strategy: AggStrategy::Hashed,
                    input: app,
                    group_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
                    aggs: Vec::new(),
                    grouping_sets: None,
                    expected_groups: vec![30.0],
                    having: None,
                    split: AggSplit::Partial,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                })),
                vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            partial.props.push(Prop { key: "Group Key".into(), value: PropValue::List(vec!["pagg.x".into()]) });
            if full_prop {
                partial.props.push(Prop { key: FULL_PART_AGG_PROP.into(), value: PropValue::Bool(true) });
            }
            partial.est = Estimate { startup_cost: partial_total, total_cost: partial_total, rows: 30.0, width: 8 };
            gather(partial, 2, false, Vec::new(), false, true)
        };

        // FULL partitionwise with a `parallel_workers = 0` child keeps `Partial HashAggregate` above `Parallel Append`.
        let mut full_g = mk_gather(true, 500.0);
        push_partial_agg_into_append(Cx { st: &st, subplans: &[] }, &mut full_g);
        let NodeKind::Gather(g) = &full_g.kind else { panic!("expected Gather") };
        assert!(matches!(g.input.kind, NodeKind::Aggregate(_)));
        assert!(!g.input.props.iter().any(|p| p.key == FULL_PART_AGG_PROP));

        // PARTIAL with mixed nonpartial/partial stays above when keeping above is cheaper than pushing.
        let mut pricey_push = mk_gather(false, 250.0);
        push_partial_agg_into_append(Cx { st: &st, subplans: &[] }, &mut pricey_push);
        let NodeKind::Gather(g2) = &pricey_push.kind else { panic!("expected Gather") };
        assert!(matches!(g2.input.kind, NodeKind::Aggregate(_)));

        // PARTIAL with mixed nonpartial/partial pushes below when pushing is cheaper.
        let mut cheap_push = mk_gather(false, 350.0);
        push_partial_agg_into_append(Cx { st: &st, subplans: &[] }, &mut cheap_push);
        let NodeKind::Gather(g3) = &cheap_push.kind else { panic!("expected Gather") };
        assert!(matches!(g3.input.kind, NodeKind::Append(_)));
        Ok(())
    }

    #[test]
    fn restore_nested_append_levels_separates_runtime_pruned_initplans() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec};
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_catalog::snapshot::CatalogSnapshot;

        let (mut kv, env) = testing::bootstrapped()?;
        let mut parent_oid = 0;
        let mut parent_spec = CreateTableSpec {
            namespace: 2200,
            name: "listp_t".into(),
            owner: 10,
            kind: RelKind::PartitionedTable,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        parent_spec.extra.partition_key = Some(PartitionKeySpec {
            strategy: b'l',
            items: vec![PartitionKeyItemSpec::column("a".into())],
        });
        testing::run(&mut kv, &env, |t| {
            parent_oid = t.create_table(&parent_spec)?.expect("parent").table;
            Ok(())
        })?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);
        let rel = env.snapshot().relation(parent_oid).expect("rel").clone();
        let bounds = std::sync::Arc::new(crate::partprune::PartitionBounds::of(&env, env.snapshot(), &rel)?);
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let subplans = [0u32, 1u32]
            .into_iter()
            .map(|id| SubPlanDef {
                id,
                plan_num: id,
                kind: SubLinkKind::Scalar,
                plan: PlanNode::new(
                    NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                    Vec::new(),
                ),
                n_params: 0,
                is_initplan: true,
                volatility: Volatility::Immutable,
            })
            .collect::<Vec<_>>();
        let mk_inner = |plan_id: u32, leaf_level: u32| {
            let mut s1 = simple_seq_scan(100, "listp_12_1", "l1", 5.0, 10.0);
            s1.level = leaf_level;
            if let NodeKind::SeqScan(s) = &mut s1.kind {
                s.filter = Some(subplan_expr(plan_id));
            }
            let mut app = PlanNode::new(
                NodeKind::Append(crate::plan::AppendNode {
                    children: vec![s1],
                    merge: Vec::new(),
                    rels: Vec::new(),
                    prune: Some(Box::new(crate::partprune::PruneTree {
                        bounds: bounds.clone(),
                        start: Vec::new(),
                        scan: Vec::new(),
                        members: Vec::new(),
                    })),
                    removed: 0,
                    partitionwise: false,
                }),
                vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            app.level = 0;
            app
        };
        let mut outer = PlanNode::new(
            NodeKind::Append(crate::plan::AppendNode {
                children: vec![mk_inner(0, 1), mk_inner(1, 2)],
                merge: Vec::new(),
                rels: Vec::new(),
                prune: None,
                removed: 0,
                partitionwise: false,
            }),
            vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        outer.level = 0;
        let mut gnode = gather(outer, 2, false, Vec::new(), false, true);
        restore_nested_append_levels(Cx { st: &st, subplans: &subplans }, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Append(outer_app) = &g.input.kind else { panic!("expected outer Append") };
        assert_eq!(outer_app.children[0].level, 2);
        assert_eq!(outer_app.children[1].level, 1);
        Ok(())
    }
}
