//! Parallel `Append` costing, worker selection, path construction, and `Gather` wrapping.
use std::rc::Rc;

use super::Shape;
use crate::context::PlannerState;
use crate::cost::cpu_tuple_cost;
use crate::paths::Path;
use crate::plan::{AppendNode, Estimate, NodeKind};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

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

pub(super) fn parallel_append_workers_with_nonpartial(partial_paths: &[Rc<Path>], n_children: usize, max_workers: u32) -> u32 {
    let max_child = partial_paths.iter().map(|p| p.workers).max().unwrap_or(0);
    crate::optimizer::prepunion::parallel_append_worker_count(max_child, n_children, true, max_workers)
}

/// PG `accumulate_append_subpath` for parallel Append (`nonpartial_subpaths` may be present).
pub(super) fn accumulate_parallel_subpath(path: &Rc<Path>, to: &mut Vec<Rc<Path>>, _nonpartial: Option<&mut Vec<Rc<Path>>>) {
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
