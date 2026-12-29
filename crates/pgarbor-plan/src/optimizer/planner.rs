//! Ported from PostgreSQL 18.7's `src/backend/optimizer/plan/planner.c` under the PostgreSQL
//! License (`THIRD_PARTY_NOTICES.md`):
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, The Regents of the University of California
//!
//! Upper pathification: `apply_scanjoin_target_to_paths`, `make_sort_input_target`,
//! `create_grouping_paths`, `create_partial_grouping_paths`, `create_distinct_paths`,
//! `create_window_paths`, `create_ordered_paths`, and `create_limit_path`, plus
//! `standard_planner`'s `parallelModeOK` preconditions.
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

use super::costsize::{cost_agg, cost_group, gather_merge_cost, get_parallel_divisor, AggClauseCosts, QualCost};
pub(crate) use super::costsize::cost_windowagg;
use super::pathnodes::{PlannerInfo, RelId};
use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::logical::{LogicalAggregate, LogicalDistinct, LogicalLimit, LogicalNode, LogicalPlan, LogicalSetKind, LogicalWindow};
use crate::parallel::{self, Hazard};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{AggStrategy, DistinctNode, DistinctStrategy, Estimate, GatherNode, LimitNode, NodeKind, PlanNode, Prop, PropValue, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::wanted::{Equal, RowCount, Share};

/// Scratch flag key ensuring `parallelModeOK` is evaluated once at the statement root.
const PARALLEL_MODE_CHECKED: &str = "optimizer.parallel_mode_checked";

// ---------------------------------------------------------------------------------------------
// Parallel-mode preconditions (PG `standard_planner`)
// ---------------------------------------------------------------------------------------------

/// PG `standard_planner`: decide whether parallel mode is allowed for this statement before
/// `query_planner` runs, and store it on `st.parallel_mode_ok`.
///
/// Mirrors the preconditions in `standard_planner` (`planner.c:393-411`) and
/// `parallel::parallelize`:
/// - `max_parallel_workers_per_gather > 0`
/// - not a scrollable cursor
/// - not inside a DML statement (`changed_scan` / `dml_rows`)
/// - no `LockRows` or `BindCtes` (modifying/materialized CTEs) in the logical tree
/// - no parallel-unsafe (`proparallel = 'u'`) functions anywhere in the logical tree
pub(crate) fn init_parallel_mode_ok(st: &mut PlannerState, lp: &LogicalPlan) {
    if st.scratch.contains_key(PARALLEL_MODE_CHECKED) {
        return;
    }
    st.scratch.insert(PARALLEL_MODE_CHECKED, 1);
    let opts = &st.ctx.options;
    let ok = opts.parallel.workers_per_gather > 0
        && !opts.cursor_scroll
        && st.changed_scan.is_none()
        && st.dml_rows.is_empty()
        && st.ctes.is_empty()
        && !st.dep_functions.iter().any(|f| parallel::function_hazard(st, *f) == Hazard::Unsafe)
        && !logical_blocks_parallel(st, lp);
    st.parallel_mode_ok = ok;
}

/// Check whether `e` contains a parallel-unsafe function (including inside nested `SubLink` queries).
fn expr_blocks_parallel(st: &PlannerState, e: &BoundExpr) -> bool {
    let mut found = false;
    e.walk(&mut |x: &BoundExpr| {
        if found {
            return false;
        }
        if parallel::node_hazard(st, x) == Hazard::Unsafe {
            found = true;
            return false;
        }
        if let ExprKind::SubLink(sl) = &x.kind {
            if let Some(test) = &sl.test
                && expr_blocks_parallel(st, test) {
                    found = true;
                    return false;
                }
            if query_blocks_parallel(st, &sl.subquery) {
                found = true;
                return false;
            }
            return false;
        }
        true
    });
    found
}

/// Check whether a `BoundQuery` (inside a `SubLink`) contains a parallel-unsafe function, CTE, or lock.
fn query_blocks_parallel(st: &PlannerState, q: &pgarbor_sql::ir::BoundQuery) -> bool {
    if !q.ctes.is_empty() || !q.locking.is_empty() {
        return true;
    }
    if q.limit.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
        || q.offset.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
    {
        return true;
    }
    match &q.body {
        pgarbor_sql::ir::QueryBody::Select(sel) => {
            if sel.target_list.iter().any(|t| expr_blocks_parallel(st, &t.expr))
                || sel.where_.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
                || sel.having.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
                || sel.windows.iter().any(|w| {
                    w.partition_by.iter().any(|e| expr_blocks_parallel(st, e))
                        || w.order_by.iter().any(|k| expr_blocks_parallel(st, &k.expr))
                })
            {
                return true;
            }
            if sel.range_table.iter().any(|rte| range_blocks_parallel(st, &rte.kind)) {
                return true;
            }
            sel.from.iter().any(|f| from_blocks_parallel(st, f))
        }
        pgarbor_sql::ir::QueryBody::SetOp(op) => {
            query_blocks_parallel(st, &op.left) || query_blocks_parallel(st, &op.right)
        }
        pgarbor_sql::ir::QueryBody::Values(values) => {
            values.rows.iter().any(|r| r.iter().any(|e| expr_blocks_parallel(st, e)))
        }
    }
}

fn range_blocks_parallel(st: &PlannerState, kind: &pgarbor_sql::ir::RangeKind) -> bool {
    match kind {
        pgarbor_sql::ir::RangeKind::Relation { sample, .. } => sample.as_ref().is_some_and(|s| {
            expr_blocks_parallel(st, &s.percent) || s.repeatable.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
        }),
        pgarbor_sql::ir::RangeKind::Subquery { query } => query_blocks_parallel(st, query),
        pgarbor_sql::ir::RangeKind::Function { funcs, .. } => funcs.iter().any(|f| expr_blocks_parallel(st, &f.expr)),
        pgarbor_sql::ir::RangeKind::Values { values } => {
            values.rows.iter().any(|r| r.iter().any(|e| expr_blocks_parallel(st, e)))
        }
        pgarbor_sql::ir::RangeKind::Computed { exprs, .. } => exprs.iter().any(|(_, e)| expr_blocks_parallel(st, e)),
        pgarbor_sql::ir::RangeKind::Cte { .. } | pgarbor_sql::ir::RangeKind::Transition { .. } => false,
    }
}

fn from_blocks_parallel(st: &PlannerState, item: &pgarbor_sql::ir::FromItem) -> bool {
    match item {
        pgarbor_sql::ir::FromItem::Range(_) => false,
        pgarbor_sql::ir::FromItem::Join(j) => {
            j.quals.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
                || from_blocks_parallel(st, &j.left)
                || from_blocks_parallel(st, &j.right)
        }
    }
}

/// Check whether `lp` contains `LockRows`, `BindCtes`, or any parallel-unsafe function call
/// (PG `max_parallel_hazard` != `PROPARALLEL_UNSAFE`).
fn logical_blocks_parallel(st: &PlannerState, lp: &LogicalPlan) -> bool {
    let exprs_unsafe = |exprs: &[BoundExpr]| exprs.iter().any(|e| expr_blocks_parallel(st, e));
    match &lp.node {
        LogicalNode::LockRows(_) | LogicalNode::BindCtes(_) => true,
        LogicalNode::Scan(s) => {
            if exprs_unsafe(&s.quals) {
                return true;
            }
            match &s.source {
                crate::logical::ScanSource::Subquery(sub) => logical_blocks_parallel(st, sub),
                crate::logical::ScanSource::Function { funcs, .. } => funcs.iter().any(|f| expr_blocks_parallel(st, &f.expr)),
                crate::logical::ScanSource::Values { rows } => rows.iter().any(|r| exprs_unsafe(r)),
                crate::logical::ScanSource::Sample { sample, .. } => {
                    expr_blocks_parallel(st, &sample.percent)
                        || sample.repeatable.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
                }
                _ => false,
            }
        }
        LogicalNode::Filter(f) => exprs_unsafe(&f.quals) || logical_blocks_parallel(st, &f.input),
        LogicalNode::Project(p) => exprs_unsafe(&p.exprs) || logical_blocks_parallel(st, &p.input),
        LogicalNode::Join(j) => {
            exprs_unsafe(&j.quals) || logical_blocks_parallel(st, &j.left) || logical_blocks_parallel(st, &j.right)
        }
        LogicalNode::Aggregate(a) => {
            exprs_unsafe(&a.group_exprs)
                || exprs_unsafe(&a.aggrefs)
                || exprs_unsafe(&a.having)
                || a.aggrefs.iter().any(|e| match &e.kind {
                    ExprKind::Aggref(ag) => parallel::function_hazard(st, ag.agg) == Hazard::Unsafe,
                    _ => false,
                })
                || logical_blocks_parallel(st, &a.input)
        }
        LogicalNode::Window(w) => {
            exprs_unsafe(&w.partition_by)
                || w.order_by.iter().any(|k| expr_blocks_parallel(st, &k.expr))
                || exprs_unsafe(&w.funcs)
                || exprs_unsafe(&w.run_condition)
                || logical_blocks_parallel(st, &w.input)
        }
        LogicalNode::Sort(s) => s.keys.iter().any(|k| expr_blocks_parallel(st, &k.expr)) || logical_blocks_parallel(st, &s.input),
        LogicalNode::Limit(l) => {
            l.count.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
                || l.offset.as_ref().is_some_and(|e| expr_blocks_parallel(st, e))
                || logical_blocks_parallel(st, &l.input)
        }
        LogicalNode::Distinct(d) => logical_blocks_parallel(st, &d.input),
        LogicalNode::SetOp(s) => logical_blocks_parallel(st, &s.left) || logical_blocks_parallel(st, &s.right),
    }
}

// ---------------------------------------------------------------------------------------------
// Scan/join target projection and gather generation
// ---------------------------------------------------------------------------------------------

/// PG `apply_scanjoin_target_to_paths` (src/backend/optimizer/plan/planner.c:8055).
///
/// Applies the scan/join target to both `rel.pathlist` and `rel.partial_pathlist`, then generates
/// useful `Gather` / `Gather Merge` paths.
///
/// If `scanjoin_target_parallel_safe` is false, `generate_useful_gather_paths` runs *before*
/// applying the target and `partial_pathlist` is cleared (`consider_parallel = false`).
/// Otherwise both `pathlist` and `partial_pathlist` are projected first and
/// `generate_useful_gather_paths` runs afterwards so workers compute the target in parallel.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_scanjoin_target_to_paths(
    root: &mut PlannerInfo,
    st: &PlannerState,
    rel: RelId,
    scanjoin_target_cost: f64,
    scanjoin_target_width: f64,
    scanjoin_target_parallel_safe: bool,
    tlist_same_exprs: bool,
) -> Result<()> {
    pgarbor_common::stack::check()?;
    let rel_is_partitioned = root.rels[rel].is_partitioned();

    if !scanjoin_target_parallel_safe {
        // Last opportunity to gather partial paths before the non-parallel-safe target.
        root.generate_useful_gather_paths(st, rel, false)?;
        root.rels[rel].partial_pathlist.clear();
        root.rels[rel].consider_parallel = false;
    }

    if !tlist_same_exprs {
        // Project existing non-partial paths.
        let paths = std::mem::take(&mut root.rels[rel].pathlist);
        for p in paths {
            let mut next = (*p).clone();
            next.cost.total += scanjoin_target_cost * next.rows;
            next.width = scanjoin_target_width;
            root.rels[rel].pathlist.push(Rc::new(next));
        }
        // Likewise project any partial paths.
        let partials = std::mem::take(&mut root.rels[rel].partial_pathlist);
        for p in partials {
            let mut next = (*p).clone();
            next.cost.total += scanjoin_target_cost * next.rows;
            next.width = scanjoin_target_width;
            root.rels[rel].partial_pathlist.push(Rc::new(next));
        }
    }

    if rel_is_partitioned {
        let children: Vec<RelId> = root.rels[rel].part_rels.iter().copied().flatten().collect();
        for child_rel in children {
            if !root.rels[child_rel].is_dummy() {
                apply_scanjoin_target_to_paths(
                    root,
                    st,
                    child_rel,
                    scanjoin_target_cost,
                    scanjoin_target_width,
                    scanjoin_target_parallel_safe,
                    tlist_same_exprs,
                )?;
            }
        }
    }

    if root.rels[rel].consider_parallel && !root.rels[rel].is_other() {
        root.generate_useful_gather_paths(st, rel, false)?;
    }

    super::pathnode::set_cheapest(&mut root.rels[rel]);
    Ok(())
}

/// Apply `apply_scanjoin_target_to_paths` semantics to an upper [`Rel`] (projecting `paths` and
/// `partial`, then generating `Gather` / `Gather Merge` paths when parallel-safe).
#[cfg(test)]
pub(crate) fn apply_target_to_rel(
    st: &PlannerState,
    rel: &mut Rel,
    target_parallel_safe: bool,
    project_path: impl Fn(&Path) -> Path,
) -> Result<()> {
    if !target_parallel_safe {
        generate_gather_paths_for_rel(st, rel, false);
        rel.partial.clear();
        rel.consider_parallel = false;
    }
    let paths = std::mem::take(&mut rel.paths);
    for p in paths {
        rel.add(project_path(&p));
    }
    let partial = std::mem::take(&mut rel.partial);
    for p in partial {
        rel.add_partial(project_path(&p));
    }
    if rel.consider_parallel && !rel.partial.is_empty() {
        generate_gather_paths_for_rel(st, rel, false);
    }
    Ok(())
}

/// Build `Gather` (and `Gather Merge` when ordered and backed by a `Sort`) paths on an upper
/// [`Rel`] from its `partial` paths (PG `generate_gather_paths`).
pub(crate) fn generate_gather_paths_for_rel(st: &PlannerState, rel: &mut Rel, override_rows: bool) {
    let p = &st.ctx.options.parallel;
    if p.workers_per_gather == 0 || rel.partial.is_empty() {
        return;
    }
    let cheapest_partial = rel.partial[0].clone();
    let rows = if override_rows {
        clamp_rows(cheapest_partial.rows * get_parallel_divisor(st, cheapest_partial.workers))
    } else {
        rel.paths.first().map_or_else(
            || clamp_rows(cheapest_partial.rows * get_parallel_divisor(st, cheapest_partial.workers)),
            |best| best.rows,
        )
    };
    if !cheapest_partial.order.is_empty() {
        if let Some(gm) = make_gather_merge_path(st, &cheapest_partial, rows, cheapest_partial.order.clone()) {
            rel.add(gm);
        }
    } else {
        rel.add(make_gather_path(st, &cheapest_partial, rows, false));
    }
}

/// Construct a native unordered `Gather` [`Path`].
fn make_gather_path(st: &PlannerState, subpath: &Rc<Path>, rows: f64, single_copy: bool) -> Path {
    let p = &st.ctx.options.parallel;
    let workers = subpath.workers.max(1);
    let startup = subpath.cost.startup + p.setup_cost;
    let total = startup + (subpath.cost.total - subpath.cost.startup) + p.tuple_cost * rows;
    let cost = Cost { startup, total };
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: subpath.width as u32 };
    let below = Rc::clone(subpath);
    let order = if single_copy { subpath.order.clone() } else { Vec::new() };
    let path = Path::new(st, cost, rows, subpath.width, move |st| {
        let input = below.build(st)?;
        let below_info = std::mem::take(&mut st.below);
        let (out, vars, level) = (input.out.clone(), input.vars.clone(), input.level);
        let mut props = vec![Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(workers)) }];
        if single_copy {
            props.push(Prop { key: "Single Copy".to_string(), value: PropValue::Bool(true) });
        }
        let mut node = st.new_node(
            NodeKind::Gather(Box::new(GatherNode {
                input,
                workers,
                single_copy,
                merge: Vec::new(),
                hidden: false,
                serial: below_info.serial,
                append_aware: below_info.append_aware,
            })),
            out,
        );
        node.vars = vars;
        node.est = est;
        node.level = level;
        node.props = props;
        Ok(node)
    });
    Path { disabled: subpath.disabled, order, safe: false, workers: 0, ..path }
}

/// Construct a native `Gather Merge` [`Path`] over an ordered partial [`Path`].
fn make_gather_merge_path(
    st: &PlannerState,
    subpath: &Rc<Path>,
    rows: f64,
    order: Vec<SortKeySpec>,
) -> Option<Path> {
    let workers = subpath.workers;
    if workers == 0 || order.is_empty() {
        return None;
    }
    let (disabled, cost) = gather_merge_cost(st, workers, rows, subpath.disabled, subpath.cost);
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: subpath.width as u32 };
    let below = Rc::clone(subpath);
    let merge = order.clone();
    let path = Path::new(st, cost, rows, subpath.width, move |st| {
        let input = below.build(st)?;
        let below_info = std::mem::take(&mut st.below);
        let (out, vars, level) = (input.out.clone(), input.vars.clone(), input.level);
        let mut node = st.new_node(
            NodeKind::Gather(Box::new(GatherNode {
                input,
                workers,
                single_copy: false,
                merge: merge.clone(),
                hidden: false,
                serial: below_info.serial,
                append_aware: below_info.append_aware,
            })),
            out,
        );
        node.vars = vars;
        node.est = est;
        node.ordering = merge.clone();
        node.level = level;
        node.props = vec![Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(workers)) }];
        Ok(node)
    });
    Some(Path { disabled, order, safe: false, workers: 0, ..path })
}

// ---------------------------------------------------------------------------------------------
// make_sort_input_target (PG planner.c:6667)
// ---------------------------------------------------------------------------------------------

/// Result of [`make_sort_input_target`].
#[derive(Clone, Debug)]
pub(crate) struct SortInputTarget {
    /// Expressions evaluated before sorting (non-postponable cols + Vars/Aggrefs/WindowFuncs
    /// pulled from postponable columns).
    pub exprs: Vec<BoundExpr>,
    /// True when any set-returning function was postponed to above the Sort.
    pub have_postponed_srfs: bool,
    /// True when a post-sort projection is required (exprs differs from final target).
    pub needs_post_sort_projection: bool,
}

/// PG `pull_var_clause` with `PVC_INCLUDE_AGGREGATES | PVC_INCLUDE_WINDOWFUNCS | PVC_INCLUDE_PLACEHOLDERS`.
fn pull_sort_input_vars(expr: &BoundExpr, out: &mut Vec<BoundExpr>) {
    let mut push_unique = |e: &BoundExpr| {
        if !out.contains(e) {
            out.push(e.clone());
        }
    };
    expr.walk(&mut |node: &BoundExpr| match &node.kind {
        ExprKind::Column(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) => {
            push_unique(node);
            false
        }
        ExprKind::SubLink(_) | ExprKind::SubPlan(_) => false,
        _ => true,
    });
}

/// PG `make_sort_input_target` (src/backend/optimizer/plan/planner.c:6667).
///
/// Compute the target list to be computed *below* the Sort (and Distinct, if any) step when
/// ORDER BY is present. Postpones target columns without a `sortgroupref` when they are SRFs
/// (and no sortgroupref column is an SRF), volatile, or expensive (`> 10 * cpu_operator_cost`)
/// and only a subset of rows is needed (`has_limit || tuple_fraction > 0.0`).
///
/// Expressions pulled from postponed columns keep `Column`, `Aggref`, and `WindowFunc` nodes
/// intact (`PVC_INCLUDE_AGGREGATES | PVC_INCLUDE_WINDOWFUNCS | PVC_INCLUDE_PLACEHOLDERS`) so
/// a post-sort `Result` computes the volatile/expensive wrapper without recomputing aggregates
/// or window functions (e.g. `sqljson`: `JSON_ARRAYAGG(i RETURNING text) || random()::text`).
pub(crate) fn make_sort_input_target(
    st: &PlannerState,
    final_target: &[BoundExpr],
    sortgrouprefs: &[bool],
    has_target_srfs: bool,
    has_limit: bool,
    tuple_fraction: f64,
) -> SortInputTarget {
    let ncols = final_target.len();
    let mut col_is_srf = vec![false; ncols];
    let mut postpone_col = vec![false; ncols];
    let (mut have_srf, mut have_volatile, mut have_expensive, mut have_srf_sortcols) = (false, false, false, false);

    for (i, expr) in final_target.iter().enumerate() {
        let is_sortgroup = sortgrouprefs.get(i).copied().unwrap_or(false);
        if !is_sortgroup {
            if has_target_srfs && expr.contains_srf() {
                col_is_srf[i] = true;
                have_srf = true;
            } else if crate::cte::calls_volatile(expr) {
                postpone_col[i] = true;
                have_volatile = true;
            } else {
                let per_tuple = crate::qual_order::per_row(st.ctx.env, &st.subplans, expr) * cpu_operator_cost();
                if per_tuple > 10.0 * cpu_operator_cost() {
                    postpone_col[i] = true;
                    have_expensive = true;
                }
            }
        } else if !have_srf_sortcols && has_target_srfs && expr.contains_srf() {
            have_srf_sortcols = true;
        }
    }

    let postpone_srfs = have_srf && !have_srf_sortcols;
    if !(postpone_srfs || have_volatile || (have_expensive && (has_limit || tuple_fraction > 0.0))) {
        return SortInputTarget {
            exprs: final_target.to_vec(),
            have_postponed_srfs: false,
            needs_post_sort_projection: false,
        };
    }

    let mut input_exprs = Vec::with_capacity(ncols);
    let mut postponable_cols = Vec::new();
    for (i, expr) in final_target.iter().enumerate() {
        if postpone_col[i] || (postpone_srfs && col_is_srf[i]) {
            postponable_cols.push(expr);
        } else {
            input_exprs.push(expr.clone());
        }
    }
    let mut postponable_vars = Vec::new();
    for expr in postponable_cols {
        pull_sort_input_vars(expr, &mut postponable_vars);
    }
    for var in postponable_vars {
        if !input_exprs.contains(&var) {
            input_exprs.push(var);
        }
    }

    SortInputTarget {
        exprs: input_exprs,
        have_postponed_srfs: postpone_srfs,
        needs_post_sort_projection: true,
    }
}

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
        for path in &input.partial {
            let given = input.equal.presorted(&path.order, &keys);
            if given == keys.len() {
                out.add_partial(Path::clone(path));
                let total_rows = clamp_rows(path.rows * get_parallel_divisor(st, path.workers));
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
            let total_rows = clamp_rows(sorted.rows * get_parallel_divisor(st, sorted.workers));
            if let Some(gm) = make_gather_merge_path(st, &sorted, total_rows, keys.clone()) {
                out.add(gm);
            }
            if !gathermerge && Rc::ptr_eq(path, cheapest_partial) {
                let g = make_gather_path(st, path, clamp_rows(path.rows * get_parallel_divisor(st, path.workers)), false);
                out.add(crate::upper::sort_path(st, lp, &g, &keys, 0, kept)?);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Grouping / aggregation (PG planner.c:4006, 7340, 7577, 7930, 8012)
// ---------------------------------------------------------------------------------------------

/// PG `can_partial_agg` (src/backend/optimizer/plan/planner.c:8012).
///
/// Determines whether partial grouping and/or aggregation is possible and executor-safe.
pub(crate) fn can_partial_agg(st: &PlannerState, a: &LogicalAggregate) -> bool {
    if a.aggrefs.is_empty() && a.group_exprs.is_empty() {
        return false;
    }
    if a.grouping_sets.is_some() {
        return false;
    }
    let has_correlated = |e: &BoundExpr| {
        let mut found = false;
        e.walk(&mut |x: &BoundExpr| {
            found |= matches!(&x.kind, ExprKind::SubPlan(call) if !call.args.is_empty())
                || matches!(&x.kind, ExprKind::SubLink(_));
            !found
        });
        found
    };
    if a.group_exprs.iter().chain(&a.aggrefs).chain(&a.having).any(has_correlated) {
        return false;
    }
    if a.group_exprs.iter().any(|e| !parallel::is_parallel_safe(st, e)) {
        return false;
    }
    if a.having.iter().any(|e| !parallel::is_parallel_safe(st, e)) {
        return false;
    }
    for call in &a.aggrefs {
        let ExprKind::Aggref(ag) = &call.kind else { return false };
        if ag.distinct
            || !ag.order_by.is_empty()
            || !ag.direct_args.is_empty()
            || !parallel::agg_combinable(st, ag.agg, &ag.name)
            || parallel::parallel_class(st, ag.agg) != b's'
        {
            return false;
        }
        if ag.args.iter().chain(ag.filter.iter().map(|f| f.as_ref())).any(|e| !parallel::is_parallel_safe(st, e)) {
            return false;
        }
    }
    true
}

/// PG `is_degenerate_grouping` (src/backend/optimizer/plan/planner.c:4168).
pub(crate) fn is_degenerate_grouping(a: &LogicalAggregate) -> bool {
    (!a.having.is_empty() || a.grouping_sets.is_some()) && a.aggrefs.is_empty() && a.group_exprs.is_empty()
}

/// Metadata for a planner-chosen partial aggregation candidate (before `Finalize` and `Gather`).
#[derive(Clone)]
pub(crate) struct PartialAggChoice {
    pub input: Path,
    pub partial_strategy: AggStrategy,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
    pub workers: u32,
    pub is_merge: bool,
    pub merge_order: Vec<SortKeySpec>,
    pub disabled: u32,
}

/// PG `gather_grouping_paths` (src/backend/optimizer/plan/planner.c:7930).
///
/// Chooses `Gather`, `Gather Merge` when `Sort` sits below `Partial GroupAggregate`, and
/// `Gather Merge -> Sort -> Partial HashAggregate` when a hashed partial path is unsorted
/// (`SortOp::take_partial` passes partial aggregate states through while keeping stats aligned).
///
/// Each entry in `partials` is `(raw_input_path, partial_strategy, partial_est, disabled, order, has_sort_below)`
/// so `raw_input_path` retains its true scan/join estimate when built below `Partial`.
pub(crate) fn gather_grouping_paths(
    st: &PlannerState,
    partials: Vec<(Path, AggStrategy, Estimate, u32, Vec<SortKeySpec>, bool)>,
) -> Vec<PartialAggChoice> {
    let p = &st.ctx.options.parallel;
    if partials.is_empty() || p.workers_per_gather == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(partials.len() * 2);
    for (raw_input, partial_strategy, partial_est, partial_disabled, order, has_sort_below) in partials {
        let workers = raw_input.workers;
        if workers == 0 {
            continue;
        }
        let total_groups = clamp_rows(partial_est.rows * get_parallel_divisor(st, workers));
        // Unordered Gather over partial aggregate.
        let g_startup = partial_est.startup_cost + p.setup_cost;
        let g_total = g_startup + (partial_est.total_cost - partial_est.startup_cost) + p.tuple_cost * total_groups;
        let gather_est = Estimate {
            startup_cost: g_startup,
            total_cost: g_total,
            rows: total_groups,
            width: partial_est.width,
        };
        out.push(PartialAggChoice {
            input: raw_input.clone(),
            partial_strategy,
            partial_est,
            gather_est,
            workers,
            is_merge: false,
            merge_order: Vec::new(),
            disabled: partial_disabled,
        });
        // Gather Merge when Sort sits below Partial GroupAggregate.
        if has_sort_below && !order.is_empty() {
            let p_cost = Cost { startup: partial_est.startup_cost, total: partial_est.total_cost };
            let (disabled, gm_cost) = gather_merge_cost(st, workers, total_groups, partial_disabled, p_cost);
            let gm_est = Estimate {
                startup_cost: gm_cost.startup,
                total_cost: gm_cost.total,
                rows: total_groups,
                width: partial_est.width,
            };
            out.push(PartialAggChoice {
                input: raw_input,
                partial_strategy,
                partial_est,
                gather_est: gm_est,
                workers,
                is_merge: true,
                merge_order: order,
                disabled,
            });
        } else if partial_strategy == AggStrategy::Hashed && !order.is_empty() {
            // Gather Merge -> Sort -> Partial HashAggregate (parallel::insert_partial_agg_sort
            // materializes the Sort node between Gather Merge and Partial HashAggregate).
            let sort_size = crate::scan_cost::SortSize {
                rows: partial_est.rows.max(1.0),
                width: f64::from(partial_est.width),
                kept: None,
                memory: st.ctx.options.work_mem,
            };
            let sorted_cost = Cost { startup: partial_est.total_cost, total: partial_est.total_cost }.sorted(sort_size);
            let sort_disabled = partial_disabled + u32::from(!st.ctx.options.enable_sort);
            let (disabled, gm_cost) = gather_merge_cost(st, workers, total_groups, sort_disabled, sorted_cost);
            let gm_est = Estimate {
                startup_cost: gm_cost.startup,
                total_cost: gm_cost.total,
                rows: total_groups,
                width: partial_est.width,
            };
            out.push(PartialAggChoice {
                input: raw_input,
                partial_strategy,
                partial_est,
                gather_est: gm_est,
                workers,
                is_merge: true,
                merge_order: order,
                disabled,
            });
        }
    }
    out
}

/// Build an [`AggClauseCosts`] summary from per-row aggregate transition work.
pub(crate) fn agg_clause_costs(work: f64) -> AggClauseCosts {
    AggClauseCosts {
        trans_cost: QualCost { startup: 0.0, per_tuple: work * cpu_operator_cost() },
        final_cost: QualCost::default(),
        transition_space: 0.0,
    }
}

/// PG `create_partial_grouping_paths` (src/backend/optimizer/plan/planner.c:7577).
///
/// Builds partial aggregate candidates over `input.partial` (hashed, sorted, or plain) and
/// applies [`gather_grouping_paths`] to produce gathered partial-state candidates ready for
/// `AggSplit::Final`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_partial_grouping_paths(
    st: &PlannerState,
    a: &LogicalAggregate,
    input: &Rel,
    keys: &[SortKeySpec],
    groups: f64,
    width: f64,
    agg_partial_costs: &AggClauseCosts,
    can_sort: bool,
    can_hash: bool,
) -> Result<Vec<PartialAggChoice>> {
    if !input.consider_parallel || input.partial.is_empty() || !can_partial_agg(st, a) {
        return Ok(Vec::new());
    }
    let cheapest_partial = &input.partial[0];
    let worker_input_rows = cheapest_partial.rows.max(1.0);
    let divisor = get_parallel_divisor(st, cheapest_partial.workers);
    let partial_groups = if a.group_exprs.is_empty() {
        1.0
    } else {
        (groups / divisor).max(1.0).min(worker_input_rows)
    };
    let num_group_cols = keys.len();
    let num_trans = a.aggrefs.len();
    let mut partials: Vec<(Path, AggStrategy, Estimate, u32, Vec<SortKeySpec>, bool)> = Vec::new();

    if can_sort {
        for path in &input.partial {
            let given = input.equal.presorted(&path.order, keys);
            if keys.is_empty() {
                let est = cost_agg(
                    st,
                    AggStrategy::Plain,
                    false,
                    Some(agg_partial_costs),
                    0,
                    1.0,
                    num_trans,
                    &[],
                    path.disabled,
                    path.cost,
                    path.rows.max(1.0),
                    path.width,
                )?;
                let partial_est = Estimate {
                    startup_cost: est.cost.startup,
                    total_cost: est.cost.total,
                    rows: 1.0,
                    width: width as u32,
                };
                partials.push((Path::clone(path), AggStrategy::Plain, partial_est, est.disabled_nodes, Vec::new(), false));
            } else if given == keys.len() || Rc::ptr_eq(path, cheapest_partial) {
                let sorted = if given == keys.len() {
                    Path::clone(path)
                } else {
                    crate::upper::sort_path(
                        st,
                        &a.input,
                        path,
                        keys,
                        if st.ctx.options.enable_incremental_sort { given } else { 0 },
                        None,
                    )?
                };
                let est = cost_agg(
                    st,
                    AggStrategy::Sorted,
                    false,
                    Some(agg_partial_costs),
                    num_group_cols,
                    partial_groups,
                    num_trans,
                    &[],
                    sorted.disabled,
                    sorted.cost,
                    sorted.rows.max(1.0),
                    sorted.width,
                )?;
                let has_sort = given != keys.len();
                let partial_est = Estimate {
                    startup_cost: est.cost.startup,
                    total_cost: est.cost.total,
                    rows: partial_groups,
                    width: width as u32,
                };
                partials.push((sorted, AggStrategy::Sorted, partial_est, est.disabled_nodes, keys.to_vec(), has_sort));
            }
        }
    }

    if can_hash && !keys.is_empty() {
        let est = cost_agg(
            st,
            AggStrategy::Hashed,
            false,
            Some(agg_partial_costs),
            num_group_cols,
            partial_groups,
            num_trans,
            &[],
            cheapest_partial.disabled,
            cheapest_partial.cost,
            worker_input_rows,
            cheapest_partial.width,
        )?;
        let partial_est = Estimate {
            startup_cost: est.cost.startup,
            total_cost: est.cost.total,
            rows: partial_groups,
            width: width as u32,
        };
        partials.push((Path::clone(cheapest_partial), AggStrategy::Hashed, partial_est, est.disabled_nodes, keys.to_vec(), false));
    }

    Ok(gather_grouping_paths(st, partials))
}

/// Native two-phase parallel aggregate specification passed to `add_partial_grouping_paths` builders.
#[derive(Clone)]
pub(crate) struct PartialAggPlan {
    pub partial_strategy: AggStrategy,
    pub final_strategy: AggStrategy,
    pub partial_est: Estimate,
    pub gather_est: Estimate,
    pub final_est: Estimate,
    pub workers: u32,
    pub merge_order: Vec<SortKeySpec>,
}

/// PG `create_grouping_paths` / `add_paths_to_grouping_rel` (src/backend/optimizer/plan/planner.c:4006, 7340).
///
/// Adds finalized native parallel two-phase grouping paths (`Partial -> Gather [Merge] -> Final`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_partial_grouping_paths(
    st: &PlannerState,
    a: &LogicalAggregate,
    input: &Rel,
    out: &mut Rel,
    keys: &[SortKeySpec],
    groups: f64,
    width: f64,
    work: f64,
    make_native: impl Fn(&Path, Cost, f64, u32, Vec<SortKeySpec>, PartialAggPlan) -> Path,
) -> Result<()> {
    let can_sort = !a.group_exprs.is_empty() || keys.is_empty();
    let can_hash = !keys.is_empty() && st.ctx.options.enable_hashagg;
    let partial_costs = agg_clause_costs(work);
    let final_costs = agg_clause_costs(a.aggrefs.len() as f64);
    let choices = create_partial_grouping_paths(st, a, input, keys, groups, width, &partial_costs, can_sort, can_hash)?;
    for choice in choices {
        let gather_cost = Cost {
            startup: choice.gather_est.startup_cost,
            total: choice.gather_est.total_cost,
        };
        let mut strategies = Vec::with_capacity(2);
        if keys.is_empty() {
            strategies.push(AggStrategy::Plain);
        } else {
            if can_hash && !(choice.is_merge && choice.partial_strategy == AggStrategy::Hashed) {
                strategies.push(AggStrategy::Hashed);
            }
            if can_sort && choice.is_merge {
                strategies.push(AggStrategy::Sorted);
            }
        }
        for final_strategy in strategies {
            let final_est = cost_agg(
                st,
                final_strategy,
                false,
                Some(&final_costs),
                keys.len(),
                groups,
                a.aggrefs.len(),
                &a.having,
                choice.disabled,
                gather_cost,
                choice.gather_est.rows.max(1.0),
                width,
            )?;
            let est = Estimate {
                startup_cost: final_est.cost.startup,
                total_cost: final_est.cost.total,
                rows: final_est.rows,
                width: width as u32,
            };
            let merge_order = if choice.is_merge { choice.merge_order.clone() } else { Vec::new() };
            let order = if final_strategy == AggStrategy::Sorted { merge_order.clone() } else { Vec::new() };
            let plan = PartialAggPlan {
                partial_strategy: choice.partial_strategy,
                final_strategy,
                partial_est: choice.partial_est,
                gather_est: choice.gather_est,
                final_est: est,
                workers: choice.workers,
                merge_order,
            };
            out.add(make_native(&choice.input, final_est.cost, final_est.rows, final_est.disabled_nodes, order, plan));
        }
    }
    Ok(())
}

/// Helper used by `create_grouping_paths` to price serial sorted/hashed grouping paths via PG 18.7
/// `cost_agg` / `cost_group`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cost_serial_grouping(
    st: &PlannerState,
    a: &LogicalAggregate,
    strategy: AggStrategy,
    num_group_cols: usize,
    groups: f64,
    work: f64,
    having: &[BoundExpr],
    input_disabled: u32,
    input_cost: Cost,
    input_rows: f64,
    input_width: f64,
) -> Result<super::costsize::UpperCost> {
    if a.aggrefs.is_empty() && strategy == AggStrategy::Sorted {
        cost_group(st, num_group_cols, groups, having, input_disabled, input_cost, input_rows)
    } else {
        let costs = agg_clause_costs(work);
        cost_agg(
            st,
            strategy,
            false,
            Some(&costs),
            num_group_cols,
            groups,
            a.aggrefs.len(),
            having,
            input_disabled,
            input_cost,
            input_rows,
            input_width,
        )
    }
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

fn asc_distinct_key(expr: BoundExpr) -> SortKeySpec {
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

// ---------------------------------------------------------------------------------------------
// Window (PG planner.c:4759, 4846)
// ---------------------------------------------------------------------------------------------

/// PG `create_window_paths` / `create_one_window_path` (src/backend/optimizer/plan/planner.c:4759).
///
/// Delegates to `window::window_paths` for exact WindowAggNode build closures and run conditions;
/// `costsize::cost_windowagg` and `costsize::get_windowclause_startup_tuples` mirror PG 18.7's
/// window cost formula.
pub(crate) fn create_window_paths(
    st: &mut PlannerState,
    lp: &LogicalPlan,
    w: &LogicalWindow,
    goal: Goal,
) -> Result<Rel> {
    crate::window::window_paths(st, lp, w, goal)
}

// ---------------------------------------------------------------------------------------------
// Limit (PG planner.c / pathnode.c create_limit_path)
// ---------------------------------------------------------------------------------------------

type LimitShown = (Option<BoundExpr>, Option<BoundExpr>, bool, Vec<SortKeySpec>);

/// PG `create_limit_path` (src/backend/optimizer/util/pathnode.c:4121).
///
/// Applies LIMIT/OFFSET costing over `input.paths` and, when a finite non-negative constant
/// `count` (with optional non-negative constant `offset`) is known and inputs/expressions are
/// parallel-safe, builds partial `Limit(count + offset)` -> `Gather` / `Gather Merge` -> final
/// `Limit(count, offset)` candidates over `input.partial`.
pub(crate) fn create_limit_path(
    st: &mut PlannerState,
    l: &LogicalLimit,
    goal: Goal,
) -> Result<Rel> {
    let every = |e: Option<&BoundExpr>, zero: bool| {
        e.is_none_or(|e| e.is_null_const() || (zero && matches!(e.as_const(), Some(Datum::Int8(0) | Datum::Int4(0)))))
    };
    let count = l.count.clone().map(|e| crate::simplify::simplify_expr(st, e)).transpose()?;
    let offset = l.offset.clone().map(|e| crate::simplify::simplify_expr(st, e)).transpose()?;
    if every(count.as_ref(), false) && every(offset.as_ref(), true) {
        return crate::upper::paths(st, &l.input, goal);
    }
    let share = Share::of_limit(count.as_ref(), offset.as_ref(), st.ctx.param_values.as_deref());
    let below = Goal {
        fraction: limit_part_below(&share, goal.fraction),
        kept: share.kept().filter(|_| !l.with_ties),
        ..Goal::default()
    };
    let input = crate::upper::paths(st, &l.input, below)?;
    let shown = Rc::new((l.count.clone(), l.offset.clone(), l.with_ties, l.ties_keys.clone()));
    let mut out = input.map(|path| {
        let (cost, rows) = share.limited(path.cost, path.rows);
        let shown = Rc::clone(&shown);
        let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: path.width as u32 };
        let made = path.above(st, cost, move |st, child| {
            let (count, offset, with_ties, ties_keys) = shown.as_ref();
            let count = count.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?;
            let offset = offset.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?;
            Ok(super::createplan::create_limit_plan(st, child, count, offset, *with_ties, ties_keys.clone(), est))
        });
        Ok(Path { rows, safe: false, workers: 0, ..made })
    })?;

    add_parallel_limit_paths(
        st,
        &input,
        ParallelLimitArgs {
            limit: l,
            goal: &goal,
            count: count.as_ref(),
            offset: offset.as_ref(),
            share: &share,
            shown: &shown,
        },
        &mut out,
    );

    Ok(out)
}

struct ParallelLimitArgs<'a> {
    limit: &'a LogicalLimit,
    goal: &'a Goal,
    count: Option<&'a BoundExpr>,
    offset: Option<&'a BoundExpr>,
    share: &'a Share,
    shown: &'a Rc<LimitShown>,
}

fn add_parallel_limit_paths(
    st: &PlannerState,
    input: &Rel,
    args: ParallelLimitArgs<'_>,
    out: &mut Rel,
) {
    let ParallelLimitArgs { limit: l, goal, count, offset, share, shown } = args;
    let const_nonneg_i64 = |e: &BoundExpr| -> Option<i64> {
        if e.volatility() == Volatility::Volatile {
            return None;
        }
        match e.as_const()? {
            Datum::Int8(n) if *n >= 0 => Some(*n),
            Datum::Int4(n) if *n >= 0 => Some(i64::from(*n)),
            _ => None,
        }
    };
    let partial_count = count.and_then(|c_expr| {
        let c = const_nonneg_i64(c_expr)?;
        let o = match offset {
            None => Some(0),
            Some(e) if e.is_null_const() => Some(0),
            Some(e) => const_nonneg_i64(e),
        }?;
        c.checked_add(o)
    });
    let exprs_parallel_safe = count.is_none_or(|e| parallel::is_parallel_safe(st, e))
        && offset.is_none_or(|e| parallel::is_parallel_safe(st, e));

    if !st.parallel_mode_ok
        || !input.consider_parallel
        || input.partial.is_empty()
        || l.with_ties
        || st.ctx.options.parallel.workers_per_gather == 0
        || !exprs_parallel_safe
    {
        return;
    }
    let Some(p_count) = partial_count else { return };
    let p_count_expr = BoundExpr::constant(Datum::Int8(p_count), TypeId::INT8);
    let p_share = Share::of_limit(Some(&p_count_expr), None, None);
    let required_order = limit_required_order(&l.input, goal);
    let input_rows = input.cheapest().map_or(f64::INFINITY, |c| c.rows.max(1.0));
    for path in &input.partial {
        if path.workers == 0 {
            continue;
        }
        let (p_cost, p_rows) = p_share.limited(path.cost, path.rows);
        let p_est = Estimate {
            startup_cost: p_cost.startup,
            total_cost: p_cost.total,
            rows: p_rows,
            width: path.width as u32,
        };
        let p_expr_clone = p_count_expr.clone();
        let partial_limit = path.above(st, p_cost, move |st, child| {
            Ok(super::createplan::create_limit_plan(
                st,
                child,
                Some(p_expr_clone.clone()),
                None,
                false,
                Vec::new(),
                p_est,
            ))
        });
        let partial_limit = Rc::new(Path { rows: p_rows, ..partial_limit });
        let gathered_rows = clamp_rows((p_rows * get_parallel_divisor(st, path.workers)).min(input_rows));
        let gather_path = if required_order.is_empty() {
            Some(make_gather_path(st, &partial_limit, gathered_rows, false))
        } else if !path.order.is_empty()
            && input.equal.presorted(&path.order, required_order) == required_order.len()
        {
            make_gather_merge_path(st, &partial_limit, gathered_rows, path.order.clone())
        } else {
            None
        };
        if let Some(g) = gather_path {
            let (final_cost, final_rows) = share.limited(g.cost, g.rows);
            let shown = Rc::clone(shown);
            let final_est = Estimate {
                startup_cost: final_cost.startup,
                total_cost: final_cost.total,
                rows: final_rows,
                width: g.width as u32,
            };
            let made = g.above(st, final_cost, move |st, child| {
                let (count, offset, with_ties, ties_keys) = shown.as_ref();
                let count = count.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?;
                let offset = offset.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?;
                Ok(super::createplan::create_limit_plan(
                    st,
                    child,
                    count,
                    offset,
                    *with_ties,
                    ties_keys.clone(),
                    final_est,
                ))
            });
            out.add(Path { rows: final_rows, safe: false, workers: 0, ..made });
        }
    }
}

/// Ordering required above a `LIMIT` input (from `goal` or a `Sort` beneath the `Limit`).
fn limit_required_order<'a>(plan: &'a LogicalPlan, goal: &'a Goal) -> &'a [SortKeySpec] {
    if !goal.order_by.is_empty() {
        return &goal.order_by;
    }
    if !goal.order.is_empty() {
        return &goal.order;
    }
    match &plan.node {
        LogicalNode::Sort(s) => &s.keys,
        LogicalNode::Project(p) => limit_required_order(&p.input, goal),
        LogicalNode::Limit(l) => limit_required_order(&l.input, goal),
        _ => &[],
    }
}

/// PG `preprocess_limit`: tuple fraction requested of the child below a `LIMIT`/`OFFSET`.
fn limit_part_below(share: &Share, fraction: f64) -> f64 {
    const GUESS: f64 = 0.1;
    let number = |n: Option<RowCount>| match n {
        None => Some(0.0),
        Some(RowCount::Known(n)) => Some(n),
        Some(RowCount::Unknown) => None,
    };
    let offset = number(share.offset);
    if share.limit.is_some() {
        let limit = number(share.limit).zip(offset).map_or(GUESS, |(count, offset)| count + offset);
        return match (fraction >= 1.0, limit >= 1.0) {
            _ if fraction <= 0.0 => limit,
            (true, true) | (false, false) => fraction.min(limit),
            (true, false) => fraction,
            (false, true) => limit,
        };
    }
    if fraction <= 0.0 || offset == Some(0.0) {
        return fraction;
    }
    let skipped = offset.unwrap_or(GUESS);
    match (fraction >= 1.0, skipped >= 1.0) {
        (true, true) => fraction + skipped,
        (true, false) => skipped,
        (false, true) => fraction,
        (false, false) => if fraction + skipped >= 1.0 { 0.0 } else { fraction + skipped },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalLockRows, LogicalScan, ScanSource};
    use crate::plan::OutCol;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{Aggref, FuncCallExpr, OpExpr, OpRef};
    use pgarbor_types::catalog_data::AggKind;
    use pgarbor_types::TypeId;

    fn ctx<'a>(env: &'a pgarbor_catalog::CatalogEnv, options: PlanOptions) -> PlanContext<'a> {
        PlanContext {
            env,
            param_types: Vec::new(),
            param_values: None,
            options,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        }
    }

    fn col(attnum: i16) -> BoundExpr {
        BoundExpr::column(0, 1, attnum, TypeId::INT4)
    }

    fn agg_expr(agg: u32, name: &str, args: Vec<BoundExpr>, distinct: bool, star: bool) -> BoundExpr {
        BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg,
                name: name.to_string(),
                args,
                direct_args: Vec::new(),
                kind: AggKind::Normal,
                distinct,
                filter: None,
                order_by: Vec::new(),
                star,
                variadic: false,
                levels_up: 0,
            })),
            TypeId::INT8,
        )
    }

    fn dummy_scan() -> LogicalPlan {
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::Values { rows: Vec::new() },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![col(1)],
            out: vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
            rels: vec![1],
            level: 0,
        }
    }

    #[test]
    fn make_sort_input_target_postpones_volatile_agg_wrapper() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let c = ctx(&env, PlanOptions::default());
        let st = PlannerState::new(&c);

        // Mirrors sqljson tail: SELECT i % 2, JSON_ARRAYAGG(i) || random()::text ORDER BY count(*).
        let group_col = col(1);
        let json_agg = agg_expr(2803, "json_agg_strict", vec![col(1)], false, false);
        let random_call = BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: 1598,
                name: "random".to_string(),
                args: Vec::new(),
                variadic: false,
                retset: false,
                volatility: Volatility::Volatile,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::FLOAT8,
        );
        let wrapped = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef {
                    op: 654,
                    proc: 1258,
                    name: "||".to_string(),
                    volatility: Volatility::Immutable,
                    strict: false,
                    collation: 0,
                },
                args: vec![json_agg.clone(), random_call],
            })),
            TypeId::TEXT,
        );
        let count_star = agg_expr(2803, "count", Vec::new(), false, true);

        let target = [group_col.clone(), wrapped, count_star.clone()];
        let sortgrouprefs = [true, false, true];
        let res = make_sort_input_target(&st, &target, &sortgrouprefs, false, false, 0.0);
        assert!(res.needs_post_sort_projection);
        assert!(!res.have_postponed_srfs);
        assert_eq!(res.exprs, vec![group_col, count_star, json_agg]);
        Ok(())
    }

    #[test]
    fn parallel_mode_ok_respects_workers_and_hazards() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 0;
        let c = ctx(&env, opts);
        let mut st = PlannerState::new(&c);
        init_parallel_mode_ok(&mut st, &dummy_scan());
        assert!(!st.parallel_mode_ok);

        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        let c = ctx(&env, opts);
        let mut st = PlannerState::new(&c);
        init_parallel_mode_ok(&mut st, &dummy_scan());
        assert!(st.parallel_mode_ok);

        let mut st = PlannerState::new(&c);
        let locked = LogicalPlan {
            node: LogicalNode::LockRows(Box::new(LogicalLockRows {
                input: dummy_scan(),
                tables: Vec::new(),
                barrier: false,
            })),
            ..dummy_scan()
        };
        init_parallel_mode_ok(&mut st, &locked);
        assert!(!st.parallel_mode_ok);
        Ok(())
    }

    #[test]
    fn can_partial_agg_and_degenerate_grouping_checks() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        let c = ctx(&env, opts);
        let mut st = PlannerState::new(&c);
        st.parallel_mode_ok = true;

        let ok_agg = LogicalAggregate {
            input: dummy_scan(),
            group_exprs: vec![col(1)],
            grouping_sets: None,
            aggrefs: vec![agg_expr(2803, "count", Vec::new(), false, true)],
            having: Vec::new(),
        };
        assert!(can_partial_agg(&st, &ok_agg));
        assert!(!is_degenerate_grouping(&ok_agg));

        let distinct_agg = LogicalAggregate {
            aggrefs: vec![agg_expr(2147, "count", vec![col(1)], true, false)],
            ..ok_agg.clone()
        };
        assert!(!can_partial_agg(&st, &distinct_agg));

        let degen = LogicalAggregate {
            input: dummy_scan(),
            group_exprs: Vec::new(),
            grouping_sets: None,
            aggrefs: Vec::new(),
            having: vec![BoundExpr::bool_const(true)],
        };
        assert!(!can_partial_agg(&st, &degen));
        assert!(is_degenerate_grouping(&degen));
        Ok(())
    }

    #[test]
    fn apply_target_to_rel_respects_parallel_safety() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        let c = ctx(&env, opts);
        let st = PlannerState::new(&c);

        let serial = Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 1000.0, 8.0, |_| {
            Err(pgarbor_common::PgError::internal("unused"))
        });
        let partial = Path {
            safe: true,
            workers: 2,
            ..Path::new(&st, Cost { startup: 0.0, total: 40.0 }, 400.0, 8.0, |_| {
                Err(pgarbor_common::PgError::internal("unused"))
            })
        };

        // Parallel-safe target projects partial paths and generates Gather.
        let mut rel = Rel::new(false, Rc::default());
        rel.consider_parallel = true;
        rel.add(serial.clone());
        rel.add_partial(partial.clone());
        apply_target_to_rel(&st, &mut rel, true, |p| Path {
            cost: Cost { startup: p.cost.startup, total: p.cost.total + 1.0 },
            ..p.clone()
        })?;
        assert!(!rel.partial.is_empty());
        assert!(rel.consider_parallel);
        assert!((rel.cheapest()?.cost.total - 41.0).abs() < 1e-9);

        // Non-parallel-safe target emits Gather BEFORE clearing partial paths.
        let mut rel = Rel::new(false, Rc::default());
        rel.consider_parallel = true;
        rel.add(serial);
        rel.add_partial(partial);
        apply_target_to_rel(&st, &mut rel, false, |p| Path {
            cost: Cost { startup: p.cost.startup, total: p.cost.total + 1.0 },
            ..p.clone()
        })?;
        assert!(rel.partial.is_empty());
        assert!(!rel.consider_parallel);
        assert!((rel.cheapest()?.cost.total - 41.0).abs() < 1e-9);
        Ok(())
    }

    #[test]
    fn gather_grouping_paths_emits_gather_merge_sort_for_partial_hashagg() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 10.0;
        opts.parallel.tuple_cost = 0.1;
        let c = ctx(&env, opts);
        let st = PlannerState::new(&c);

        let raw_input = Path {
            safe: true,
            workers: 2,
            ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |_| {
                Err(pgarbor_common::PgError::internal("unused"))
            })
        };
        let partial_est = Estimate { startup_cost: 120.0, total_cost: 120.5, rows: 15.0, width: 16 };
        let key = SortKeySpec { expr: col(1), descending: false, nulls_first: false, collation: 0, using_op: None };
        let choices = gather_grouping_paths(&st, vec![(raw_input, AggStrategy::Hashed, partial_est, 0, vec![key], false)]);
        assert_eq!(choices.len(), 2);
        assert!(!choices[0].is_merge);
        assert!(choices[1].is_merge);
        assert_eq!(choices[1].partial_strategy, AggStrategy::Hashed);
        assert_eq!(choices[1].merge_order.len(), 1);
        assert!(choices[1].gather_est.total_cost > choices[0].gather_est.total_cost);
        Ok(())
    }

    #[test]
    fn create_partial_distinct_paths_builds_parallel_and_respects_gates() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 10.0;
        opts.parallel.tuple_cost = 0.01;
        let c = ctx(&env, opts);
        let mut st = PlannerState::new(&c);
        st.parallel_mode_ok = true;

        let source = dummy_scan();
        let col1 = col(1);
        let key = asc_distinct_key(col1.clone());
        let partial = Path {
            safe: true,
            workers: 2,
            ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |st| {
                let mut n = st.new_node(
                    NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)),
                    vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
                );
                n.vars = vec![col(1)];
                Ok(n)
            })
        };
        let mut input = Rel::new(false, Rc::default());
        input.consider_parallel = true;
        input.add(Path { safe: false, workers: 0, cost: Cost { startup: 0.0, total: 500.0 }, rows: 10000.0, ..partial.clone() });
        input.add_partial(partial);

        // Plain DISTINCT produces parallel plans with Gather / Gather Merge -> Distinct.
        let built_rel = create_partial_distinct_paths(
            &st,
            &source,
            &input,
            PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: true, sorts: true },
        )?
            .expect("expected parallel distinct rel");
        assert!(!built_rel.paths.is_empty());
        let best = built_rel.cheapest()?;
        let node = best.build(&mut st)?;
        let NodeKind::Distinct(top) = &node.kind else { panic!("expected final Distinct, got {:?}", node.kind) };
        let below_top = match &top.input.kind {
            NodeKind::Sort(s) => &s.input.kind,
            other => other,
        };
        let NodeKind::Gather(g) = below_top else { panic!("expected Gather (or Sort -> Gather) below final Distinct, got {:?}", top.input.kind) };
        assert_eq!(g.workers, 2);
        let has_partial_distinct = match &g.input.kind {
            NodeKind::Distinct(_) => true,
            NodeKind::Sort(s) => matches!(s.input.kind, NodeKind::Distinct(_)),
            _ => false,
        };
        assert!(has_partial_distinct, "expected partial Distinct inside Gather, got {:?}", g.input.kind);

        // DISTINCT ON is rejected.
        assert!(create_partial_distinct_paths(
            &st,
            &source,
            &input,
            PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: true, hashes: true, sorts: true },
        )?.is_none());

        // Non-parallel-safe / volatile function (random(), OID 1598) is rejected.
        let volatile_expr = BoundExpr::new(
            ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                func: 1598,
                name: "random".into(),
                args: Vec::new(),
                variadic: false,
                retset: false,
                volatility: Volatility::Volatile,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::FLOAT8,
        );
        assert!(create_partial_distinct_paths(
            &st,
            &source,
            &input,
            PartialDistinctArgs { exprs: &[volatile_expr], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: true, sorts: true },
        )?.is_none());

        // enable_hashagg = false disables hashed partial distinct (only sorted remains).
        let mut opts_no_hash = c.options.clone();
        opts_no_hash.enable_hashagg = false;
        let c_no_hash = ctx(&env, opts_no_hash);
        let mut st_no_hash = PlannerState::new(&c_no_hash);
        st_no_hash.parallel_mode_ok = true;
        let sorted_only = create_partial_distinct_paths(
            &st_no_hash,
            &source,
            &input,
            PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: true, sorts: true },
        )?
            .expect("expected sorted parallel distinct rel");
        let node = sorted_only.cheapest()?.build(&mut st_no_hash)?;
        let NodeKind::Distinct(top) = &node.kind else { panic!("expected final Distinct") };
        assert_eq!(top.strategy, DistinctStrategy::Sorted);
        let NodeKind::Gather(g) = &top.input.kind else { panic!("expected Gather Merge") };
        assert!(!g.merge.is_empty());

        // C-P1-5: When path.order is non-empty and enable_gathermerge = false, unordered Gather
        // is also emitted so final Distinct can use hashing without a disabled Gather Merge.
        let mut opts_no_gm = c.options.clone();
        opts_no_gm.parallel.gathermerge = false;
        let c_no_gm = ctx(&env, opts_no_gm);
        let mut st_no_gm = PlannerState::new(&c_no_gm);
        st_no_gm.parallel_mode_ok = true;
        let mut ordered_input = Rel::new(false, Rc::default());
        ordered_input.consider_parallel = true;
        ordered_input.add(Path {
            safe: false,
            workers: 0,
            cost: Cost { startup: 0.0, total: 5000.0 },
            rows: 10000.0,
            order: vec![key.clone()],
            ..input.partial[0].as_ref().clone()
        });
        ordered_input.add_partial(Path {
            order: vec![key.clone()],
            ..input.partial[0].as_ref().clone()
        });
        let no_gm_rel = create_partial_distinct_paths(
            &st_no_gm,
            &source,
            &ordered_input,
            PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: false, sorts: true },
        )?
            .expect("expected parallel distinct rel with enable_gathermerge=off");
        let best_no_gm = no_gm_rel.cheapest()?;
        assert_eq!(best_no_gm.disabled, 0);
        let built_no_gm = best_no_gm.build(&mut st_no_gm)?;
        let NodeKind::Distinct(top_no_gm) = &built_no_gm.kind else { panic!("expected final Distinct") };
        let below_no_gm = match &top_no_gm.input.kind {
            NodeKind::Sort(s) => &s.input.kind,
            other => other,
        };
        let NodeKind::Gather(g_no_gm) = below_no_gm else { panic!("expected unordered Gather, got {:?}", top_no_gm.input.kind) };
        assert!(g_no_gm.merge.is_empty());
        assert!(matches!(&g_no_gm.input.kind, NodeKind::Distinct(d) if d.strategy == DistinctStrategy::Sorted));

        // C-P2-3: Constant-keyed DISTINCT (keys empty, exprs non-empty) produces parallel Limit 1
        // even when sorts == false.
        let const_expr = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
        let const_rel = create_partial_distinct_paths(
            &st,
            &source,
            &input,
            PartialDistinctArgs { exprs: &[const_expr], keys: &[], groups: 1.0, key_slots: &[0], collations: &[0], on: false, hashes: false, sorts: false },
        )?
            .expect("expected parallel constant-keyed distinct rel when sorts=false");
        let const_node = const_rel.cheapest()?.build(&mut st)?;
        let NodeKind::Limit(outer_lim) = &const_node.kind else { panic!("expected outer Limit 1, got {:?}", const_node.kind) };
        let NodeKind::Gather(const_g) = &outer_lim.input.kind else { panic!("expected Gather, got {:?}", outer_lim.input.kind) };
        assert!(matches!(const_g.input.kind, NodeKind::Limit(_)));
        Ok(())
    }

    #[test]
    fn create_ordered_paths_uses_unordered_gather_when_gathermerge_off() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 10.0;
        opts.parallel.tuple_cost = 0.01;
        opts.parallel.gathermerge = false;
        let c = ctx(&env, opts);
        let mut st = PlannerState::new(&c);
        st.parallel_mode_ok = true;

        let source = dummy_scan();
        let key = asc_distinct_key(col(1));
        let partial = Path {
            safe: true,
            workers: 2,
            ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |st| {
                let mut n = st.new_node(
                    NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)),
                    vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
                );
                n.vars = vec![col(1)];
                Ok(n)
            })
        };
        let mut input = Rel::new(false, Rc::default());
        input.consider_parallel = true;
        input.add(Path { safe: false, workers: 0, cost: Cost { startup: 0.0, total: 5000.0 }, rows: 10000.0, ..partial.clone() });
        input.add_partial(partial);

        let ordered = create_ordered_paths(&st, &source, &input, &[key], None)?;
        let best = ordered.cheapest()?;
        assert_eq!(best.disabled, 0);
        let node = best.build(&mut st)?;
        let NodeKind::Sort(s) = &node.kind else { panic!("expected Sort -> Gather, got {:?}", node.kind) };
        let NodeKind::Gather(g) = &s.input.kind else { panic!("expected unordered Gather under Sort, got {:?}", s.input.kind) };
        assert!(g.merge.is_empty());
        Ok(())
    }

    fn dummy_seq_scan_node(st: &mut PlannerState) -> PlanNode {
        st.new_node(
            NodeKind::SeqScan(crate::plan::SeqScan {
                table: crate::plan::TableRef {
                    oid: 1,
                    schema: "public".into(),
                    name: "t".into(),
                    alias: "t".into(),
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
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        )
    }

    #[test]
    fn driving_scans_descends_into_limit() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let c = ctx(&env, PlanOptions::default());
        let mut st = PlannerState::new(&c);
        let scan = dummy_seq_scan_node(&mut st);
        let limit = st.new_node(
            NodeKind::Limit(Box::new(LimitNode {
                input: scan,
                count: Some(BoundExpr::constant(Datum::Int8(5), TypeId::INT8)),
                offset: None,
                with_ties: false,
                ties_keys: Vec::new(),
            })),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        let mut scans = Vec::new();
        limit.driving_scans(&mut scans);
        assert_eq!(scans.len(), 1);
        assert!(matches!(scans[0].kind, NodeKind::SeqScan(_)));
        Ok(())
    }

    #[test]
    fn limit_required_order_respects_goal_and_sort_input() {
        let key = asc_distinct_key(col(1));
        let scan = dummy_scan();
        let goal_empty = Goal::default();
        assert!(limit_required_order(&scan, &goal_empty).is_empty());

        let goal_with_order_by = Goal { order_by: vec![key.clone()], ..Goal::default() };
        assert_eq!(limit_required_order(&scan, &goal_with_order_by).len(), 1);

        let sort_lp = LogicalPlan {
            node: LogicalNode::Sort(Box::new(crate::logical::LogicalSort { input: scan, keys: vec![key] })),
            vars: vec![col(1)],
            out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            rels: vec![1],
            level: 0,
        };
        assert_eq!(limit_required_order(&sort_lp, &goal_empty).len(), 1);
    }

    #[test]
    fn create_limit_path_parallel_candidate_and_gates() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 10.0;
        opts.parallel.tuple_cost = 0.01;
        let c = ctx(&env, opts);
        let mut st = PlannerState::new(&c);
        st.parallel_mode_ok = true;

        // Build a synthetic LogicalScan that triggers a partial path via build_parallel_limit_candidate.
        // We exercise the helper directly on a Rel with cheap parallel partial path vs expensive serial path.
        let count_expr = BoundExpr::constant(Datum::Int8(10), TypeId::INT8);
        let offset_expr = BoundExpr::constant(Datum::Int8(5), TypeId::INT8);
        let partial = Path {
            safe: true,
            workers: 2,
            ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |st| {
                let mut n = dummy_seq_scan_node(st);
                n.vars = vec![col(1)];
                Ok(n)
            })
        };
        let mut input = Rel::new(false, Rc::default());
        input.consider_parallel = true;
        input.add(Path { safe: false, workers: 0, cost: Cost { startup: 0.0, total: 50000.0 }, rows: 10000.0, ..partial.clone() });
        input.add_partial(partial);

        let limit = LogicalLimit {
            input: dummy_scan(),
            count: Some(count_expr.clone()),
            offset: Some(offset_expr.clone()),
            with_ties: false,
            ties_keys: Vec::new(),
        };
        let share = Share::of_limit(Some(&count_expr), Some(&offset_expr), None);
        let mut out = input.map(|path| {
            let (cost, rows) = share.limited(path.cost, path.rows);
            Ok(Path { rows, safe: false, workers: 0, ..path.above(&st, cost, |_, c| Ok(c)) })
        })?;
        add_parallel_limit_paths(
            &st,
            &input,
            ParallelLimitArgs {
                limit: &limit,
                goal: &Goal::default(),
                count: Some(&count_expr),
                offset: Some(&offset_expr),
                share: &share,
                shown: &Rc::new((limit.count.clone(), limit.offset.clone(), false, Vec::new())),
            },
            &mut out,
        );
        let best = out.cheapest()?;
        let node = best.build(&mut st)?;
        let NodeKind::Limit(outer) = &node.kind else { panic!("expected outer Limit, got {:?}", node.kind) };
        assert_eq!(outer.count.as_ref().and_then(BoundExpr::as_const), Some(&Datum::Int8(10)));
        assert_eq!(outer.offset.as_ref().and_then(BoundExpr::as_const), Some(&Datum::Int8(5)));
        let NodeKind::Gather(g) = &outer.input.kind else { panic!("expected Gather, got {:?}", outer.input.kind) };
        assert!(g.merge.is_empty());
        let NodeKind::Limit(inner) = &g.input.kind else { panic!("expected partial Limit, got {:?}", g.input.kind) };
        assert_eq!(inner.count.as_ref().and_then(BoundExpr::as_const), Some(&Datum::Int8(15)));
        assert!(inner.offset.is_none());
        let mut scans = Vec::new();
        g.input.driving_scans(&mut scans);
        assert_eq!(scans.len(), 1);
        assert!(matches!(scans[0].kind, NodeKind::SeqScan(_)));

        // WITH TIES disables parallel Limit.
        let mut ties_out = input.next();
        let ties_limit = LogicalLimit { with_ties: true, ..limit.clone() };
        add_parallel_limit_paths(
            &st,
            &input,
            ParallelLimitArgs {
                limit: &ties_limit,
                goal: &Goal::default(),
                count: Some(&count_expr),
                offset: Some(&offset_expr),
                share: &share,
                shown: &Rc::new((ties_limit.count.clone(), ties_limit.offset.clone(), true, Vec::new())),
            },
            &mut ties_out,
        );
        assert!(ties_out.paths.is_empty());

        // Non-constant offset disables parallel Limit.
        let volatile_offset = BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: 1598,
                name: "random".into(),
                args: Vec::new(),
                variadic: false,
                retset: false,
                volatility: Volatility::Volatile,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::INT8,
        );
        let mut vol_out = input.next();
        add_parallel_limit_paths(
            &st,
            &input,
            ParallelLimitArgs {
                limit: &limit,
                goal: &Goal::default(),
                count: Some(&count_expr),
                offset: Some(&volatile_offset),
                share: &share,
                shown: &Rc::new((limit.count.clone(), Some(volatile_offset.clone()), false, Vec::new())),
            },
            &mut vol_out,
        );
        assert!(vol_out.paths.is_empty());

        // Ordered partial path produces Gather Merge when ORDER BY is required.
        let key = asc_distinct_key(col(1));
        let mut ord_input = Rel::new(false, Rc::default());
        ord_input.consider_parallel = true;
        ord_input.add_partial(Path { order: vec![key.clone()], ..input.partial[0].as_ref().clone() });
        let mut ord_out = ord_input.next();
        add_parallel_limit_paths(
            &st,
            &ord_input,
            ParallelLimitArgs {
                limit: &limit,
                goal: &Goal { order_by: vec![key.clone()], ..Goal::default() },
                count: Some(&count_expr),
                offset: None,
                share: &Share::of_limit(Some(&count_expr), None, None),
                shown: &Rc::new((limit.count.clone(), None, false, Vec::new())),
            },
            &mut ord_out,
        );
        let ord_node = ord_out.cheapest()?.build(&mut st)?;
        let NodeKind::Limit(ord_outer) = &ord_node.kind else { panic!("expected outer Limit") };
        let NodeKind::Gather(ord_g) = &ord_outer.input.kind else { panic!("expected Gather Merge") };
        assert_eq!(ord_g.merge.len(), 1);
        Ok(())
    }
}
