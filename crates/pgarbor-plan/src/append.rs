//! The rows of several inputs as one: the members of an inheritance tree and the inputs of `UNION ALL` (PG "append relations",
//! `add_paths_to_append_rel`, `prepunion.c`). Ported under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The inputs are read one after the other (`Append`), in parallel (`Append` under `Gather`), or merged when the rows
//! are wanted in an order that some input has (`Merge Append`, for which the other inputs are sorted). An input that is
//! such a node itself gives its own inputs ([`Path::parts`]), so that there is one node for a tree of them (PG
//! `accumulate_append_subpath`).
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost::{cpu_operator_cost, cpu_tuple_cost};
use crate::logical::{LogicalNode, LogicalPlan, LogicalSetKind, ScanSource};
use crate::ordered_append::PartitionOrder;
use crate::partprune::{PruneMember, PruneTree};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{AppendNode, Estimate, NodeKind, OutCol, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

/// The node over the inputs.
#[derive(Debug, Default)]
pub(crate) struct Shape {
    pub vars: Vec<BoundExpr>,
    pub out: Vec<OutCol>,
    /// Range entries that the rows stand for ([`AppendNode::rels`]).
    pub rels: Vec<u32>,
    pub prune: Option<Box<PruneTree>>,
    /// Set for the partitions of a table that follow each other in the order of its key.
    pub partition_order: Option<PartitionOrder>,
}

impl Shape {
    /// The shape of the node that reads its `count` inputs from the last one.
    fn reversed(&self, count: usize) -> Shape {
        let mut prune = self.prune.clone();
        if let Some(prune) = &mut prune {
            prune.reverse(count);
        }
        Shape { vars: self.vars.clone(), out: self.out.clone(), rels: self.rels.clone(), prune, partition_order: None }
    }
}

/// An input and the order wanted of all rows, in the terms of the columns of the input: as many keys as it can be sorted by.
pub(crate) struct Input {
    pub rel: Rel,
    pub keys: Vec<SortKeySpec>,
}

/// Whether the scan `lp` stands for the rows of several inputs.
pub(crate) fn is_append_rel(st: &PlannerState, lp: &LogicalPlan) -> bool {
    let LogicalNode::Scan(scan) = &lp.node else { return false };
    match &scan.source {
        ScanSource::Table { is_virtual: false, .. } => st.is_inherit_scan(lp.level, scan.rt_index),
        ScanSource::Subquery(child) => is_union_all(child),
        _ => false,
    }
}

pub(crate) fn is_union_all(lp: &LogicalPlan) -> bool {
    matches!(&lp.node, LogicalNode::SetOp(s) if s.kind == LogicalSetKind::UnionAll)
}

/// Whether `lp` has no rows, because of a condition that is false whatever they are (PG `is_dummy_rel`).
pub(crate) fn is_empty(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Project(p) => is_empty(&p.input),
        LogicalNode::Sort(s) => is_empty(&s.input),
        LogicalNode::Distinct(d) => is_empty(&d.input),
        LogicalNode::Filter(f) => crate::planner::is_const_false(&f.quals) || is_empty(&f.input),
        LogicalNode::Scan(s) => crate::planner::is_const_false(&s.quals),
        _ => false,
    }
}

/// The ways to get the rows of all `inputs`, which are wanted for `goal`.
pub(crate) fn paths(st: &PlannerState, inputs: &[Input], goal: &Goal, shape: Shape) -> Result<Rel> {
    let shape = Rc::new(shape);
    let mut out = Rel::new(goal.first_rows(), Rc::default());
    let cheapest: Vec<Rc<Path>> = inputs.iter().map(|i| i.rel.cheapest().cloned()).collect::<Result<_>>()?;
    out.add(append(st, cheapest.clone(), Vec::new(), &shape));
    if goal.first_rows() {
        let quickest: Vec<Rc<Path>> = inputs.iter().map(|i| i.rel.quickest().cloned()).collect::<Result<_>>()?;
        if !same_paths(&quickest, &cheapest) {
            out.add(append(st, quickest.clone(), Vec::new(), &shape));
        }
        // PG `add_paths_to_append_rel`: fractional Append using `get_cheapest_fractional_path`.
        let fractional: Vec<Rc<Path>> = inputs.iter().map(|i| i.rel.cheapest_part(goal.fraction).cloned()).collect::<Result<_>>()?;
        if !same_paths(&fractional, &cheapest) && !same_paths(&fractional, &quickest) {
            out.add(append(st, fractional, Vec::new(), &shape));
        }
    }
    // The inputs are read in parallel when parallel mode is enabled and every input has a partial or parallel-safe path.
    let enable_parallel_append = st.ctx.options.parallel.append;
    let max_workers = st.ctx.options.parallel.workers_per_gather;
    let all_consider_parallel = st.parallel_mode_ok && max_workers > 0 && !inputs.is_empty() && inputs.iter().all(|i| i.rel.consider_parallel);
    if all_consider_parallel {
        out.consider_parallel = true;
        // PG `add_paths_to_append_rel`: all-partial Append path.
        let all_partial: Option<Vec<Rc<Path>>> = inputs.iter().map(|i| i.rel.partial.first().cloned()).collect();
        if let Some(partial_subpaths) = all_partial {
            let workers = parallel_append_workers(&partial_subpaths, enable_parallel_append, max_workers);
            if workers > 0 {
                out.add_partial(parallel_append(st, Vec::new(), partial_subpaths, workers, enable_parallel_append, &shape));
            }
        }
        // PG `add_paths_to_append_rel`: mixed parallel-aware Append (partial + parallel-safe nonpartial).
        if enable_parallel_append {
            let mut pa_nonpartial = Vec::new();
            let mut pa_partial = Vec::new();
            let mut pa_valid = true;
            for input in inputs {
                let cheapest_partial = input.rel.partial.first();
                let cheapest_safe_np = input.rel.paths.iter().find(|p| p.safe && p.workers == 0);
                match (cheapest_partial, cheapest_safe_np) {
                    (None, None) => {
                        pa_valid = false;
                        break;
                    }
                    (Some(partial), Some(np)) if partial.cost.total < np.cost.total => {
                        accumulate_parallel_subpath(partial, &mut pa_partial, Some(&mut pa_nonpartial));
                    }
                    (_, Some(np)) => accumulate_parallel_subpath(np, &mut pa_nonpartial, None),
                    (Some(partial), None) => accumulate_parallel_subpath(partial, &mut pa_partial, Some(&mut pa_nonpartial)),
                }
            }
            if pa_valid && !pa_nonpartial.is_empty() {
                let workers = parallel_append_workers_with_nonpartial(&pa_partial, inputs.len(), max_workers);
                if workers > 0 {
                    out.add_partial(parallel_append(st, pa_nonpartial, pa_partial, workers, true, &shape));
                }
            }
        }
    }
    // The orders that some input has.
    let common = inputs.iter().map(|i| i.keys.len()).min().unwrap_or(0).min(goal.order.len());
    let mut orders: Vec<Vec<SortKeySpec>> = Vec::new();
    for input in inputs {
        for path in &input.rel.paths {
            let keys = &input.keys[..common];
            let mut order = goal.order[..common].to_vec();
            order.truncate(input.rel.equal.leading(&path.order, keys));
            if goal.any_sequence {
                order = input.rel.equal.leading_in_any_sequence(&path.order, keys).into_iter().map(|i| goal.order[i].clone()).collect();
            }
            if !order.is_empty() && !orders.contains(&order) {
                orders.push(order);
            }
        }
    }
    for order in orders {
        // A limit bounds the sort of an input only when the merge has all of the wanted order: rows that tie on a part of
        // it are still to be told apart above (PG `create_merge_append_path`).
        let kept = goal.kept.filter(|_| !goal.any_sequence && order == goal.order);
        let selectors: &[OrderSelect] = if goal.first_rows() {
            &[OrderSelect::Total, OrderSelect::Startup, OrderSelect::Fractional(goal.fraction)]
        } else {
            &[OrderSelect::Total]
        };
        let mut seen: Vec<Vec<Rc<Path>>> = Vec::with_capacity(selectors.len());
        for &selector in selectors {
            let mut sorted = Vec::with_capacity(inputs.len());
            for Input { rel, keys } in inputs {
                let own = order.iter().filter_map(|o| goal.order.iter().position(|k| k == o).and_then(|i| keys.get(i)).cloned());
                // Constants add nothing for table partitions. For UNION ALL (PG `create_merge_append_plan`),
                // keep literal constant keys so branches like `SELECT 42, 42, ...` sort with `Sort Key: 42, 42`.
                let keep_const = shape.rels.is_empty();
                let own: Vec<SortKeySpec> = own
                    .filter(|k| (keep_const && matches!(k.expr.kind, ExprKind::Const(_))) || !rel.equal.redundant(&k.expr, &[]))
                    .collect();
                sorted.push(match pick_ordered(rel, &own, selector) {
                    Some(path) => path,
                    None => Rc::new(crate::paths::sort(st, rel.cheapest()?, own, 0, 1.0, kept)),
                });
            }
            if seen.iter().any(|prev| same_paths(prev, &sorted)) {
                continue;
            }
            seen.push(sorted.clone());
            out.add(match shape.partition_order.as_ref().and_then(|p| p.direction(&order)) {
                Some(false) => ordered(st, sorted, order.clone(), &shape),
                Some(true) => {
                    let shape = Rc::new(shape.reversed(sorted.len()));
                    sorted.reverse();
                    ordered(st, sorted, order.clone(), &shape)
                }
                None => append(st, sorted, order.clone(), &shape),
            });
        }
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum OrderSelect {
    Total,
    Startup,
    Fractional(f64),
}

fn same_paths(a: &[Rc<Path>], b: &[Rc<Path>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Rc::ptr_eq(x, y))
}

/// PG `get_cheapest_path_for_pathkeys` / `get_cheapest_fractional_path_for_pathkeys`.
fn pick_ordered(rel: &Rel, own: &[SortKeySpec], selector: OrderSelect) -> Option<Rc<Path>> {
    let fraction = match selector {
        OrderSelect::Total => return rel.sorted(own, false).cloned(),
        OrderSelect::Startup => return rel.sorted(own, true).cloned(),
        OrderSelect::Fractional(f) => f,
    };
    let cheapest = rel.cheapest().ok()?;
    let eff_frac = if fraction >= 1.0 && cheapest.rows > 0.0 { fraction / cheapest.rows } else { fraction };
    let mut best: Option<Rc<Path>> = None;
    for path in rel.paths.iter().filter(|p| rel.equal.presorted(&p.order, own) == own.len()) {
        let is_better = best.as_ref().is_none_or(|b| match path.disabled.cmp(&b.disabled) {
            std::cmp::Ordering::Equal if eff_frac > 0.0 && eff_frac < 1.0 => {
                path.cost.part(eff_frac).total_cmp(&b.cost.part(eff_frac)).is_lt()
            }
            std::cmp::Ordering::Equal => path
                .cost
                .total
                .total_cmp(&b.cost.total)
                .then_with(|| path.cost.startup.total_cmp(&b.cost.startup))
                .is_lt(),
            ord => ord.is_lt(),
        });
        if is_better {
            best = Some(Rc::clone(path));
        }
    }
    best
}

/// All rows of `inputs` (PG `create_append_path`), merged by `keys` if there are any (PG `create_merge_append_path`), by
/// which each input is sorted already.
pub(crate) fn append(st: &PlannerState, inputs: Vec<Rc<Path>>, keys: Vec<SortKeySpec>, shape: &Rc<Shape>) -> Path {
    let (cost, rows) = append_cost(&inputs, !keys.is_empty());
    let mut parts: Vec<Rc<Path>> = Vec::with_capacity(inputs.len());
    for input in &inputs {
        // Do not flatten parallel/partial Append paths into a serial Append.
        let flat = if input.parts.is_empty() || input.workers > 0 { std::slice::from_ref(input) } else { &input.parts };
        parts.extend(flat.iter().cloned());
    }
    // The pruning of inputs whose parts become parts of this node goes with them.
    let shape = match combined_pruning(&inputs, shape.prune.as_deref()) {
        Some(prune) => Rc::new(Shape {
            vars: shape.vars.clone(),
            out: shape.out.clone(),
            rels: shape.rels.clone(),
            prune: Some(prune),
            partition_order: None,
        }),
        _ => Rc::clone(shape),
    };
    node(st, &inputs, parts, keys.clone(), keys, (cost, rows), &shape)
}

/// The tree for the parts that `inputs` give to a node, which counts them instead of the inputs, if that differs from
/// `own`, the node's own pruning. PG gives an `Append` one list of pruning hierarchies: a step-less level leaves every
/// entry to its own steps, and a part without any always stays.
fn combined_pruning(inputs: &[Rc<Path>], own: Option<&PruneTree>) -> Option<Box<PruneTree>> {
    if inputs.iter().all(|input| input.parts.len() <= 1) {
        return None;
    }
    let bounds = own.or_else(|| inputs.iter().find_map(|input| input.prune.as_deref()))?.bounds.clone();
    let level = |members| Box::new(PruneTree { bounds: bounds.clone(), start: Vec::new(), scan: Vec::new(), members });
    let mut at = 0;
    let mut given = Vec::with_capacity(inputs.len());
    for input in inputs {
        let count = input.parts.len().max(1);
        given.push(match &input.prune {
            Some(tree) if !input.parts.is_empty() => {
                let mut tree = tree.clone().as_ref().clone();
                tree.shift(at);
                PruneMember::Below(Box::new(tree))
            }
            _ if count == 1 => PruneMember::Child(at),
            _ => PruneMember::Below(level((at..at + count).map(|i| (0, PruneMember::Child(i))).collect())),
        });
        at += count;
    }
    Some(match own {
        Some(own) => {
            let mut tree = Box::new(own.clone());
            tree.replace_children(&given);
            tree
        }
        None => level(given.into_iter().map(|member| (0, member)).collect()),
    })
}

/// An `Append` of inputs that are each sorted by `keys` and follow each other in that order.
fn ordered(st: &PlannerState, inputs: Vec<Rc<Path>>, keys: Vec<SortKeySpec>, shape: &Rc<Shape>) -> Path {
    let (mut cost, rows) = append_cost(&inputs, false);
    // All inputs are asked for their first row (PG `cost_append`): a LIMIT may need more than the first one.
    cost.startup = inputs.iter().map(|p| p.cost.startup).sum();
    // An input of several stays a node of its own: its rows are in order only as it merges them.
    node(st, &inputs, inputs.clone(), keys, Vec::new(), (cost, rows), shape)
}

/// The node over `inputs`, whose rows come in the order `order`. It merges by `keys`.
fn node(st: &PlannerState, inputs: &[Rc<Path>], parts: Vec<Rc<Path>>, order: Vec<SortKeySpec>, keys: Vec<SortKeySpec>, (cost, rows): (Cost, f64), shape: &Rc<Shape>) -> Path {
    if let ([_], [only]) = (inputs, parts.as_slice()) {
        return Path { order, parts: Vec::new(), ..renamed(st, only, &shape) };
    }
    let width = inputs.iter().map(|p| p.width).fold(0.0, f64::max);
    let disabled = inputs.iter().map(|p| p.disabled).sum();
    // The keys are found in the row by their expressions.
    let named = |k: SortKeySpec| match shape.vars.iter().find(|v| k.orders(v)) {
        Some(v) => SortKeySpec { expr: v.clone(), ..k },
        None => k,
    };
    let keys: Vec<SortKeySpec> = keys.into_iter().map(named).collect();
    let given = parts.clone();
    let prune = shape.prune.as_deref().map(|p| Rc::new(p.clone()));
    let shape = Rc::clone(shape);
    let path = Path::new(st, cost, rows, width, move |st| {
        let mut children = Vec::with_capacity(parts.len());
        for part in &parts {
            children.push(part.build(st)?);
        }
        if let Some((first, others)) = children.split_first() {
            others.iter().try_for_each(|child| crate::setop::check_same_row_shape(first, child))?;
        }
        let kind = AppendNode { children, merge: keys.clone(), rels: shape.rels.clone(), prune: shape.prune.clone(), ..AppendNode::default() };
        let mut node = st.new_node(NodeKind::Append(kind), shape.out.clone());
        node.vars.clone_from(&shape.vars);
        Ok(node)
    });
    Path { order, disabled, parts: given, prune, ..path }
}

/// The only input that is left, `part`, with its columns under the names of the `Append`.
fn renamed(st: &PlannerState, part: &Path, shape: &Rc<Shape>) -> Path {
    let shape = Rc::clone(shape);
    let path = part.above(st, part.cost, move |st, mut node| {
        if node.width() != shape.vars.len() {
            return Err(PgError::internal("an input of an Append with another number of columns"));
        }
        // An expression of an input that is gone names tables that are not in the plan. It needs a step that carries it.
        let simple = shape.vars.iter().all(|v| matches!(v.kind, ExprKind::Column(_) | ExprKind::Const(_)));
        if node.vars != shape.vars && !(simple && matches!(node.kind, NodeKind::Project(_))) {
            let kind = AppendNode { children: vec![node], rels: shape.rels.clone(), ..AppendNode::default() };
            node = st.new_node(NodeKind::Append(kind), shape.out.clone());
        }
        node.vars.clone_from(&shape.vars);
        Ok(node)
    });
    Path { level: part.level, order: Vec::new(), ..path }
}

/// PG `cost_append`, `cost_merge_append`.
pub(crate) fn append_cost(inputs: &[Rc<Path>], merges: bool) -> (Cost, f64) {
    // What an `Append` does with a row, as a part of `cpu_tuple_cost`.
    const SHARE: f64 = 0.5;
    let rows: f64 = inputs.iter().map(|p| p.rows).sum();
    let total: f64 = inputs.iter().map(|p| p.cost.total).sum::<f64>() + cpu_tuple_cost() * SHARE * rows;
    if !merges {
        return (Cost { startup: inputs.first().map_or(0.0, |p| p.cost.startup), total }, rows);
    }
    let streams = (inputs.len() as f64).max(2.0);
    let compare = 2.0 * cpu_operator_cost() * streams.log2();
    let startup = inputs.iter().map(|p| p.cost.startup).sum::<f64>() + compare * streams;
    (Cost { startup, total: total + compare * streams + compare * rows }, rows)
}

/// PG `get_parallel_divisor`.
fn parallel_divisor(st: &PlannerState, parallel_workers: u32) -> f64 {
    let mut div = f64::from(parallel_workers);
    if st.ctx.options.parallel.leader_participation {
        let leader = 1.0 - 0.3 * f64::from(parallel_workers);
        if leader > 0.0 {
            div += leader;
        }
    }
    div
}

/// PG `append_nonpartial_cost`: assigns nonpartial child costs (sorted descending) greedily to workers.
pub(crate) fn append_nonpartial_cost(costs: &[f64], parallel_workers: u32) -> f64 {
    let arrlen = costs.len().min(parallel_workers as usize);
    if arrlen == 0 {
        return 0.0;
    }
    let (first, others) = costs.split_at(arrlen);
    let mut costarr = first.to_vec();
    let mut min_index = arrlen - 1;
    for cost in others {
        costarr[min_index] += cost;
        min_index = 0;
        for i in 0..arrlen {
            if costarr[i] < costarr[min_index] {
                min_index = i;
            }
        }
    }
    costarr.into_iter().fold(0.0, f64::max)
}

/// PG `pg_leftmost_one_pos32(n) + 1` worker count rule from `prepunion.c` (`generate_union_paths`) and
/// `allpaths.c` (`add_paths_to_append_rel`).
pub(crate) fn parallel_append_workers(partial_paths: &[Rc<Path>], enable_parallel_append: bool, max_workers: u32) -> u32 {
    let max_child = partial_paths.iter().map(|p| p.workers).max().unwrap_or(0);
    crate::optimizer::prepunion::parallel_append_worker_count(max_child, partial_paths.len(), enable_parallel_append, max_workers)
}

fn parallel_append_workers_with_nonpartial(partial_paths: &[Rc<Path>], n_children: usize, max_workers: u32) -> u32 {
    let max_child = partial_paths.iter().map(|p| p.workers).max().unwrap_or(0);
    crate::optimizer::prepunion::parallel_append_worker_count(max_child, n_children, true, max_workers)
}

/// PG `accumulate_append_subpath` for parallel Append (`nonpartial_subpaths` may be present).
fn accumulate_parallel_subpath(path: &Rc<Path>, to: &mut Vec<Rc<Path>>, _nonpartial: Option<&mut Vec<Rc<Path>>>) {
    if !path.parts.is_empty() && path.workers > 0 {
        to.extend(path.parts.iter().cloned());
    } else {
        to.push(Rc::clone(path));
    }
}

/// PG `cost_append` (parallel-aware branch).
pub(crate) fn parallel_append_cost(
    st: &PlannerState,
    subpaths: &[Rc<Path>],
    first_partial_path: usize,
    parallel_workers: u32,
) -> (Cost, f64, u32) {
    const SHARE: f64 = 0.5;
    if subpaths.is_empty() || parallel_workers == 0 {
        return (Cost::default(), 0.0, 0);
    }
    let div = parallel_divisor(st, parallel_workers);
    let (mut cost, mut rows, mut disabled) = (Cost::default(), 0.0, 0u32);
    for (i, subpath) in subpaths.iter().enumerate() {
        if i == 0 {
            cost.startup = subpath.cost.startup;
        } else if i < parallel_workers as usize {
            cost.startup = cost.startup.min(subpath.cost.startup);
        }
        if i < first_partial_path {
            rows += subpath.rows / div;
        } else {
            rows += subpath.rows * (parallel_divisor(st, subpath.workers.max(1)) / div);
            cost.total += subpath.cost.total;
        }
        disabled += subpath.disabled;
        rows = clamp_rows(rows);
    }
    let nonpartial: Vec<f64> = subpaths[..first_partial_path].iter().map(|p| p.cost.total).collect();
    cost.total += append_nonpartial_cost(&nonpartial, parallel_workers);
    cost.total += cpu_tuple_cost() * SHARE * rows;
    (cost, rows, disabled)
}

/// PG `create_append_path` for partial / parallel-aware Append.
pub(crate) fn parallel_append(
    st: &PlannerState,
    mut nonpartial: Vec<Rc<Path>>,
    mut partial: Vec<Rc<Path>>,
    parallel_workers: u32,
    parallel_aware: bool,
    shape: &Rc<Shape>,
) -> Path {
    if parallel_aware {
        // PG `create_append_path`: sort nonpartial subpaths by total cost descending and partial
        // subpaths by startup cost descending (`append_total_cost_compare`, `append_startup_cost_compare`).
        nonpartial.sort_by(|a, b| b.cost.total.total_cmp(&a.cost.total).then_with(|| b.cost.startup.total_cmp(&a.cost.startup)));
        partial.sort_by(|a, b| b.cost.startup.total_cmp(&a.cost.startup).then_with(|| b.cost.total.total_cmp(&a.cost.total)));
    }
    let first_partial = nonpartial.len();
    let mut subpaths = nonpartial;
    subpaths.append(&mut partial);
    let (cost, rows, disabled) = parallel_append_cost(st, &subpaths, first_partial, parallel_workers);
    let width = subpaths.iter().map(|p| p.width).fold(0.0, f64::max);
    let safe = subpaths.iter().all(|p| p.safe);
    let shape = Rc::clone(shape);
    let parts_for_build = subpaths.clone();
    let path = Path::new(st, cost, rows, width, move |st| {
        let mut children = Vec::with_capacity(parts_for_build.len());
        let mut below = crate::context::Below { serial: Vec::new(), append_aware: parallel_aware };
        let mut before = 0usize;
        for (i, part) in parts_for_build.iter().enumerate() {
            let child = part.build(st)?;
            let own = std::mem::take(&mut st.below);
            let mut scans = Vec::new();
            child.driving_scans(&mut scans);
            let count = scans.len();
            if parallel_aware && i < first_partial {
                below.serial.extend(before..before + count);
            } else {
                below.serial.extend(own.serial.iter().map(|at| at + before));
            }
            below.append_aware |= own.append_aware;
            before += count;
            children.push(child);
        }
        st.below = below;
        if let Some((first, others)) = children.split_first() {
            others.iter().try_for_each(|child| crate::setop::check_same_row_shape(first, child))?;
        }
        let kind = AppendNode { children, merge: Vec::new(), rels: shape.rels.clone(), prune: shape.prune.clone(), ..AppendNode::default() };
        let mut node = st.new_node(NodeKind::Append(kind), shape.out.clone());
        node.vars.clone_from(&shape.vars);
        Ok(node)
    });
    Path { disabled, safe, workers: parallel_workers, ..path }
}

/// PG `create_gather_path` over a partial/parallel Append path (used by `setop::union_all_paths` and `prepunion.c`).
pub(crate) fn gather_path(st: &PlannerState, subpath: &Rc<Path>) -> Option<Path> {
    if !st.parallel_mode_ok || !subpath.safe || subpath.workers == 0 {
        return None;
    }
    let p = &st.ctx.options.parallel;
    let workers = subpath.workers;
    let rows = clamp_rows(subpath.rows * parallel_divisor(st, workers));
    let startup = subpath.cost.startup + p.setup_cost;
    let total = startup + (subpath.cost.total - subpath.cost.startup) + p.tuple_cost * rows;
    let below = Rc::clone(subpath);
    let width = subpath.width as u32;
    let path = Path::new(st, Cost { startup, total }, rows, subpath.width, move |st| {
        let mut input = below.build(st)?;
        let prev = std::mem::take(&mut st.below);
        crate::parallel::attach_deferred_gather(
            &mut input,
            &crate::parallel::DeferredGatherSpec {
                workers,
                single_copy: false,
                is_merge: false,
                hidden: false,
                serial: prev.serial,
                append_aware: prev.append_aware,
                est: Estimate {
                    startup_cost: startup,
                    total_cost: total,
                    rows: rows.round().max(1.0),
                    width,
                },
                split_agg: None,
            },
        );
        Ok(input)
    });
    Some(Path { disabled: subpath.disabled, safe: false, workers: 0, ..path })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::ResultNode;
    use crate::wanted::Equal;
    use pgarbor_catalog::testing;
    use pgarbor_types::{Datum, TypeId};

    fn mk_path(st: &PlannerState, cost: Cost, rows: f64, workers: u32, safe: bool) -> Rc<Path> {
        let mut p = Path::new(st, cost, rows, 4.0, |st| {
            let mut n = st.new_node(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            n.vars = vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)];
            Ok(n)
        });
        p.workers = workers;
        p.safe = safe;
        Rc::new(p)
    }

    #[test]
    fn parallel_append_workers_and_cost_follow_pg_rules() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut options = PlanOptions::default();
        options.parallel.append = true;
        options.parallel.workers_per_gather = 4;
        options.parallel.leader_participation = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.parallel_mode_ok = true;

        let p1 = mk_path(&st, Cost { startup: 1.0, total: 20.0 }, 100.0, 2, true);
        let p2 = mk_path(&st, Cost { startup: 0.5, total: 10.0 }, 50.0, 1, true);
        assert_eq!(parallel_append_workers(&[Rc::clone(&p1), Rc::clone(&p2)], true, 4), 2);
        assert_eq!(append_nonpartial_cost(&[10.0, 7.0, 5.0, 3.0], 2), 13.0);

        let mut r1 = Rel::new(false, Rc::new(Equal::default()));
        r1.consider_parallel = true;
        r1.add(Path::clone(&p1));
        r1.add_partial(Path::clone(&p1));
        let mut r2 = Rel::new(false, Rc::new(Equal::default()));
        r2.consider_parallel = true;
        r2.add(Path::clone(&p2));
        r2.add_partial(Path::clone(&p2));

        let shape = Shape {
            vars: vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)],
            out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            ..Shape::default()
        };
        let rel = paths(&st, &[Input { rel: r1, keys: Vec::new() }, Input { rel: r2, keys: Vec::new() }], &Goal::default(), shape)?;
        assert!(rel.consider_parallel);
        assert!(!rel.partial.is_empty());
        let g = gather_path(&st, &rel.partial[0]);
        assert!(g.is_some());
        let built = g.ok_or_else(|| PgError::internal("expected gather path"))?.build(&mut st)?;
        assert!(built.props.iter().any(|p| p.key == crate::parallel::DEFERRED_GATHER_PROP));
        Ok(())
    }

    #[test]
    fn first_rows_append_and_merge_append_include_fractional_paths() -> Result<()> {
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
        let st = PlannerState::new(&ctx);
        let key = SortKeySpec {
            expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };
        let mk_ordered = |startup: f64, total: f64| {
            let mut p = Path::clone(&mk_path(&st, Cost { startup, total }, 100.0, 0, false));
            p.order = vec![key.clone()];
            p
        };
        // Three non-dominated paths when first_rows=true:
        // - startup=0,   total=100 (quickest startup)
        // - startup=10,  total=50  (cheapest at fraction=0.25: 10 + 0.25*40 = 20 vs 25 vs 36.25)
        // - startup=30,  total=45  (cheapest total)
        let mut r1 = Rel::new(true, Rc::new(Equal::default()));
        r1.add(mk_ordered(0.0, 100.0));
        r1.add(mk_ordered(10.0, 50.0));
        r1.add(mk_ordered(30.0, 45.0));
        let mut r2 = Rel::new(true, Rc::new(Equal::default()));
        r2.add(mk_ordered(0.0, 100.0));
        r2.add(mk_ordered(10.0, 50.0));
        r2.add(mk_ordered(30.0, 45.0));

        let goal = Goal { order: vec![key.clone()], fraction: 0.25, ..Goal::default() };
        let shape = Shape {
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            rels: vec![1],
            ..Shape::default()
        };
        let rel = paths(
            &st,
            &[Input { rel: r1, keys: vec![key.clone()] }, Input { rel: r2, keys: vec![key.clone()] }],
            &goal,
            shape,
        )?;
        // Unordered Append picks the fractional subpaths (startup=10 each -> total=100+1.0, startup=10).
        let frac_unordered = rel.paths.iter().any(|p| p.order.is_empty() && (p.cost.startup - 10.0).abs() < 1e-9);
        assert!(frac_unordered, "expected fractional unordered Append path, got {:?}", rel.paths);
        // Merge Append picks the fractional subpaths (startup=10 each -> sum=20 + compare startup).
        let ordered_paths: Vec<&Rc<Path>> = rel.paths.iter().filter(|p| p.order.as_slice() == std::slice::from_ref(&key)).collect();
        assert_eq!(ordered_paths.len(), 3, "expected total, startup, and fractional Merge Append paths: {ordered_paths:?}");
        let mut startups: Vec<f64> = ordered_paths.iter().map(|p| p.cost.startup).collect();
        startups.sort_by(f64::total_cmp);
        assert!(startups[1] > startups[0] + 15.0 && startups[2] > startups[1] + 35.0, "expected distinct startup/fractional/total Merge Append costs: {startups:?}");
        Ok(())
    }

    #[test]
    fn parallel_append_sorts_partial_subpaths_by_descending_startup() -> Result<()> {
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
        let low = Path::new(&st, Cost { startup: 1.0, total: 10.0 }, 10.0, 4.0, |st| {
            let mut n = st.new_node(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            n.vars = vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)];
            Ok(n)
        });
        let high = Path::new(&st, Cost { startup: 5.0, total: 20.0 }, 20.0, 4.0, |st| {
            let mut n = st.new_node(
                NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
                vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            n.vars = vec![BoundExpr::constant(Datum::Int4(2), TypeId::INT4)];
            Ok(n)
        });
        let shape = Rc::new(Shape {
            vars: vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)],
            out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            ..Shape::default()
        });
        let p = parallel_append(&st, Vec::new(), vec![Rc::new(low), Rc::new(high)], 2, true, &shape);
        let node = p.build(&mut st)?;
        let NodeKind::Append(app) = node.kind else {
            return Err(PgError::internal("expected Append"));
        };
        assert_eq!(app.children.len(), 2);
        assert_eq!(app.children[0].est.startup_cost, 5.0);
        assert_eq!(app.children[1].est.startup_cost, 1.0);
        Ok(())
    }
}
