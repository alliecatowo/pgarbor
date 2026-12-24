//! Window function planning (PLN-08). PG references: `optimizer/plan/planner.c`
//! (`create_window_paths`, `select_active_windows`, `make_pathkeys_for_window`),
//! `plan/createplan.c` (`create_windowagg_plan`), `nodeWindowAgg.c` for semantics.
//!
//! ## Logical build (`build_windows`)
//! For each `WindowDef` in `sel.windows` (in index order) that has at least one `WindowFunc`
//! referencing it (`WindowFunc::window == index`) in the target list / ORDER BY expressions, stack a
//! [`LogicalWindow`] over the input: `partition_by`, `order_by` (from `WindowDef`), frame, name
//! (`WindowDef::name` or `w{index+1}`), `funcs` = the distinct `WindowFunc` expressions for that window.
//! Stacking order: windows with the same sort requirement adjacent; windows whose
//! (partition, order) is a prefix of another's come first (PG `select_active_windows` ordering) so a
//! single Sort can serve several windows.
//! Output `vars = input.vars ++ funcs`.
//!
//! ## Physical (`window_paths`)
//! * Required input order = `partition_by` (asc, nulls last) then `order_by`. If the child's `ordering`
//!   already satisfies it (prefix match incl. direction), no Sort; otherwise add `Sort`.
//! * Produce `WindowAggNode { partition_by, order_by, frame, window_name, funcs: WindowCall.. }`
//!   (`WindowFunc` -> `WindowCall`: copy name/args/filter/ignore_nulls/is_agg/star, `result_type`).
//! * `frame_is_default` frames are passed as the PG default (RANGE UNBOUNDED PRECEDING..CURRENT ROW with
//!   ORDER BY, ROWS whole partition otherwise); the executor derives behavior from `FrameSpec`.
//! * `ordering` of the node = its input order.
use pgarbor_catalog::{index_am, CatalogEnv};
use pgarbor_common::{PgError, Result, SqlState};
use std::rc::Rc;

use std::cmp::Reverse;
use pgarbor_sql::binder::rule_walk::walk_expr;
use pgarbor_sql::ir::{
    BoundExpr, BoundSelect, DistinctSpec, ExprKind, FrameBound, FrameExclusion, FrameUnits, OpExpr, OpRef, SortExpr, SortKey,
    WindowDef, WindowFunc,
};
use pgarbor_sql::predicate::strip_relabel;
use crate::wanted::Equal;
use pgarbor_types::Datum;

use crate::context::PlannerState;
use crate::subplan;
use crate::plan::JoinType;
use crate::logical::{LogicalNode, LogicalPlan, LogicalProject, LogicalWindow};
use crate::build::append_columns;
use crate::plan::{FrameSpec, NodeKind, OutCol, PlanNode, SortKeySpec, WindowAggNode, WindowCall};
use crate::cost::{CPU_OPERATOR_COST, CPU_TUPLE_COST};
use crate::paths::{Goal, Path, Rel};
use crate::scan_cost::Cost;

/// Sort key of a PARTITION BY expression: ascending, NULLS LAST (PG's partition clause defaults).
fn partition_key(expr: &BoundExpr) -> SortKeySpec {
    SortKeySpec { expr: expr.clone(), descending: false, nulls_first: false, collation: 0, using_op: None }
}

/// Executable sort key of a window ORDER BY item.
fn sort_expr_key(s: &SortExpr) -> SortKeySpec {
    SortKeySpec {
        expr: s.expr.clone(),
        descending: s.descending,
        nulls_first: s.nulls_first,
        collation: 0,
        using_op: s.using_op.clone(),
    }
}

/// ORDER BY keys of a window definition as sort keys.
fn order_keys(def: &WindowDef) -> Vec<SortKeySpec> {
    def.order_by.iter().map(sort_expr_key).collect()
}

/// Required input ordering of a window: the partition keys (ascending, NULLS LAST) followed by the
/// ORDER BY keys, without those the keys before them or a constant already order. The second value is
/// the `PARTITION BY` that is left, which PG shortens the same way (`make_pathkeys_for_window`).
fn required_keys(partition_by: &[BoundExpr], order_by: &[SortKeySpec], equal: &Equal) -> (Vec<SortKeySpec>, Vec<BoundExpr>) {
    let mut keys: Vec<SortKeySpec> = Vec::new();
    for p in partition_by {
        if !equal.redundant(p, &keys) {
            // PG `transformGroupClause`: a partition key also named by `ORDER BY` sorts as it does there.
            let ordered = order_by.iter().find(|k| strip_relabel(&k.expr) == strip_relabel(p));
            keys.push(ordered.cloned().unwrap_or_else(|| partition_key(p)));
        }
    }
    let partition = keys.iter().map(|k| k.expr.clone()).collect();
    for k in order_by {
        if !equal.redundant(&k.expr, &keys) {
            keys.push(k.clone());
        }
    }
    (keys, partition)
}

/// Two window definitions denote the same window clause (PG `findWindowClause`): equal partitioning,
/// ordering and frame; names must agree when both are given.
fn same_window(a: &WindowDef, b: &WindowDef) -> bool {
    let names_ok = match (&a.name, &b.name) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    };
    names_ok
        && a.partition_by == b.partition_by
        && a.order_by == b.order_by
        && a.units == b.units
        && a.start == b.start
        && a.end == b.end
        && a.exclusion == b.exclusion
        && a.frame_is_default == b.frame_is_default
        && a.between == b.between
}

/// `row_number`, `rank`, `dense_rank`, `percent_rank`, `cume_dist` and `ntile`: the frame makes no difference to
/// them.
fn ignores_frame(f: &BoundExpr) -> bool {
    matches!(&f.kind, ExprKind::WindowFunc(w) if matches!(w.func, 3100..=3105))
}

/// The definition with the cheapest frame that gives `funcs` the same results (PG
/// `optimize_window_clauses`), if it is another one.
fn with_cheapest_frame(def: &WindowDef, funcs: &[BoundExpr]) -> Option<WindowDef> {
    let cheapest = WindowDef {
        units: FrameUnits::Rows,
        start: FrameBound::UnboundedPreceding,
        end: FrameBound::CurrentRow,
        exclusion: FrameExclusion::NoOthers,
        frame_is_default: false,
        between: false,
        ..def.clone()
    };
    (funcs.iter().all(ignores_frame) && cheapest != *def).then_some(cheapest)
}

/// Frame of a window definition. A frame that was not written gets the PG default explicitly:
/// `RANGE UNBOUNDED PRECEDING AND CURRENT ROW` with ORDER BY, the whole partition otherwise.
fn frame_of(def: &WindowDef) -> (FrameUnits, FrameBound, FrameBound, FrameExclusion) {
    if !def.frame_is_default {
        return (def.units, def.start.clone(), def.end.clone(), def.exclusion);
    }
    if def.order_by.is_empty() {
        (FrameUnits::Rows, FrameBound::UnboundedPreceding, FrameBound::UnboundedFollowing, FrameExclusion::NoOthers)
    } else {
        (FrameUnits::Range, FrameBound::UnboundedPreceding, FrameBound::CurrentRow, FrameExclusion::NoOthers)
    }
}

/// The `WindowFunc` inside a window-function expression.
fn as_window_func(e: &BoundExpr) -> Result<&WindowFunc> {
    match &e.kind {
        ExprKind::WindowFunc(wf) => Ok(&**wf),
        _ => Err(PgError::internal("window planning: expression is not a window function call")),
    }
}

/// Error for `DISTINCT` inside a window function (PG parse_func.c).
fn distinct_error() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "DISTINCT is not implemented for window functions")
}

/// WindowFunc -> executable call descriptor.
fn window_call(f: &BoundExpr) -> Result<WindowCall> {
    let wf = as_window_func(f)?;
    if wf.distinct {
        return Err(distinct_error());
    }
    Ok(WindowCall {
        func: wf.func,
        name: wf.name.clone(),
        args: wf.args.clone(),
        is_agg: wf.is_agg,
        star: wf.star,
        filter: wf.filter.as_deref().cloned(),
        ignore_nulls: wf.ignore_nulls,
        result_type: f.ty,
        arg_types: wf.args.iter().map(|a| a.ty).collect(),
    })
}

/// Collect every `WindowFunc` node of an expression tree (sub-queries are opaque).
fn collect_window_calls<'a>(e: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    e.walk(&mut |x| {
        if matches!(x.kind, ExprKind::WindowFunc(_)) {
            out.push(x);
        }
        true
    });
}

/// A window clause that is referenced by at least one window function.
struct Active {
    def: WindowDef,
    name: Option<String>,
    funcs: Vec<BoundExpr>,
}

/// The sort and grouping expressions of a query in the order PG numbers them (`assignSortGroupRef`):
/// those of `ORDER BY`, `GROUP BY` and `DISTINCT`, then each window's `ORDER BY` and `PARTITION BY`.
fn sort_group_refs<'a>(sel: &'a BoundSelect, order_by: &[SortKey]) -> Vec<&'a BoundExpr> {
    let target = |i: usize| sel.target_list.get(i).map(|t| &t.expr);
    let mut refs: Vec<&BoundExpr> = order_by.iter().filter_map(|k| target(k.target_idx)).collect();
    refs.extend(sel.group_by.exprs.iter().filter_map(|&i| target(i)));
    match &sel.distinct {
        DistinctSpec::None => {}
        DistinctSpec::All => refs.extend(sel.target_list.iter().filter(|t| !t.junk).map(|t| &t.expr)),
        DistinctSpec::On(on) => refs.extend(on.iter().filter_map(|&i| target(i))),
    }
    for def in &sel.windows {
        refs.extend(def.order_by.iter().map(|k| &k.expr));
        refs.extend(def.partition_by.iter());
    }
    let mut seen: Vec<&BoundExpr> = Vec::new();
    for r in refs {
        if !seen.contains(&r) {
            seen.push(r);
        }
    }
    seen
}

/// Stack windows over `input` (module docs).
pub fn build_windows(
    st: &mut PlannerState,
    input: LogicalPlan,
    sel: &BoundSelect,
    order_by: &[SortKey],
) -> Result<LogicalPlan> {
    // 1. Window function calls of the target list, grouped by the window definition they use.
    let mut calls: Vec<&BoundExpr> = Vec::new();
    for te in &sel.target_list {
        collect_window_calls(&te.expr, &mut calls);
    }
    let mut per_window: Vec<Vec<BoundExpr>> = vec![Vec::new(); sel.windows.len()];
    for call in calls {
        let wf = as_window_func(call)?;
        if wf.distinct {
            return Err(distinct_error());
        }
        let Some(slot) = per_window.get_mut(wf.window) else {
            return Err(PgError::internal("window function refers to an unknown window definition"));
        };
        if !slot.contains(call) {
            slot.push(call.clone());
        }
    }

    // 2. Active windows; identical window clauses share one entry (one WindowAgg).
    let mut active = Vec::new();
    for (def, funcs) in sel.windows.iter().zip(per_window) {
        if funcs.is_empty() {
            continue;
        }
        let cheaper = with_cheapest_frame(def, &funcs);
        // Windows that only now have the same frame become one whatever their names are.
        let pos = active.iter().position(|a: &Active| match &cheaper {
            Some(d) => same_window(&a.def, &WindowDef { name: a.def.name.clone(), ..d.clone() }),
            None => same_window(&a.def, def),
        });
        let def = cheaper.unwrap_or_else(|| def.clone());
        match pos {
            Some(i) => {
                let a = &mut active[i];
                if a.name.is_none() {
                    a.name = def.name.clone();
                }
                for f in funcs {
                    if !a.funcs.contains(&f) {
                        a.funcs.push(f);
                    }
                }
            }
            None => active.push(Active { name: def.name.clone(), def, funcs }),
        }
    }

    // 3. Order (PG `select_active_windows`, `common_prefix_cmp`): by the sort keys, so that windows with
    // a common prefix are neighbors and the longer one, below, sorts for both.
    let refs = sort_group_refs(sel, order_by);
    active.sort_by_cached_key(|a| {
        let mut keys: Vec<(usize, bool, bool)> = Vec::new();
        let partition = a.def.partition_by.iter().map(partition_key);
        for k in partition.chain(order_keys(&a.def)) {
            let place = refs.iter().position(|r| **r == k.expr).unwrap_or(refs.len());
            let key = (place, k.descending, k.nulls_first);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        // Greater keys come first, and a list before its prefix.
        let mut ranked: Vec<_> = keys.into_iter().map(|k| (0u8, Reverse(k))).collect();
        ranked.push((1, Reverse((0, false, false))));
        ranked
    });
    let ordered = active;

    // 4. Names (PG name_active_windows): explicit names kept; the others get `w<n>`, skipping names
    // already in use among the active windows.
    let mut used: Vec<String> = ordered.iter().filter_map(|a| a.name.clone()).collect();
    let mut names: Vec<String> = Vec::with_capacity(ordered.len());
    let mut next_n: usize = 1;
    for a in &ordered {
        if let Some(n) = &a.name {
            names.push(n.clone());
            continue;
        }
        let name = loop {
            let cand = format!("w{next_n}");
            next_n += 1;
            if !used.contains(&cand) {
                break cand;
            }
        };
        used.push(name.clone());
        names.push(name);
    }

    // 5. Stack the LogicalWindow nodes over the input, innermost first. A computed key is evaluated once
    // per row, below every sort (PG `make_window_input_target`).
    let keys = ordered.iter().flat_map(|a| a.def.partition_by.iter().chain(a.def.order_by.iter().map(|k| &k.expr)));
    let mut computed: Vec<BoundExpr> = Vec::new();
    for key in keys {
        let plain = matches!(key.kind, ExprKind::Column(_) | ExprKind::Const(_) | ExprKind::Param(_));
        if !plain && !input.vars.contains(key) && !computed.contains(key) {
            computed.push(key.clone());
        }
    }
    let input = append_columns(input, computed);
    let mut plan = if st.ctx.options.verbose && !ordered.is_empty() { window_input(input, sel) } else { input };
    let count = ordered.len();
    for (at, (a, name)) in ordered.into_iter().zip(names).enumerate() {
        let mut out = plan.out.clone();
        let mut vars = plan.vars.clone();
        for f in &a.funcs {
            let wf = as_window_func(f)?;
            out.push(OutCol { name: wf.name.clone(), ty: f.ty });
            vars.push(f.clone());
        }
        let (units, start, end, exclusion) = frame_of(&a.def);
        let rels = plan.rels.clone();
        let level = plan.level;
        let lw = LogicalWindow {
            input: plan,
            name,
            partition_by: a.def.partition_by.clone(),
            order_by: order_keys(&a.def),
            units,
            start,
            end,
            exclusion,
            frame_is_default: a.def.frame_is_default,
            between: a.def.between,
            funcs: a.funcs,
            run_condition: Vec::new(),
            top: at + 1 == count,
        };
        plan = LogicalPlan { node: LogicalNode::Window(Box::new(lw)), vars, out, rels, level };
    }
    Ok(plan)
}

/// `input` with its columns in the order of PG `make_window_input_target`, which `EXPLAIN VERBOSE` shows: the
/// `PARTITION BY` and `ORDER BY` columns as the target list has them, then the other columns the targets read.
fn window_input(input: LogicalPlan, sel: &BoundSelect) -> LogicalPlan {
    let keys: Vec<&BoundExpr> = sel
        .windows
        .iter()
        .flat_map(|def| def.partition_by.iter().chain(def.order_by.iter().map(|s| &s.expr)))
        .collect();
    let targets = || sel.target_list.iter().map(|t| &t.expr);
    let mut wanted: Vec<BoundExpr> = targets().filter(|t| keys.contains(t)).cloned().collect();
    wanted.extend(keys.iter().map(|k| (*k).clone()));
    for target in targets() {
        target.walk(&mut |e| {
            wanted.push(e.clone());
            true
        });
    }
    let mut order: Vec<usize> = (0..input.vars.len()).collect();
    order.sort_by_key(|&i| input.vars.get(i).and_then(|v| wanted.iter().position(|w| w == v)).unwrap_or(usize::MAX));
    if order.iter().enumerate().all(|(at, &i)| at == i) || input.out.len() != input.vars.len() {
        return input;
    }
    let exprs: Vec<BoundExpr> = order.iter().filter_map(|&i| input.vars.get(i).cloned()).collect();
    let out = order.iter().filter_map(|&i| input.out.get(i).cloned()).collect();
    let (rels, level) = (input.rels.clone(), input.level);
    let project = LogicalProject { n_visible: exprs.len(), has_srf: false, exprs: exprs.clone(), input };
    LogicalPlan { node: LogicalNode::Project(Box::new(project)), vars: exprs, out, rels, level }
}

/// Whether the results of `f` can only rise, or only fall, along a partition of `w` (the support
/// functions PG asks with `SupportRequestWFuncMonotonic`): `(rises, falls)`.
fn monotonic(w: &LogicalWindow, f: &WindowFunc) -> (bool, bool) {
    const COUNT_ROWS: u32 = 2803;
    const COUNT_VALUES: u32 = 2147;
    match f.func {
        3100..=3105 if !f.is_agg => (true, false),
        COUNT_ROWS | COUNT_VALUES if f.is_agg => {
            let excludes = w.exclusion != FrameExclusion::NoOthers;
            if excludes && (w.exclusion != FrameExclusion::CurrentRow || f.func != COUNT_ROWS || f.filter.is_some()) {
                (false, false)
            } else if w.order_by.is_empty() && matches!(w.units, FrameUnits::Range) {
                (true, true)
            } else {
                (matches!(w.start, FrameBound::UnboundedPreceding), matches!(w.end, FrameBound::UnboundedFollowing))
            }
        }
        _ => (false, false),
    }
}

/// The run condition that the condition `q` of the query around gives a window below `input`, and whether
/// `q` still has to be checked there (PG `find_window_run_conditions`). `q` reads the columns `exprs` of
/// the sub-select, which is range table entry `rt_index`.
pub(crate) fn run_condition(
    env: &CatalogEnv,
    pulled: &[BoundExpr],
    input: &LogicalPlan,
    exprs: &[BoundExpr],
    rt_index: u32,
    q: &BoundExpr,
) -> Option<(BoundExpr, bool)> {
    const LESS: i16 = 1;
    const LESS_EQUAL: i16 = 2;
    const EQUAL: i16 = 3;
    const GREATER_EQUAL: i16 = 4;
    const GREATER: i16 = 5;
    let ExprKind::Op(o) = &q.kind else { return None };
    let [left, right] = o.args.as_slice() else { return None };
    if !o.op.strict {
        return None;
    }
    let strategy = index_am::btree_strategy(o.op.op)?;
    let own = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt_index);
    [(left, right, true), (right, left, false)].into_iter().find_map(|(column, other, func_left)| {
        let ExprKind::Column(c) = &column.kind else { return None };
        if !own(column) || other.any(&mut |e| own(e) || matches!(e.kind, ExprKind::WindowFunc(_) | ExprKind::Aggref(_))) {
            return None;
        }
        let value = exprs.get(usize::try_from(c.attnum).ok()?.checked_sub(1)?)?;
        let ExprKind::WindowFunc(f) = &value.kind else { return None };
        // PG `check_output_expressions` and `find_window_run_conditions`.
        if crate::cte::expr_volatile(value) || own_sublink(value, pulled) || correlated_sublink(other) {
            return None;
        }
        let mut node = input;
        let window = loop {
            let LogicalNode::Window(w) = &node.node else { return None };
            if w.funcs.contains(value) {
                break w;
            }
            node = &w.input;
        };
        let (rises, falls) = monotonic(window, f);
        if !rises && !falls {
            return None;
        }
        let mut op = o.op.clone();
        let keep = match strategy {
            LESS | LESS_EQUAL if (func_left && rises) || (!func_left && falls) => false,
            GREATER | GREATER_EQUAL if (func_left && falls) || (!func_left && rises) => false,
            EQUAL if rises && falls => false,
            // Equality ends once the function has passed the value.
            EQUAL => {
                let wanted = if rises == func_left { LESS_EQUAL } else { GREATER_EQUAL };
                let sibling = env.operator_info(index_am::btree_sibling(o.op.op, wanted)?)?;
                op = OpRef { op: index_am::btree_sibling(o.op.op, wanted)?, proc: sibling.proc, name: sibling.name, ..op };
                true
            }
            _ => return None,
        };
        let args = if func_left { vec![value.clone(), other.clone()] } else { vec![other.clone(), value.clone()] };
        let kind = ExprKind::Op(Box::new(OpExpr { op, args }));
        Some((BoundExpr { kind, ty: q.ty, collation: q.collation }, keep))
    })
}

/// Whether `value` has a sub-select written in it, not one that came with a pulled-up column (see `pulled_sublinks`).
fn own_sublink(value: &BoundExpr, pulled: &[BoundExpr]) -> bool {
    value.any(&mut |e| match &e.kind {
        ExprKind::SubLink(_) => !pulled.contains(e),
        ExprKind::SubPlan(_) => true,
        _ => false,
    })
}

/// Whether a sub-select of `e` reads a column from outside itself (PG would make it a `SubPlan`, which
/// keeps a condition from being pushed down).
fn correlated_sublink(e: &BoundExpr) -> bool {
    let mut found = false;
    let walked = walk_expr(&mut e.clone(), 0, &mut |x, depth| {
        found |= depth > 0 && matches!(&x.kind, ExprKind::Column(c) if c.levels_up >= depth);
        Ok(false)
    });
    found || walked.is_err()
}

/// Give `condition` to the window of the sub-select `plan` whose function it compares.
pub(crate) fn attach_run_condition(plan: &mut LogicalPlan, condition: BoundExpr) {
    match &mut plan.node {
        LogicalNode::Sort(sort) => attach_run_condition(&mut sort.input, condition),
        LogicalNode::Distinct(distinct) => attach_run_condition(&mut distinct.input, condition),
        LogicalNode::Project(project) => attach_run_condition(&mut project.input, condition),
        LogicalNode::Window(w) => {
            if w.funcs.iter().any(|f| condition.any(&mut |e| e == f)) {
                w.run_condition.push(condition);
            } else {
                attach_run_condition(&mut w.input, condition);
            }
        }
        _ => {}
    }
}

/// A frame bound with its offset computed, if it is constant.
fn constant_offset(st: &mut PlannerState, bound: &FrameBound) -> Result<FrameBound> {
    Ok(match bound {
        FrameBound::Preceding(e) => FrameBound::Preceding(crate::simplify::simplify_expr(st, e.clone())?),
        FrameBound::Following(e) => FrameBound::Following(crate::simplify::simplify_expr(st, e.clone())?),
        other => other.clone(),
    })
}

/// The paths of a `LogicalWindow` (PG `create_one_window_path`).
pub(crate) fn window_paths(st: &mut PlannerState, lp: &LogicalPlan, w: &LogicalWindow, goal: Goal) -> Result<Rel> {
    // Required input order: partition keys then ORDER BY keys. Sort only when the input does not
    // already provide it.
    let wanted = required_keys(&w.partition_by, &w.order_by, &Equal::in_rows_of(&w.input)).0;
    let input = crate::upper::paths(st, &w.input, goal.ordered(wanted, false))?;
    let (required, partition_by) = required_keys(&w.partition_by, &w.order_by, &input.equal);
    let rows = input.cheapest()?.rows;
    let per_row = |e: &BoundExpr| crate::qual_order::per_row(st.ctx.env, &st.subplans, e);
    let mut work = (w.partition_by.len() + w.order_by.len()) as f64;
    for f in &w.funcs {
        let f = as_window_func(f)?;
        work += 1.0 + f.args.iter().map(per_row).sum::<f64>() + f.filter.iter().map(|e| per_row(e)).sum::<f64>();
    }
    let run = (work * CPU_OPERATOR_COST + CPU_TUPLE_COST) * rows;
    let read = rows_for_first(st, w, rows)?;
    let width = f64::from(crate::cost::output_width(&lp.out));
    let window = Rc::new(Window::of(w, partition_by));
    let mut out = input.next();
    for path in &input.paths {
        let Some(sorted) = crate::upper::in_order(st, &w.input, &input, path, &required, None)? else { continue };
        let total = sorted.cost.total + run;
        let startup = sorted.cost.startup + (total - sorted.cost.startup) / rows.max(1.0) * (read - 1.0).max(0.0);
        let window = Rc::clone(&window);
        let keys = required.clone();
        let made = sorted.above(st, Cost { startup, total }, move |st, input| {
            let input = subplan::compute_keys(st, input, keys.iter().map(|k| &k.expr))?;
            window.node(st, input)
        });
        out.add(Path { width, ..made });
    }
    Ok(out)
}

/// Rows of the input that are read before the first row of the window comes out (PG `get_windowclause_startup_tuples`).
fn rows_for_first(st: &PlannerState, w: &LogicalWindow, rows: f64) -> Result<f64> {
    const GUESS: f64 = 0.333_333_333_333_333_3;
    let of_partition = if w.partition_by.is_empty() { rows } else { rows / crate::join_size::groups(st, &w.input, &w.partition_by, rows)?.0 };
    let peers = || -> Result<f64> {
        let exprs: Vec<BoundExpr> = w.order_by.iter().map(|k| k.expr.clone()).collect();
        Ok(of_partition / crate::join_size::groups(st, &w.input, &exprs, of_partition)?.0)
    };
    let read = match &w.end {
        FrameBound::UnboundedFollowing => of_partition,
        FrameBound::CurrentRow if w.units == FrameUnits::Rows => 1.0,
        FrameBound::CurrentRow if w.order_by.is_empty() => of_partition,
        FrameBound::CurrentRow => peers()?,
        FrameBound::Following(e) => {
            let offset = match e.as_const() {
                Some(Datum::Int8(n)) => Some(*n as f64),
                Some(Datum::Int4(n)) => Some(f64::from(*n)),
                Some(Datum::Int2(n)) => Some(f64::from(*n)),
                _ => None,
            };
            match (w.units, offset) {
                (FrameUnits::Rows, Some(n)) => n + 1.0,
                (FrameUnits::Rows, None) => of_partition * GUESS,
                (_, Some(n)) => peers()? * (n + 1.0),
                (_, None) => of_partition * GUESS,
            }
        }
        _ => 1.0,
    };
    // Another row says that a partition has ended.
    let more = f64::from(u8::from(!w.partition_by.is_empty() || !matches!(w.end, FrameBound::UnboundedFollowing)));
    Ok(crate::relstats::clamp_rows(read + more).min(rows.max(1.0)))
}

/// A [`LogicalWindow`] without its input.
struct Window {
    name: String,
    partition_by: Vec<BoundExpr>,
    order_by: Vec<SortKeySpec>,
    units: FrameUnits,
    start: FrameBound,
    end: FrameBound,
    exclusion: FrameExclusion,
    frame_is_default: bool,
    between: bool,
    funcs: Vec<BoundExpr>,
    run_condition: Vec<BoundExpr>,
    /// The run conditions of the windows below, which the topmost window filters by.
    below: Vec<BoundExpr>,
    top: bool,
}

impl Window {
    fn of(w: &LogicalWindow, partition_by: Vec<BoundExpr>) -> Window {
        // PG `create_window_paths`: the topmost window checks what ends the ones below, as their rows are
        // passed on to it.
        let mut below = Vec::new();
        if w.top {
            let mut node = &w.input;
            while let LogicalNode::Window(lower) = &node.node {
                below.splice(0..0, lower.run_condition.iter().cloned());
                node = &lower.input;
            }
        }
        Window {
            name: w.name.clone(),
            partition_by,
            run_condition: w.run_condition.clone(),
            below,
            top: w.top,
            order_by: w.order_by.clone(),
            units: w.units,
            start: w.start.clone(),
            end: w.end.clone(),
            exclusion: w.exclusion,
            frame_is_default: w.frame_is_default,
            between: w.between,
            funcs: w.funcs.clone(),
        }
    }

    fn node(&self, st: &mut PlannerState, input: PlanNode) -> Result<PlanNode> {
        let w = self;
        let mut calls = Vec::with_capacity(w.funcs.len());
        for f in &w.funcs {
            calls.push(window_call(&subplan::process_parts_over(st, &input.vars, f.clone())?)?);
        }
        let mut out = input.out.clone();
        for f in &w.funcs {
            let wf = as_window_func(f)?;
            out.push(OutCol { name: wf.name.clone(), ty: f.ty });
        }
        let mut vars = input.vars.clone();
        vars.extend(w.funcs.iter().cloned());
        let ordering = input.ordering.clone();

        let mut condition = |conds: &[BoundExpr]| -> Result<Option<BoundExpr>> {
            let mut all = Vec::with_capacity(conds.len());
            for c in conds {
                // The window function is the column computed here; only the value it is compared with is
                // planned.
                let mut c = c.clone();
                if let ExprKind::Op(o) = &mut c.kind {
                    for arg in o.args.iter_mut().filter(|a| !matches!(a.kind, ExprKind::WindowFunc(_))) {
                        *arg = subplan::process_sublinks_over(st, &vars, arg.clone())?;
                    }
                }
                all.push(c);
            }
            Ok((!all.is_empty()).then(|| BoundExpr::and_all(all)))
        };
        let run_condition = condition(&w.run_condition)?;
        let filter = condition(&w.below)?;

        let start = frame_bound(st, &w.start)?;
        let start = constant_offset(st, &start)?;
        let end = frame_bound(st, &w.end)?;
        let end = constant_offset(st, &end)?;
        let node = WindowAggNode {
            input,
            partition_by: w.partition_by.clone(),
            order_by: w.order_by.clone(),
            frame: FrameSpec {
                units: w.units,
                start,
                end,
                exclusion: w.exclusion,
                is_default: w.frame_is_default,
                between: w.between,
            },
            window_name: w.name.clone(),
            funcs: calls,
            run_condition,
            filter,
            top: w.top,
        };
        let mut result = st.new_node(NodeKind::WindowAgg(Box::new(node)), out);
        result.vars = vars;
        result.ordering = ordering;
        Ok(result)
    }
}

/// A frame bound whose offset may hold sub-selects. An offset is evaluated without an input row, so it
/// cannot read a column the input computed for an equal key.
fn frame_bound(st: &mut PlannerState, bound: &FrameBound) -> Result<FrameBound> {
    let mut offset = |e: &BoundExpr| subplan::process_sublinks_over(st, &[], e.clone());
    Ok(match bound {
        FrameBound::Preceding(e) => FrameBound::Preceding(offset(e)?),
        FrameBound::Following(e) => FrameBound::Following(offset(e)?),
        other => other.clone(),
    })
}

#[cfg(test)]
mod tests {

    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{GroupBy, TargetEntry};
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalScan, ScanSource};
    use crate::plan::TableRef;

    fn required_keys_of(partition_by: &[BoundExpr], order_by: &[SortKeySpec]) -> Vec<SortKeySpec> {
        required_keys(partition_by, order_by, &Equal::of(&[])).0
    }

    fn col(attnum: i16) -> BoundExpr {
        BoundExpr::column(0, 1, attnum, TypeId::INT4)
    }

    fn sort_key(expr: BoundExpr) -> SortExpr {
        SortExpr { expr, descending: false, nulls_first: false, using_op: None }
    }

    fn key(expr: BoundExpr) -> SortKeySpec {
        sort_expr_key(&sort_key(expr))
    }

    /// `row_number() OVER <window>` with the given window index.
    fn row_number(window: usize) -> BoundExpr {
        let wf = WindowFunc {
            func: 3100,
            name: "row_number".to_string(),
            args: Vec::new(),
            is_agg: false,
            star: false,
            distinct: false,
            filter: None,
            ignore_nulls: false,
            json: None,
            window,
        };
        BoundExpr::new(ExprKind::WindowFunc(Box::new(wf)), TypeId::INT8)
    }

    fn window_def(partition: Vec<BoundExpr>, order: Vec<BoundExpr>) -> WindowDef {
        WindowDef {
            name: None,
            partition_by: partition,
            order_by: order.into_iter().map(sort_key).collect(),
            units: FrameUnits::Range,
            start: FrameBound::UnboundedPreceding,
            end: FrameBound::CurrentRow,
            exclusion: FrameExclusion::NoOthers,
            frame_is_default: true,
            between: false,
            copies: None,
            copied_order: false,
        }
    }

    /// Select block with two plain columns followed by one target entry per window call.
    fn select(windows: Vec<WindowDef>, calls: Vec<BoundExpr>) -> BoundSelect {
        let mut target_list: Vec<TargetEntry> = [1i16, 2]
            .iter()
            .map(|&i| TargetEntry { expr: col(i), name: format!("c{i}"), junk: false, origin: None })
            .collect();
        for (i, e) in calls.into_iter().enumerate() {
            target_list.push(TargetEntry { expr: e, name: format!("rn{i}"), junk: false, origin: None });
        }
        BoundSelect {
            range_table: Vec::new(),
            from: Vec::new(),
            where_: None,
            target_list,
            group_by: GroupBy::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows,
            has_aggs: false,
            has_windows: true,
            has_target_srfs: false,
            has_sublinks: false,
        }
    }

    /// Plain table scan with `ncols` int4 columns (range table entry 1).
    fn scan(ncols: usize) -> LogicalPlan {
        scan_of(16384, ncols)
    }

    fn scan_of(oid: pgarbor_common::Oid, ncols: usize) -> LogicalPlan {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid,
            schema: "public".to_string(),
            name: "t".to_string(),
            alias: "t".to_string(),
            ncols: ncols as u32,
            col_types: vec![TypeId::INT4; ncols],
        };
        let vars: Vec<BoundExpr> = (1..=ncols).map(|i| col(i as i16)).collect();
        let out: Vec<OutCol> = (1..=ncols).map(|i| OutCol { name: format!("c{i}"), ty: TypeId::INT4 }).collect();
        let scan = LogicalScan {
            rt_index: 1,
            source: ScanSource::Table { table, is_virtual: false },
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        };
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(scan)),
            vars,
            out,
            rels: vec![1],
            level: 0,
        }
    }

    #[test]
    fn required_keys_partition_then_order() {
        let keys = required_keys_of(&[col(2)], &[key(col(1))]);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].expr, col(2));
        assert!(!keys[0].descending && !keys[0].nulls_first);
        assert_eq!(keys[1].expr, col(1));
    }

    #[test]
    fn required_keys_drops_plain_order_key_repeating_partition() {
        let keys = required_keys_of(&[col(1)], &[key(col(1))]);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].expr, col(1));
    }

    #[test]
    fn required_keys_sorts_a_repeated_key_as_order_by_does() {
        let desc = SortExpr { expr: col(1), descending: true, nulls_first: false, using_op: None };
        // One key, sorted as `ORDER BY` says: PostgreSQL shows `Sort Key: n DESC`.
        let keys = required_keys_of(&[col(1)], &[sort_expr_key(&desc)]);
        assert_eq!(keys.len(), 1);
        assert!(keys[0].descending);
    }

    #[test]
    fn build_single_window_over_partition_and_order() -> Result<()> {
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
        let sel = select(vec![window_def(vec![col(2)], vec![col(1)])], vec![row_number(0)]);

        let lp = build_windows(&mut st, scan(2), &sel, &[])?;
        let LogicalNode::Window(w) = &lp.node else {
            return Err(PgError::internal("expected a window node"));
        };
        assert_eq!(w.funcs.len(), 1);
        assert_eq!(w.funcs[0], row_number(0));
        assert_eq!(w.name, "w1");
        assert_eq!(w.partition_by, vec![col(2)]);
        assert_eq!(w.order_by.len(), 1);
        // The frame makes no difference to row_number(), so it gets the cheapest one.
        assert_eq!((w.units, w.frame_is_default, w.between), (FrameUnits::Rows, false, false));
        assert_eq!(lp.width(), 3);
        assert_eq!(lp.out[2].name, "row_number");
        assert_eq!(lp.vars[2], row_number(0));
        assert!(matches!(w.input.node, LogicalNode::Scan(_)));
        Ok(())
    }

    #[test]
    fn identical_window_definitions_share_one_window() -> Result<()> {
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
        let sel = select(
            vec![window_def(vec![col(2)], vec![col(1)]), window_def(vec![col(2)], vec![col(1)])],
            vec![row_number(0), row_number(1)],
        );

        let lp = build_windows(&mut st, scan(2), &sel, &[])?;
        let LogicalNode::Window(w) = &lp.node else {
            return Err(PgError::internal("expected a window node"));
        };
        assert_eq!(w.funcs.len(), 2);
        assert!(matches!(w.input.node, LogicalNode::Scan(_)));
        assert_eq!(lp.width(), 4);
        Ok(())
    }

    #[test]
    fn longer_requirement_is_stacked_first() -> Result<()> {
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
        // Window 0: PARTITION BY b. Window 1: PARTITION BY b ORDER BY a (more keys, goes first).
        let sel = select(
            vec![window_def(vec![col(2)], Vec::new()), window_def(vec![col(2)], vec![col(1)])],
            vec![row_number(0), row_number(1)],
        );

        let lp = build_windows(&mut st, scan(2), &sel, &[])?;
        let LogicalNode::Window(top) = &lp.node else {
            return Err(PgError::internal("expected a window node"));
        };
        assert!(top.order_by.is_empty());
        assert_eq!(top.name, "w2");
        assert_eq!(top.funcs, vec![row_number(0)]);
        let LogicalNode::Window(inner) = &top.input.node else {
            return Err(PgError::internal("expected an inner window node"));
        };
        assert_eq!(inner.name, "w1");
        assert_eq!(inner.funcs, vec![row_number(1)]);
        Ok(())
    }

    #[test]
    fn no_window_functions_leaves_input_unchanged() -> Result<()> {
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
        let sel = select(vec![window_def(vec![col(2)], vec![col(1)])], Vec::new());

        let lp = build_windows(&mut st, scan(2), &sel, &[])?;
        assert_eq!(lp, scan(2));
        Ok(())
    }

    #[test]
    fn distinct_window_function_is_rejected() -> Result<()> {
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
        let mut bad = row_number(0);
        if let ExprKind::WindowFunc(wf) = &mut bad.kind {
            wf.distinct = true;
        }
        let sel = select(vec![window_def(vec![col(2)], Vec::new())], vec![bad]);

        match build_windows(&mut st, scan(2), &sel, &[]) {
            Ok(_) => Err(PgError::internal("DISTINCT window function was accepted")),
            Err(e) => {
                assert_eq!(e.sqlstate.code(), "0A000");
                assert_eq!(e.message, "DISTINCT is not implemented for window functions");
                Ok(())
            }
        }
    }

    #[test]
    fn plan_window_adds_sort_for_unordered_child() -> Result<()> {
        let (env, oids) = testing::with_tables(&[("t", &[("a", 23), ("b", 23)])])?;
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
        let sel = select(vec![window_def(vec![col(2)], vec![col(1)])], vec![row_number(0)]);

        let lp = build_windows(&mut st, scan_of(oids[0], 2), &sel, &[])?;
        let node = crate::planner::plan_logical(&mut st, &lp)?;
        assert!(matches!(node.kind, NodeKind::WindowAgg(_)));
        assert_eq!(node.width(), 3);
        assert_eq!(node.vars.len(), 3);
        let kids = node.children();
        assert_eq!(kids.len(), 1);
        assert!(matches!(kids[0].kind, NodeKind::Sort(_)));
        Ok(())
    }
}
