//! The steps of a query level above its FROM clause as paths (PG `grouping_planner`): each step makes its own paths from every
//! path of the rows below it that could be of use, and [`Rel::add`] keeps the good ones. What wins is decided only where the
//! rows leave the query ([`crate::planner::plan_goal`]).
//!
//! | step | here | PG |
//! |---|---|---|
//! | an order | [`in_order`], [`ordered`] | `make_ordered_path`, `create_ordered_paths` |
//! | groups | [`crate::agg::aggregate_paths`] | `add_paths_to_grouping_rel` |
//! | window functions | [`crate::window::window_paths`] | `create_one_window_path` |
//! | `DISTINCT` | [`crate::sort_limit::distinct_paths`] | `create_final_distinct_paths` |
//! | `UNION` and the like | [`crate::setop::setop_paths`] | `generate_union_paths`, `generate_nonunion_paths` |
//! | `LIMIT` | [`crate::sort_limit::limit_paths`] | `create_limit_path` |
//!
//! The [`Goal`] goes down with the recursion and says what the step above could use, the [`Rel`] comes back.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::BoundExpr;

use crate::context::PlannerState;
use crate::cost;
use crate::logical::{LogicalNode, LogicalPlan, ScanSource};
use crate::paths::{sort, Goal, Path, Rel};
use crate::plan::SortKeySpec;
use crate::planner::{self, at_level};
use crate::scan_cost::Cost;
use crate::wanted::Equal;

/// The ways to get the rows of `lp`, for steps above it that could use what `goal` says.
pub(crate) fn paths(st: &mut PlannerState, lp: &LogicalPlan, goal: Goal) -> Result<Rel> {
    pgarbor_common::stack::check()?;
    crate::optimizer::planner::init_parallel_mode_ok(st, lp);
    at_level(st, lp.level, |st| match &lp.node {
        LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_) => rows(st, lp, goal),
        LogicalNode::Project(p) => {
            let first_rows = goal.first_rows();
            let below = if p.has_srf { Goal { kept: None, ..goal } } else { goal };
            let input = paths(st, &p.input, below)?;
            // Project partial paths and generate gather paths when the target is parallel-safe.
            let target_safe = !p.has_srf
                && !p.exprs.iter().any(crate::subplan::has_sublink)
                && p.exprs.iter().all(|e| crate::parallel::is_parallel_safe(st, e));
            let partial = if target_safe && input.consider_parallel { input.partial.clone() } else { Vec::new() };
            let mut out = planner::project_paths(st, lp, p, input)?;
            let sort_key_count = match &p.input.node {
                LogicalNode::Sort(s) => Some(s.keys.len()),
                _ => None,
            };
            if !partial.is_empty() {
                let mut partial_rel = Rel::new(first_rows, Rc::clone(&out.equal));
                partial_rel.consider_parallel = true;
                for path in partial {
                    partial_rel.add(Path::clone(&path));
                }
                let projected = planner::project_paths(st, lp, p, partial_rel)?;
                let mut kept_any = false;
                for path in projected.paths {
                    if sort_key_count.is_some_and(|need| path.order.len() < need) {
                        continue;
                    }
                    out.add_partial(Path::clone(&path));
                    kept_any = true;
                }
                if kept_any {
                    out.consider_parallel = true;
                    crate::optimizer::planner::generate_gather_paths_for_rel(st, &mut out, false);
                }
            }
            Ok(out)
        }
        LogicalNode::Aggregate(a) => crate::agg::aggregate_paths(st, lp, a, goal),
        LogicalNode::Window(w) => crate::optimizer::planner::create_window_paths(st, lp, w, goal),
        LogicalNode::Sort(s) => {
            st.orders_rows = true;
            let kept = goal.kept;
            let below = Goal { order_by: s.keys.clone(), ..goal.ordered(s.keys.clone(), false) };
            // Rows that are only sorted need no more of the input sorted than of the result.
            let below = Goal { kept, ..below };
            let input = paths(st, &s.input, below)?;
            crate::optimizer::planner::create_ordered_paths(st, &s.input, &input, &s.keys, kept)
        }
        LogicalNode::Limit(l) => crate::optimizer::planner::create_limit_path(st, l, goal),
        LogicalNode::Distinct(d) => crate::optimizer::planner::create_distinct_paths(st, d, goal),
        LogicalNode::SetOp(s) => crate::setop::setop_paths(st, s, goal),
        LogicalNode::LockRows(l) => {
            // A row that is skipped does not count for a `LIMIT` above, so the input may not stop at its count.
            let input = paths(st, &l.input, Goal { kept: None, ..goal })?;
            input.map(|path| {
                let l = l.clone();
                let cost = Cost { total: path.cost.total + cost::CPU_TUPLE_COST * path.rows, ..path.cost };
                let made = path.above(st, cost, move |st, input| planner::lock_rows_node(st, &l.tables, input));
                // The locks may find newer versions of the rows, with other values.
                Ok(Path { order: Vec::new(), ..made })
            })
        }
        LogicalNode::BindCtes(b) => {
            let node = crate::cte::plan_bind_ctes(st, b, goal)?;
            Ok(Rel::of_node(st, node, Rc::new(Equal::in_rows_of(lp))))
        }
    })
}

/// The rows of the FROM clause.
fn rows(st: &mut PlannerState, lp: &LogicalPlan, goal: Goal) -> Result<Rel> {
    let equal = Rc::new(Equal::in_rows_of(lp));
    // A way to read the table is chosen already.
    if st.wanted.is_none() {
        if let Some(rel) = crate::partitionwise::paths(st, lp, &goal)? {
            return Ok(rel);
        }
        let looked_up = goal.loops.is_some() && matches!(lp.node, LogicalNode::Scan(_));
        if let Some(rel) = if looked_up { None } else { crate::optimizer::paths(st, lp, &goal, &equal)? } {
            return Ok(rel);
        }
        if let Some(lp) = crate::placeholder::in_projections(st, lp)? {
            return paths(st, &lp, goal);
        }
        if let LogicalNode::Scan(scan) = &lp.node {
            match &scan.source {
                ScanSource::Subquery(child) => return planner::subquery_paths(st, lp, scan, child, &goal, equal),
                ScanSource::Table { table, is_virtual: false } if st.is_inherit_scan(lp.level, scan.rt_index) => {
                    return crate::inherit::scan_paths(st, lp, scan, table, &goal, equal);
                }
                _ => {}
            }
        }
        if let LogicalNode::Filter(f) = &lp.node {
            if !planner::is_const_false(&f.quals) {
                let input = paths(st, &f.input, Goal { kept: None, ..goal })?;
                return planner::filter_paths(st, f, input);
            }
        }
    }
    if goal.loops.is_some() && matches!(lp.node, LogicalNode::Scan(_)) {
        st.wanted.get_or_insert_default().loops = goal.loops;
    }
    let node = planner::plan_rows(st, lp, goal.fraction)?;
    Ok(Rel::of_node(st, node, equal))
}

/// `path`, one of the ways `input` to get the rows of `lp`, with its rows in the order `keys`, which say nothing twice (PG
/// `make_ordered_path`). `None` if sorting it is not worth a try: only the cheapest path is sorted that has no part of the
/// order.
pub(crate) fn in_order(st: &PlannerState, lp: &LogicalPlan, input: &Rel, path: &Rc<Path>, keys: &[SortKeySpec], kept: Option<f64>) -> Result<Option<Path>> {
    let given = input.equal.presorted(&path.order, keys);
    if given == keys.len() {
        return Ok(Some(Path::clone(path)));
    }
    let given = if st.ctx.options.enable_incremental_sort { given } else { 0 };
    if given == 0 && !Rc::ptr_eq(path, input.cheapest()?) {
        return Ok(None);
    }
    sort_path(st, lp, path, keys, given, kept).map(Some)
}

/// `path` over the rows of `lp` with a sort by `keys`, of which it has the first `given`.
pub(crate) fn sort_path(st: &PlannerState, lp: &LogicalPlan, path: &Path, keys: &[SortKeySpec], given: usize, kept: Option<f64>) -> Result<Path> {
    let mut groups = 1.0;
    if given > 0 {
        let exprs: Vec<BoundExpr> = keys[..given].iter().map(|k| k.expr.clone()).collect();
        groups = crate::join_size::groups(st, lp, &exprs, path.rows)?.0;
    }
    Ok(sort(st, path, keys.to_vec(), given, groups, kept))
}

/// The rows of `lp` in the order `keys`.
pub(crate) fn ordered(st: &PlannerState, lp: &LogicalPlan, input: &Rel, keys: &[SortKeySpec], kept: Option<f64>) -> Result<Rel> {
    let keys = input.equal.needed(keys);
    let mut out = input.next();
    for path in &input.paths {
        if let Some(sorted) = in_order(st, lp, input, path, &keys, kept)? {
            out.add(sorted);
        }
    }
    Ok(out)
}

/// `keys`, which put equal rows together in any sequence, in the sequence in which `have` begins with some of them, and how
/// many that are (PG `group_keys_reorder_by_pathkeys`, `get_useful_pathkeys_for_distinct`). `None` if that is no other one.
pub(crate) fn resequenced(equal: &Equal, have: &[SortKeySpec], keys: &[SortKeySpec]) -> Option<(Vec<SortKeySpec>, usize)> {
    let mut out: Vec<SortKeySpec> = Vec::with_capacity(keys.len());
    for h in have {
        match keys.iter().find(|k| equal.presorted(std::slice::from_ref(h), std::slice::from_ref(k)) == 1) {
            Some(k) if !out.contains(k) => out.push(k.clone()),
            _ => break,
        }
    }
    let matched = out.len();
    if matched == 0 {
        return None;
    }
    for k in keys {
        if !out.contains(k) {
            out.push(k.clone());
        }
    }
    (out != keys).then_some((out, matched))
}
