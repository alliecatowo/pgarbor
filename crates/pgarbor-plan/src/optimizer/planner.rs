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

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use super::costsize::{gather_merge_cost, get_parallel_divisor};
pub(crate) use super::costsize::cost_windowagg;
use super::pathnodes::{PlannerInfo, RelId};
use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::logical::{LogicalLimit, LogicalNode, LogicalPlan, LogicalWindow};
use crate::parallel::{self, Hazard};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{Estimate, GatherNode, NodeKind, Prop, PropValue, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::wanted::{RowCount, Share};

#[path = "planner_agg.rs"]
mod planner_agg;
pub(crate) use planner_agg::{
    add_partial_grouping_paths, can_partial_agg, cost_serial_grouping,
    gather_grouping_paths, is_degenerate_grouping, PartialAggPlan,
};

#[path = "planner_distinct.rs"]
mod planner_distinct;
pub(crate) use planner_distinct::{
    create_distinct_paths, create_ordered_paths, create_partial_distinct_paths,
    PartialDistinctArgs,
};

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

/// PG `create_limit_path` (src/backend/optimizer/plan/planner.c:2141, pathnode.c:4121).
///
/// Mirrors PostgreSQL 18.7: wraps complete (non-partial) paths in `input.paths` (which already
/// include `Gather` / `Gather Merge` from below). Does NOT inject a partial `Limit` beneath
/// `Gather` / `Gather Merge` for SQL `LIMIT` clauses; constant-keyed `DISTINCT` partial
/// `Limit 1` lives in `create_partial_distinct_paths` (PG `planner.c:5189`).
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
    input.map(|path| {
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
    })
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
#[path = "planner_tests.rs"]
mod tests;
