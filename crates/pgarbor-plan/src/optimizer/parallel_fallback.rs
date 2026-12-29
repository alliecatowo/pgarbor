//! Fallback post-plan parallelization passes, whole-aggregate partitionwise handling,
//! nonpartial `Append` scan marking, and shared `Final -> Gather [Merge] -> Partial` builder.

use std::collections::HashSet;

use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::parallel::{
    PlanHints, agg_combinable, gather, has_order, parallel_class, parallel_divisor, partial,
    per_worker, runs_in_worker_with, splits, take, workers_option_for,
};
use crate::plan::{
    AggSplit, AggStrategy, AggregateNode, DistinctStrategy, Estimate, NodeKind, PlanNode, Prop,
    PropValue, SortKeySpec, SubPlanDef, ValuesScan,
};

/// Parameters for rewriting an `Aggregate(Simple)` node into `Final -> Gather [Merge] -> Partial`.
pub(crate) struct PartialFinalAggSpec<'a> {
    pub partial_strategy: Option<AggStrategy>,
    pub divisor: f64,
    pub workers: u32,
    pub single_copy: bool,
    pub merge: Vec<SortKeySpec>,
    pub hidden: bool,
    pub serial: &'a [usize],
    pub append_aware: bool,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
    pub final_est: Estimate,
}

/// Parenthesize computed `Group Key` expressions when a `Finalize` aggregate reads them from below.
pub(crate) fn wrap_group_key_props(props: &mut [Prop]) {
    for prop in props {
        if prop.key == "Group Key"
            && let PropValue::List(items) = &mut prop.value
        {
            for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('(')) {
                *item = format!("({item})");
            }
        }
    }
}

/// Replace an `Aggregate(Simple)` at `node` with `Final -> Gather [Merge] -> Partial`.
pub(crate) fn build_partial_final_agg(node: &mut PlanNode, spec: PartialFinalAggSpec<'_>) -> bool {
    let mut partial_node = take(node);
    let mut final_node =
        partial_node.clone_without_children(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)));
    final_node.hints = PlanHints::default();
    let NodeKind::Aggregate(a) = &mut partial_node.kind else {
        *node = partial_node;
        return false;
    };
    let mut combine = a.clone();
    combine.split = AggSplit::Final;
    a.split = AggSplit::Partial;
    if let Some(strategy) = spec.partial_strategy {
        a.strategy = strategy;
    }
    a.having = None;
    per_worker(&mut a.input, spec.divisor);
    if let NodeKind::Sort(s) = &mut a.input.kind {
        per_worker(&mut s.input, spec.divisor);
    }
    partial_node.props.retain(|prop| prop.key != "Filter");
    partial_node.est = spec.partial_est;
    // The final step names the group keys as columns of what it reads.
    wrap_group_key_props(&mut final_node.props);
    let mut gathered = gather(
        partial_node,
        spec.workers,
        spec.single_copy,
        spec.merge,
        spec.hidden,
        spec.append_aware,
    );
    if !spec.serial.is_empty()
        && let NodeKind::Gather(gn) = &mut gathered.kind
    {
        gn.serial = spec.serial.to_vec();
    }
    gathered.est = spec.gather_est;
    combine.input = gathered;
    final_node.kind = NodeKind::Aggregate(combine);
    final_node.est = spec.final_est;
    *node = final_node;
    true
}

/// Whether each call of `a` can be computed in partial and final steps.
pub(crate) fn splittable(st: &PlannerState<'_>, a: &AggregateNode) -> bool {
    a.aggs.iter().all(|c| {
        !c.distinct
            && c.order_by.is_empty()
            && c.direct_args.is_empty()
            && agg_combinable(st, c.agg, &c.name)
            && parallel_class(st, c.agg) == b's'
    })
}

/// Whether `node` computes, perhaps under a projection, an aggregate that cannot be split.
fn whole_aggregate(st: &PlannerState<'_>, node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Aggregate(a) => !splittable(st, a),
        NodeKind::Project(p) => whole_aggregate(st, &p.input),
        _ => false,
    }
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

/// Note for each `Gather` which members of its parallel Append have no partial path (including
/// exclusive nonpartial whole-aggregate children), and put `parallel_workers = 0` members first
/// (PG `create_append_path`).
pub(crate) fn mark_serial(st: &PlannerState<'_>, node: &mut PlanNode) {
    if let NodeKind::Gather(g) = &mut node.kind {
        let serial = |scan: &PlanNode| match &scan.kind {
            NodeKind::SeqScan(s) => workers_option_for(st, s.table.oid) == Some(0),
            NodeKind::IndexScan(s) => workers_option_for(st, s.table.oid) == Some(0),
            _ => false,
        };
        if g.append_aware && !g.single_copy {
            serial_first(&mut g.input, &serial);
        }
        let mut nonpartial_ptrs = HashSet::new();
        if g.append_aware && !g.single_copy {
            collect_nonpartial_append_scans(st, &g.input, &mut nonpartial_ptrs);
        }
        let mut scans = Vec::new();
        g.input.driving_scans(&mut scans);
        g.serial = scans
            .iter()
            .enumerate()
            .filter(|(_, scan)| {
                serial(scan) || nonpartial_ptrs.contains(&(std::ptr::from_ref(**scan) as usize))
            })
            .map(|(at, _)| at)
            .collect();
    }
    node.children_mut().into_iter().for_each(|child| mark_serial(st, child));
}

fn collect_nonpartial_append_scans(
    st: &PlannerState<'_>,
    node: &PlanNode,
    out: &mut HashSet<usize>,
) {
    match &node.kind {
        NodeKind::Append(n) if n.prune.is_none() && n.merge.is_empty() => {
            for child in &n.children {
                if whole_aggregate(st, child)
                    || crate::optimizer::parallel_append_agg::is_simple_agg(child)
                {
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

fn correlated(e: &BoundExpr) -> bool {
    let mut found = false;
    e.walk(&mut |x: &BoundExpr| {
        found |= matches!(&x.kind, ExprKind::SubPlan(call) if !call.args.is_empty());
        !found
    });
    found
}

/// Look for the highest node from which work can be shared out. True if a `Gather` went in.
/// `ordered`: a step above may read the order of these rows.
pub(crate) fn descend(
    st: &PlannerState<'_>,
    subplans: &[SubPlanDef],
    node: &mut PlanNode,
    ordered: bool,
) -> pgarbor_common::Result<bool> {
    let p = st.ctx.options.parallel.clone();
    if !ordered
        && p.append
        && p.workers_per_gather > 0
        && runs_in_worker_with(st, subplans, node)
        && let Some((wanted, max_child)) = partitionwise_whole_agg(st, node)
    {
        let workers = wanted.min(p.workers_per_gather);
        let divisor = parallel_divisor(workers, p.leader_participation);
        let est = node.est;
        let parallel_total = max_child.max(est.total_cost / divisor);
        let total = parallel_total + p.setup_cost + p.tuple_cost * est.rows;
        if total < est.total_cost {
            let child = take(node);
            *node = gather(child, workers, false, Vec::new(), false, true);
            node.est = Estimate { startup_cost: p.setup_cost, total_cost: total, ..est };
            return Ok(true);
        }
    }
    // What cannot run in a worker may still have an input that can.
    if let Some(shared) =
        if splits(node) && !(ordered && has_order(node)) { partial(st, subplans, node)? } else { None }
    {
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
    if let NodeKind::Aggregate(_) = node.kind
        && split_aggregate(st, subplans, node)?
    {
        return Ok(true);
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
        // A limit stops early, which a gathered input would not — except a Limit over Sort/Aggregate/Distinct.
        NodeKind::Limit(n)
            if matches!(
                n.input.kind,
                NodeKind::Sort(_) | NodeKind::Aggregate(_) | NodeKind::Distinct(_)
            ) =>
        {
            descend(st, subplans, &mut n.input, ordered)?
        }
        NodeKind::Limit(_) => false,
        // The inner side of a nested loop starts over for each outer row.
        NodeKind::NestedLoop(n) => descend(st, subplans, &mut n.outer, ordered)?,
        // Its input is read only as far as the first row each needs.
        NodeKind::MergeJoin(_) | NodeKind::Memoize(_) => false,
        _ => {
            // PG gathers nothing for a member of an appendrel (`set_rel_pathlist`), so an aggregate of one that
            // cannot be split into partial and final steps reads its rows without workers.
            let members = matches!(&node.kind, NodeKind::Append(n) if n.partitionwise);
            let mut any = false;
            for child in node.children_mut() {
                if members && whole_aggregate(st, child) {
                    continue;
                }
                any |= descend(st, subplans, child, ordered)?;
            }
            if let NodeKind::Distinct(d) = &node.kind
                && matches!(d.input.kind, NodeKind::Gather(_))
            {
                for prop in node.props.iter_mut().filter(|prop| prop.key == "Group Key") {
                    passed_up(&mut prop.value);
                }
            }
            any
        }
    })
}

fn split_aggregate(
    st: &PlannerState<'_>,
    subplans: &[SubPlanDef],
    node: &mut PlanNode,
) -> pgarbor_common::Result<bool> {
    let p = st.ctx.options.parallel.clone();
    let NodeKind::Aggregate(a) = &node.kind else { return Ok(false) };
    // PG computes a correlated sub-select of an aggregate or a group key above the Gather.
    let is_correlated = a
        .group_keys
        .iter()
        .chain(a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())))
        .any(correlated);
    if is_correlated
        || a.split != AggSplit::Simple
        || a.grouping_sets.is_some()
        || !splittable(st, a)
        || !runs_in_worker_with(st, subplans, node)
    {
        return Ok(false);
    }
    // A sorted aggregate reads a sort, which each participant does for its own rows.
    let sorted = matches!(a.strategy, AggStrategy::Sorted) && !a.group_keys.is_empty();
    let (below, merge) = match (&a.input.kind, sorted) {
        (NodeKind::Sort(s), true) if s.limit.is_none() => (&s.input, s.keys.clone()),
        (_, true) => return Ok(false),
        _ => (&a.input, Vec::new()),
    };
    let Some(shared) = partial(st, subplans, below)? else { return Ok(false) };
    let est = node.est;
    let input = a.input.est;
    let partial_cost =
        shared.cost(input.total_cost) + (est.total_cost - input.total_cost).max(0.0) / shared.divisor;
    let groups = (est.rows * shared.divisor).min(input.rows).max(1.0);
    let final_cost = groups * 0.0025 * (a.group_keys.len() + a.aggs.len()) as f64 + est.rows * 0.01;
    let gather_cost = partial_cost + p.setup_cost + p.tuple_cost * groups;
    if gather_cost + final_cost >= est.total_cost {
        return Ok(false);
    }
    // Groups come out of a sorted input as it is read; a plain or hashed step reads all of it first.
    let startup_cost = if sorted { est.startup_cost.min(partial_cost) } else { partial_cost };
    Ok(build_partial_final_agg(
        node,
        PartialFinalAggSpec {
            partial_strategy: None,
            divisor: shared.divisor,
            workers: shared.workers,
            single_copy: false,
            merge,
            hidden: false,
            serial: &[],
            append_aware: p.append,
            partial_est: Estimate {
                startup_cost,
                total_cost: partial_cost,
                rows: (groups / shared.divisor).round().max(1.0),
                ..est
            },
            gather_est: Estimate {
                startup_cost: p.setup_cost,
                total_cost: gather_cost,
                rows: groups.round(),
                ..est
            },
            final_est: Estimate {
                startup_cost: gather_cost,
                total_cost: gather_cost + final_cost,
                ..est
            },
        },
    ))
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
