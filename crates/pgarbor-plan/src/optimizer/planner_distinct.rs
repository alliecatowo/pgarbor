//! Ordered and DISTINCT path planning split from `planner.rs`.
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::{Datum, TypeId};

use super::super::costsize::get_parallel_divisor;
use super::{make_gather_merge_path, make_gather_path};
use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::logical::{LogicalDistinct, LogicalNode, LogicalPlan, LogicalSetKind};
use crate::parallel;
use crate::paths::{Goal, Path, Rel};
use crate::plan::{DistinctNode, DistinctStrategy, LimitNode, NodeKind, PlanNode, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::wanted::{Equal, RowCount, Share};

// ---------------------------------------------------------------------------------------------
// make_ordered_path (PG planner.c:7862)
// ---------------------------------------------------------------------------------------------

/// PG `make_ordered_path` (src/backend/optimizer/plan/planner.c:7862).
///
/// Return a path ordered by `keys` derived from `path`. Returns `None` if `path` is not already
/// sorted and is neither `cheapest_path` nor partially presorted with `enable_incremental_sort`.
pub(crate) fn make_ordered_path(
    st: &PlannerState,
    lp: &LogicalPlan,
    input: &Rel,
    path: &Rc<Path>,
    cheapest_path: &Rc<Path>,
    keys: &[SortKeySpec],
    kept: Option<f64>,
) -> Result<Option<Path>> {
    let given = input.equal.presorted(&path.order, keys);
    if given == keys.len() {
        return Ok(Some(Path::clone(path)));
    }
    let given = if st.ctx.options.enable_incremental_sort { given } else { 0 };
    if given == 0 && !Rc::ptr_eq(path, cheapest_path) {
        return Ok(None);
    }
    crate::upper::sort_path(st, lp, path, keys, given, kept).map(Some)
}

// ---------------------------------------------------------------------------------------------
// create_ordered_paths (PG planner.c:5534)
// ---------------------------------------------------------------------------------------------

/// PG `create_ordered_paths` (src/backend/optimizer/plan/planner.c:5534).
///
/// Build paths emitting rows in `keys` order from both `input.paths` and `input.partial`
/// (adding `Gather Merge` over sorted partial paths when parallel execution is allowed).
pub(crate) fn create_ordered_paths(
    st: &PlannerState,
    lp: &LogicalPlan,
    input: &Rel,
    keys: &[SortKeySpec],
    kept: Option<f64>,
) -> Result<Rel> {
    let keys = input.equal.needed(keys);
    let mut out = input.next();
    let cheapest = input.cheapest()?;
    for path in &input.paths {
        if let Some(sorted) = make_ordered_path(st, lp, input, path, cheapest, &keys, kept)? {
            out.add(sorted);
        }
    }

    // PG planner.c:5627: wrap already-sorted partial paths directly in Gather Merge, or sort the
    // cheapest partial path / incrementally sort any partially presorted partial path first.
    if st.parallel_mode_ok && input.consider_parallel && !keys.is_empty() && !input.partial.is_empty() && st.ctx.options.parallel.workers_per_gather > 0 {
        let cheapest_partial = &input.partial[0];
        let enable_inc = st.ctx.options.enable_incremental_sort;
        let gathermerge = st.ctx.options.parallel.gathermerge;
        let input_rows = cheapest.rows.max(1.0);
        for path in &input.partial {
            let total_rows = clamp_rows((path.rows * get_parallel_divisor(st, path.workers)).min(input_rows));
            let given = input.equal.presorted(&path.order, &keys);
            if given == keys.len() {
                out.add_partial(Path::clone(path));
                if let Some(gm) = make_gather_merge_path(st, path, total_rows, keys.clone()) {
                    out.add(gm);
                }
                if !gathermerge {
                    let g = make_gather_path(st, path, total_rows, false);
                    out.add(crate::upper::sort_path(st, lp, &g, &keys, 0, kept)?);
                }
                continue;
            }
            let presorted = if enable_inc { given } else { 0 };
            if !Rc::ptr_eq(path, cheapest_partial) && presorted == 0 {
                continue;
            }
            let sorted = Rc::new(crate::upper::sort_path(st, lp, path, &keys, presorted, kept)?);
            out.add_partial(Path::clone(&sorted));
            if let Some(gm) = make_gather_merge_path(st, &sorted, total_rows, keys.clone()) {
                out.add(gm);
            }
            if !gathermerge && Rc::ptr_eq(path, cheapest_partial) {
                let g = make_gather_path(st, path, total_rows, false);
                out.add(crate::upper::sort_path(st, lp, &g, &keys, 0, kept)?);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Distinct (PG planner.c:5016, 5086, 5269)
// ---------------------------------------------------------------------------------------------

/// Column slots and collations carried by a `Distinct` node.
#[derive(Clone)]
struct DistinctMade {
    slots: Vec<u32>,
    collations: Vec<Oid>,
}

pub(super) fn asc_distinct_key(expr: BoundExpr) -> SortKeySpec {
    SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None }
}

fn distinct_node(st: &mut PlannerState, input: PlanNode, strategy: DistinctStrategy, made: &DistinctMade) -> PlanNode {
    let (out, vars) = (input.out.clone(), input.vars.clone());
    let kind = DistinctNode { strategy, input, key_slots: made.slots.clone(), collations: made.collations.clone() };
    let mut node = st.new_node(NodeKind::Distinct(Box::new(kind)), out);
    node.vars = vars;
    node
}

fn distinct_unique_path(st: &PlannerState, input: &Path, num_keys: usize, groups: f64, made: DistinctMade) -> Path {
    let cost = Cost { total: input.cost.total + cpu_operator_cost() * input.rows * num_keys as f64, ..input.cost };
    let path = input.above(st, cost, move |st, input| Ok(distinct_node(st, input, DistinctStrategy::Sorted, &made)));
    Path { rows: groups, ..path }
}

fn distinct_hashed_path(st: &PlannerState, input: &Path, exprs: &[BoundExpr], num_keys: usize, groups: f64, made: DistinctMade) -> Path {
    let cost = input.cost.hashed(input.rows, groups, num_keys, 0.0).spilled(input.rows, input.width, groups, 0, st.ctx.options.hash_mem);
    let tlist_per_row: f64 = exprs
        .iter()
        .map(|e| crate::qual_order::per_row(st.ctx.env, &st.subplans, e) * cpu_operator_cost())
        .sum();
    let cost = Cost { total: cost.total + tlist_per_row * groups, ..cost };
    let path = input.above(st, cost, move |st, input| Ok(distinct_node(st, input, DistinctStrategy::Hashed, &made)));
    let disabled = input.disabled + u32::from(!st.ctx.options.enable_hashagg);
    Path { rows: groups, disabled, order: Vec::new(), ..path }
}

fn distinct_first_row(st: &PlannerState, input: &Path) -> Path {
    let one = Share { limit: Some(RowCount::Known(1.0)), ..Share::default() };
    let (cost, rows) = one.limited(input.cost, input.rows);
    let path = input.above(st, cost, move |st, input| {
        let (out, vars) = (input.out.clone(), input.vars.clone());
        let count = Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
        let limit = LimitNode { input, count, offset: None, with_ties: false, ties_keys: Vec::new() };
        let mut node = st.new_node(NodeKind::Limit(Box::new(limit)), out);
        node.vars = vars;
        Ok(node)
    });
    Path { rows, ..path }
}

fn distinct_hashable(st: &PlannerState, keys: &[BoundExpr]) -> Result<bool> {
    let mut hashable = true;
    for key in keys {
        hashable &= pgarbor_types::compare::is_hashable(st.ctx.env, key.ty)?;
    }
    Ok(hashable)
}

fn exprs_ok_for_partial_distinct(st: &PlannerState, exprs: &[BoundExpr]) -> bool {
    exprs.iter().all(|e| parallel::is_parallel_safe(st, e))
}

/// Bundled parameters for [`create_partial_distinct_paths`].
pub(crate) struct PartialDistinctArgs<'a> {
    pub exprs: &'a [BoundExpr],
    pub keys: &'a [SortKeySpec],
    pub groups: f64,
    pub key_slots: &'a [u32],
    pub collations: &'a [Oid],
    pub on: bool,
    pub hashes: bool,
    pub sorts: bool,
}

/// PG `create_partial_distinct_paths` (src/backend/optimizer/plan/planner.c:5086).
///
/// Builds partial `Distinct` paths over `input.partial` (keeping `DISTINCT ON` and
/// non-`parallel_safe` expressions out of partial workers per PG 18.7 `planner.c:5086`), wraps
/// them in `Gather` / `Gather Merge`, and adds final `Distinct` (or `Limit 1` for
/// constant-keyed distinct) paths above the gather.
pub(crate) fn create_partial_distinct_paths(
    st: &PlannerState,
    source: &LogicalPlan,
    input: &Rel,
    args: PartialDistinctArgs<'_>,
) -> Result<Option<Rel>> {
    let PartialDistinctArgs { exprs, keys, groups, key_slots, collations, on, hashes, sorts } = args;
    let p = &st.ctx.options.parallel;
    if !st.parallel_mode_ok
        || !input.consider_parallel
        || input.partial.is_empty()
        || p.workers_per_gather == 0
        || on
        || key_slots.is_empty()
        || key_slots.len() != source.out.len()
        || !exprs_ok_for_partial_distinct(st, exprs)
    {
        return Ok(None);
    }
    let cheapest_partial = &input.partial[0];
    if cheapest_partial.workers == 0 {
        return Ok(None);
    }
    // PG planner.c:5127: estimate_num_groups(root, distinctExprs, cheapest_partial_path->rows, NULL, NULL).
    let partial_rows = if keys.is_empty() {
        1.0
    } else if crate::sort_limit::has_groups(source) {
        cheapest_partial.rows.max(1.0)
    } else {
        crate::join_size::groups(st, source, exprs, cheapest_partial.rows.max(1.0))?.0
            .max(1.0)
            .min(cheapest_partial.rows.max(1.0))
    };
    let made = DistinctMade { slots: key_slots.to_vec(), collations: collations.to_vec() };
    let mut partial_rel = input.next();
    partial_rel.consider_parallel = true;

    if keys.is_empty() {
        if !exprs.is_empty() {
            for path in &input.partial {
                if path.workers == 0 {
                    continue;
                }
                partial_rel.add_partial(distinct_first_row(st, path));
            }
        }
    } else if sorts {
        for path in &input.partial {
            if path.workers == 0 {
                continue;
            }
            let mut sequences = vec![keys.to_vec()];
            if st.ctx.options.enable_distinct_reordering
                && let Some((other, matched)) = crate::upper::resequenced(&input.equal, &path.order, keys)
                    && (matched == keys.len() || st.ctx.options.enable_incremental_sort) {
                        sequences.push(other);
                    }
            for ord in sequences {
                if let Some(sorted) = make_ordered_path(st, source, input, path, cheapest_partial, &ord, None)? {
                    partial_rel.add_partial(distinct_unique_path(st, &sorted, ord.len(), partial_rows, made.clone()));
                }
            }
        }
    }

    // PG planner.c:5219: enable_hashagg is a hard off-switch for partial hashed distinct paths.
    if hashes && !keys.is_empty() && st.ctx.options.enable_hashagg {
        partial_rel.add_partial(distinct_hashed_path(st, cheapest_partial, exprs, keys.len(), partial_rows, made.clone()));
    }

    if partial_rel.partial.is_empty() {
        return Ok(None);
    }

    let input_rows = input.cheapest().map_or(f64::INFINITY, |c| c.rows.max(1.0));
    let mut gathered: Vec<Path> = Vec::new();
    for path in &partial_rel.partial {
        if path.workers == 0 {
            continue;
        }
        let gathered_rows = if keys.is_empty() {
            clamp_rows(get_parallel_divisor(st, path.workers))
        } else {
            clamp_rows((path.rows * get_parallel_divisor(st, path.workers)).min(input_rows))
        };
        if keys.is_empty() {
            gathered.push(make_gather_path(st, path, gathered_rows, false));
        } else if !path.order.is_empty() {
            if let Some(gm) = make_gather_merge_path(st, path, gathered_rows, path.order.clone()) {
                gathered.push(gm);
            }
            // PG planner.c:5250+: also consider unordered Gather so final Distinct can use
            // hashing or avoid Gather Merge when enable_gathermerge=off.
            gathered.push(make_gather_path(st, path, gathered_rows, false));
        } else {
            // Unordered Gather over Partial Distinct(Hashed).
            gathered.push(make_gather_path(st, path, gathered_rows, false));
            // Also consider Gather Merge -> Sort -> Partial Distinct(Hashed) so final Unique skips sorting.
            if sorts && st.ctx.options.enable_sort {
                let sort_size = crate::scan_cost::SortSize {
                    rows: path.rows.max(1.0),
                    width: path.width,
                    kept: None,
                    memory: st.ctx.options.work_mem,
                };
                let sort_cost = path.cost.sorted(sort_size);
                let sort_keys = keys.to_vec();
                let sorted_partial = {
                    let p = path.above(st, sort_cost, move |st, child| {
                        crate::sort_limit::sort_node(st, child, sort_keys.clone(), None, 0)
                    });
                    Path { order: keys.to_vec(), ..p }
                };
                if let Some(gm) = make_gather_merge_path(st, &Rc::new(sorted_partial), gathered_rows, keys.to_vec()) {
                    gathered.push(gm);
                }
            }
        }
    }

    if gathered.is_empty() {
        return Ok(None);
    }

    let mut final_rel = input.next();
    for g in &gathered {
        if keys.is_empty() {
            final_rel.add(distinct_first_row(st, g));
            continue;
        }
        if !g.order.is_empty() {
            if sorts {
                final_rel.add(distinct_unique_path(st, g, g.order.len(), groups, made.clone()));
            }
            continue;
        }
        if hashes && st.ctx.options.enable_hashagg {
            final_rel.add(distinct_hashed_path(st, g, exprs, keys.len(), groups, made.clone()));
        }
        if sorts && st.ctx.options.enable_sort {
            let sorted = crate::upper::sort_path(st, source, g, keys, 0, None)?;
            final_rel.add(distinct_unique_path(st, &sorted, keys.len(), groups, made.clone()));
        }
    }

    Ok((!final_rel.paths.is_empty()).then_some(final_rel))
}

/// PG `create_distinct_paths` (src/backend/optimizer/plan/planner.c:5016).
pub(crate) fn create_distinct_paths(
    st: &mut PlannerState,
    d: &LogicalDistinct,
    goal: Goal,
) -> Result<Rel> {
    let is_union = matches!(&d.input.node, LogicalNode::SetOp(u) if u.kind == LogicalSetKind::UnionAll);
    if is_union || d.on || !st.parallel_mode_ok || st.ctx.options.parallel.workers_per_gather == 0 {
        return crate::sort_limit::distinct_paths(st, d, goal);
    }

    let collation = |slot: u32| d.input.vars.get(slot as usize).map_or(0, |v| v.collation);
    let collations: Vec<Oid> = d.key_slots.iter().map(|&slot| collation(slot)).collect();
    let mut exprs = Vec::with_capacity(d.key_slots.len());
    for &slot in &d.key_slots {
        let var = d.input.vars.get(slot as usize).map(|e| e.clone().collated(collation(slot)));
        exprs.push(var.ok_or_else(|| PgError::internal(format!("DISTINCT key slot {slot} does not exist")))?);
    }
    let hashes = distinct_hashable(st, &exprs)?;
    let sorts = crate::sort_limit::sortable(st, &exprs)?;
    let source = &d.input;
    let equal = Equal::in_rows_of(source);
    let needed = equal.distinct(&exprs);
    let first_by = equal.needed(&goal.order_by);
    let mut keys: Vec<SortKeySpec> = first_by.iter().take_while(|k| needed.contains(&&k.expr)).cloned().collect();
    for e in needed {
        if !keys.iter().any(|k| k.expr == *e) {
            keys.push(asc_distinct_key(e.clone()));
        }
    }
    let keys = equal.needed(&keys);
    let columns = keys.len();
    let input = crate::upper::paths(st, source, goal.ordered(keys.clone(), true))?;
    let rows = input.cheapest()?.rows;
    let groups = if crate::sort_limit::has_groups(source) { rows } else { crate::join_size::groups(st, source, &exprs, rows)?.0 };
    let made = DistinctMade { slots: d.key_slots.clone(), collations: collations.clone() };

    let mut out = input.next();
    if keys.is_empty() && !exprs.is_empty() {
        for path in &input.paths {
            out.add(distinct_first_row(st, path));
        }
    } else {
        if sorts {
            for path in &input.paths {
                let mut sequences = vec![keys.clone()];
                if st.ctx.options.enable_distinct_reordering
                    && let Some((other, matched)) = crate::upper::resequenced(&input.equal, &path.order, &keys)
                        && (matched == keys.len() || st.ctx.options.enable_incremental_sort) {
                            sequences.push(other);
                        }
                for ord in sequences {
                    if let Some(sorted) = crate::upper::in_order(st, source, &input, path, &ord, None)? {
                        out.add(distinct_unique_path(st, &sorted, columns, groups, made.clone()));
                    }
                }
            }
        }
        if hashes && (st.ctx.options.enable_hashagg || out.paths.is_empty()) {
            out.add(distinct_hashed_path(st, input.cheapest()?, &exprs, keys.len(), groups, made));
        }
    }

    if let Some(parallel_rel) = create_partial_distinct_paths(
        st,
        source,
        &input,
        PartialDistinctArgs {
            exprs: &exprs,
            keys: &keys,
            groups,
            key_slots: &d.key_slots,
            collations: &collations,
            on: d.on,
            hashes,
            sorts,
        },
    )? {
        for path in parallel_rel.paths {
            out.add(Path::clone(&path));
        }
    }

    Ok(out)
}
