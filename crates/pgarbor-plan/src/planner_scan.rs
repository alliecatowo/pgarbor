//! Leaf scan planning and predicate pushdown into subqueries.
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::walk_expr;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::TypeId;

use super::planner_filter::{
    dummy_result, is_const_false, map_ordering, put_into, range_alias, rows_node,
    scan_conditions, scan_node, scan_rows, simplify_arguments, width_of,
};
use crate::context::PlannerState;
use crate::explain;
use crate::explain_scan;
use crate::index;
use crate::join::MARK_LEVEL;
use crate::logical::{LogicalNode, LogicalPlan, LogicalProject, LogicalScan, LogicalSetKind, ScanSource};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{
    CteBodyPlan, CteScan, FilterNode, FunctionItem, FunctionScan, NodeKind, OutCol, PlanNode,
    ProjectNode, ResultNode, SetOpCmd, SubqueryScan, TransitionScan, ValuesScan, WorkTableScan,
};
use crate::scan_cost::Cost;
use crate::wanted::Equal;
use crate::{cost, narrow, qual_order, simplify, subplan, window};

/// Leaf scans (module docs, `Scan`).
pub(super) fn plan_scan(st: &mut PlannerState, lp: &LogicalPlan, scan: &LogicalScan) -> Result<PlanNode> {
    let wanted = st.wanted.take().unwrap_or_default();
    let processed;
    let source = match &scan.source {
        ScanSource::Sample { table, sample } => {
            let mut sample = sample.clone();
            for e in sample.exprs_mut() {
                let folded = crate::simplify::simplify_expr(st, e.clone())?;
                *e = subplan::process_sublinks(st, folded)?;
            }
            processed = ScanSource::Sample { table: table.clone(), sample };
            &processed
        }
        other => other,
    };
    match source {
        ScanSource::Table { .. } | ScanSource::Sample { .. } => {
            let (table, is_virtual) = match source {
                ScanSource::Table { table, is_virtual } => (table, *is_virtual),
                ScanSource::Sample { table, .. } => (table, table.oid < pgarbor_common::FIRST_NORMAL_OID),
                _ => return Err(PgError::internal("not a base table scan")),
            };
            if !is_virtual && st.is_inherit_scan(lp.level, scan.rt_index) {
                let mut inherited = scan.clone();
                inherited.source = source.clone();
                let goal = Goal { loops: wanted.loops, ..Goal::default() };
                let rel = crate::inherit::scan_paths(st, lp, &inherited, table, &goal, Rc::default())?;
                let best = Rc::clone(rel.cheapest()?);
                return best.build(st);
            }
            if !is_virtual {
                st.note_relation(table.oid)?;
            }
            let (policies, quals) = scan_conditions(st, lp.level, scan)?;
            let in_subplan = st.scratch.contains_key(crate::subplan::IN_SUBPLAN);
            let (gate_quals, quals): (Vec<_>, Vec<_>) = quals.into_iter().partition(|q| {
                if policies.iter().any(|p| p.qual == *q) {
                    return false;
                }
                let subplan_outer_gate = in_subplan
                    && crate::gating::is_gate(q)
                    && q.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0));
                subplan_outer_gate || crate::gating::is_initplan_gate(&st.subplans, q)
            });
            let scan_with_quals = LogicalScan {
                rt_index: scan.rt_index,
                source: source.clone(),
                quals,
                with_rowid: scan.with_rowid,
                system: scan.system.clone(),
                policies,
                reads: scan.reads.clone(),
            };
            let never = is_const_false(&scan_with_quals.quals);
            let mut node = index::choose_scan(st, &scan_with_quals, &wanted)?;
            if let NodeKind::IndexScan(s) = &mut node.kind {
                qual_order::order_index_cond(st.ctx.env, scan.rt_index, &mut s.index_cond, &mut s.tested, false);
            }
            narrow::set_scan_width(st, &mut node, table.oid, &scan_with_quals)?;
            // The scan's layout is the table row (bind-time `Column`s of the range entry) plus the
            // trailing rowid slot when requested. The planner owns this layout (setrefs matches it).
            let identity = lp.vars.last().is_some_and(|e| matches!(&e.kind, ExprKind::Column(c) if c.attnum == -6));
            // Physical layout: the table's columns, the identity slot, the system columns.
            let shown = lp.vars.len() - usize::from(identity);
            let width = shown.saturating_sub(scan.system.len());
            node.vars = lp.vars[..width].to_vec();
            node.out = lp.out[..width].to_vec();
            index::mark_unread(&mut node, scan.rt_index);
            if scan.with_rowid {
                let (var, col) = super::rowid_slot(scan.rt_index);
                node.vars.push(var);
                node.out.push(col);
            }
            node.vars.extend_from_slice(&lp.vars[width..shown]);
            node.out.extend_from_slice(&lp.out[width..shown]);
            // A relation that is provably empty is never scanned. The scans of row locks keep their scan: the
            // nodes above locate the table through it.
            if never && (!scan.with_rowid || st.changed_scan == Some((lp.level, scan.rt_index))) {
                node = dummy_result(st, node);
            } else if !gate_quals.is_empty()
                && let Some(predicate) = simplify::make_and(gate_quals)
            {
                let (vars, ordering, out) = (node.vars.clone(), node.ordering.clone(), node.out.clone());
                let est = node.est;
                let mut gated = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: node, predicate, gate: true })), out);
                gated.vars = vars;
                gated.ordering = ordering;
                gated.est = est;
                node = gated;
            }
            if identity {
                let mut exprs = lp.vars[..shown].to_vec();
                exprs.push(BoundExpr::constant(pgarbor_types::Datum::Oid(table.oid), TypeId::OID));
                let mut vars = lp.vars.clone();
                let mut out = lp.out.clone();
                if scan.with_rowid {
                    let (var, col) = super::rowid_slot(scan.rt_index);
                    exprs.push(var.clone());
                    vars.push(var);
                    out.push(col);
                }
                let est = node.est;
                let mut projected = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out);
                projected.vars = vars;
                projected.est = est;
                node = projected;
            }
            Ok(node)
        }
        ScanSource::Subquery(child_lp) => {
            let rel = subquery_paths(st, lp, scan, child_lp, &Goal::default(), Rc::default())?;
            let best = Rc::clone(rel.cheapest()?);
            best.build(st)
        }
        ScanSource::Function { funcs, with_ordinality } => {
            let mut items = Vec::with_capacity(funcs.len());
            for f in funcs {
                let folded = simplify_arguments(st, f.expr.clone())?;
                let expr = subplan::process_sublinks(st, folded)?;
                items.push(FunctionItem { expr, columns: f.columns.clone(), names: f.names.clone() });
            }
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let rows = scan_rows(st, scan, &quals)?;
            let schema = match items.first().map(|item| &item.expr.kind) {
                Some(ExprKind::FuncCall(call)) => {
                    let snapshot = st.ctx.env.snapshot();
                    let own = snapshot.function(call.func).and_then(|f| snapshot.namespace(f.namespace));
                    own.map_or_else(|| "pg_catalog".to_string(), |s| s.name.clone())
                }
                _ => String::new(),
            };
            let kind = NodeKind::FunctionScan(FunctionScan {
                funcs: items,
                with_ordinality: *with_ordinality,
                alias: range_alias(st, scan.rt_index),
                schema,
                filter: qual_order::filter(st, quals),
            });
            let called = funcs.iter().map(|f| qual_order::per_row(st.ctx.env, &st.subplans, &f.expr)).sum::<f64>();
            rows_node(st, scan, lp, kind, rows, cost::cpu_tuple_cost(), called * cost::cpu_operator_cost())
        }
        ScanSource::Values { rows } => {
            let mut all_const = true;
            let mut cells = Vec::with_capacity(rows.len());
            for row in rows {
                if row.iter().all(crate::build_dml::is_plain_const) {
                    cells.push(row.clone());
                } else {
                    let planned = subplan::process_sublinks_in(st, row.clone())?;
                    if all_const && planned.iter().any(|c| !crate::build_dml::is_plain_const(c)) {
                        all_const = false;
                    }
                    cells.push(planned);
                }
            }
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let est_rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::ValuesScan(ValuesScan::new_const_checked(cells, qual_order::filter(st, quals), all_const));
            rows_node(st, scan, lp, kind, est_rows, cost::cpu_operator_cost() + cost::cpu_tuple_cost(), 0.0)
        }
        ScanSource::Cte { cte_id } => {
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let never = is_const_false(&quals);
            let rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::CteScan(CteScan { cte_id: *cte_id, alias: range_alias(st, scan.rt_index), filter: qual_order::filter(st, quals) });
            let mut node = rows_node(st, scan, lp, kind, rows, 2.0 * cost::cpu_tuple_cost(), 0.0)?;
            if never {
                return Ok(dummy_result(st, node));
            }
            // PG `set_cte_pathlist`: propagate the materialized CTE body's pathkeys onto the CTE Scan.
            if let Some(cte) = st.ctes.get(*cte_id as usize)
                && let CteBodyPlan::Query(body) = &cte.body
                && !body.ordering.is_empty()
            {
                node.ordering = map_ordering(&body.ordering, &body.vars, &lp.vars);
            }
            Ok(node)
        }
        ScanSource::WorkTable { cte_id } => {
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::WorkTableScan(WorkTableScan { cte_id: *cte_id, alias: range_alias(st, scan.rt_index), filter: qual_order::filter(st, quals) });
            rows_node(st, scan, lp, kind, rows, 2.0 * cost::cpu_tuple_cost(), 0.0)
        }
        ScanSource::Transition { name, table } => {
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::TransitionScan(TransitionScan {
                name: name.clone(),
                table: table.clone(),
                filter: qual_order::filter(st, quals),
            });
            scan_node(st, lp, kind, "seqscan", rows)
        }
        ScanSource::OneRow => {
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let kind = NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: qual_order::filter(st, quals), unscanned: Vec::new() });
            scan_node(st, lp, kind, "result", 1.0)
        }
    }
}

/// Sub-query in FROM: each path of the child under a pass-through projection (module docs).
pub(crate) fn subquery_paths(st: &mut PlannerState, lp: &LogicalPlan, scan: &LogicalScan, child_lp: &LogicalPlan, goal: &Goal, equal: Rc<Equal>) -> Result<Rel> {
    let mut quals = scan.quals.clone();
    let narrowed = push_below_locks(st, scan.rt_index, &mut quals, child_lp)?;
    let child_lp = narrowed.as_ref().unwrap_or(child_lp);
    if crate::append::is_union_all(child_lp) {
        // A sub-select that runs once is a value, which the inputs can be restricted by.
        quals = subplan::process_sublinks_in(st, quals)?;
    }
    let restricted = push_into_subquery(st, (lp.level, scan.rt_index), &mut quals, child_lp)?;
    let child_lp = restricted.as_ref().unwrap_or(child_lp);
    let outs: Vec<BoundExpr> =
        lp.out.iter().enumerate().map(|(i, c)| BoundExpr::column(0, scan.rt_index, (i + 1) as i16, c.ty)).collect();
    let below = if crate::append::is_union_all(child_lp) {
        // PostgreSQL plans its inputs as parts of this level, which can give them in the order that is wanted here.
        let order = map_ordering(&goal.order, &outs, &child_lp.vars);
        let kept = goal.kept.filter(|_| quals.is_empty());
        Goal { order, kept, order_by: Vec::new(), every_order: false, ..goal.clone() }
    } else {
        Goal::part(if goal.whole { 0.0 } else { goal.fraction })
    };
    let child = crate::upper::paths(st, child_lp, below)?;
    let merged = st.merged_levels.contains(&child_lp.level) && !st.barrier_scans.contains(&(lp.level, scan.rt_index));
    let per_row = cost::cpu_tuple_cost() + quals.iter().map(|q| qual_order::per_row(st.ctx.env, &st.subplans, q)).sum::<f64>() * cost::cpu_operator_cost();
    let mut share = 1.0;
    for q in &quals {
        share *= cost::selectivity(q)?;
    }
    let width = f64::from(width_of(lp));
    let shown = Rc::new(SubqueryShown { rt_index: scan.rt_index, out: lp.out.clone(), outs, merged, copied: st.copied_scans.contains(&(lp.level, scan.rt_index)), quals });
    let mut rel = Rel::new(goal.first_rows(), equal);
    for path in &child.paths {
        let mut cost = path.cost;
        if !shown.quals.is_empty() {
            cost.total += per_row * path.rows;
        }
        let order = map_ordering(&path.order, &child_lp.vars, &shown.outs);
        let order = if goal.every_order { order } else { rel.equal.useful(&order, goal) };
        // Conditions that cannot go into the inputs of an `Append` stay above it.
        let given: &[Rc<Path>] = if shown.quals.is_empty() { &path.parts } else { &[] };
        let parts: Vec<Rc<Path>> = given.iter().map(|part| Rc::new(scan_of_subquery(st, part, part.cost, &shown))).collect();
        let prune = path.prune.clone().filter(|_| !parts.is_empty());
        rel.add(Path { order, width, rows: path.rows * share, parts, prune, ..scan_of_subquery(st, path, cost, &shown) });
    }
    // PG `flatten_simple_union_all`: propagate partial paths of a simple UNION ALL subquery
    // when no filter stays on the subquery scan so callers above can place Partial Aggregate.
    if crate::append::is_union_all(child_lp) && shown.quals.is_empty() && child.consider_parallel {
        rel.consider_parallel = true;
        for path in &child.partial {
            let order = map_ordering(&path.order, &child_lp.vars, &shown.outs);
            let order = if goal.every_order { order } else { rel.equal.useful(&order, goal) };
            let parts: Vec<Rc<Path>> = path.parts.iter().map(|part| Rc::new(scan_of_subquery(st, part, part.cost, &shown))).collect();
            let prune = path.prune.clone().filter(|_| !parts.is_empty());
            rel.add_partial(Path { order, width, rows: path.rows * share, parts, prune, ..scan_of_subquery(st, path, path.cost, &shown) });
        }
    }
    Ok(rel)
}

fn scan_of_subquery(st: &PlannerState, path: &Path, cost: Cost, shown: &Rc<SubqueryShown>) -> Path {
    let shown = Rc::clone(shown);
    path.above(st, cost, move |st, child| subquery_node(st, child, &shown))
}

/// What the scan of a sub-query is made of.
struct SubqueryShown {
    rt_index: u32,
    out: Vec<OutCol>,
    outs: Vec<BoundExpr>,
    merged: bool,
    copied: bool,
    quals: Vec<BoundExpr>,
}

/// The scan of the sub-query `child`.
fn subquery_node(st: &mut PlannerState, mut child: PlanNode, shown: &SubqueryShown) -> Result<PlanNode> {
    if child.vars.len() != child.width() || child.vars.len() != shown.out.len() {
        return Err(PgError::internal("sub-query plan output does not match its range entry"));
    }
    // The `Append` of a `UNION ALL` stands for the sub-query (PG `apprelids`), which takes a name among the tables.
    if let NodeKind::Append(append) = &mut child.kind
        && append.rels.is_empty() {
            append.rels.push(shown.rt_index);
        }
    let level = st.cur_level;
    let child_exprs = child.vars.clone();
    let child_level = child.level;
    let ordering = map_ordering(&child.ordering, &child_exprs, &shown.outs);
    let mut est = child.est;
    est.width = cost::output_width(&shown.out);
    // The projection passes the child's outputs through by position. Its expressions name those outputs, not the
    // child's terms again: two equal volatile outputs (`nextval` twice) must not collapse into one slot.
    let passed: Vec<BoundExpr> =
        child_exprs.iter().enumerate().map(|(i, e)| BoundExpr::input_ref(i as u32, e.ty)).collect();
    let width = match &child.kind {
        NodeKind::Project(p) if explain::drops_junk(&child) => p.input.width(),
        _ => child.width() + usize::from(explain_scan::keys_left_out(&child)),
    };
    let boundary = SubqueryScan { level, rt_index: shown.rt_index, width, merged: shown.merged, whole: false, copied: shown.copied };
    let mut projection = ProjectNode::new(child, passed);
    projection.scan = Some(Box::new(boundary));
    let kind = NodeKind::Project(Box::new(projection));
    let mut node = st.new_node(kind, shown.out.clone());
    // The projection's expressions are the child's (its own level's) terms.
    node.level = child_level;
    node.vars = shown.outs.clone();
    node.ordering = ordering;
    node.est = est;

    // Quals pushed onto the sub-query scan (outer WHERE on its columns) apply on top of the projection.
    // They are terms of this level, as the columns of the projection are.
    let quals = subplan::process_sublinks_in(st, shown.quals.clone())?;
    let predicate = match qual_order::filter(st, quals) {
        Some(p) => p,
        None => return Ok(node),
    };
    if is_const_false(std::slice::from_ref(&predicate)) {
        let mut inner = &node;
        while let NodeKind::Project(p) = &inner.kind {
            if p.shown.is_some() || p.scan.as_ref().is_some_and(|s| !s.merged) {
                break;
            }
            inner = &p.input;
        }
        let project_set = matches!(&node.kind, NodeKind::Project(p) if matches!(&p.input.kind, NodeKind::ProjectSet(_)));
        let is_plain_subquery = matches!(&node.kind, NodeKind::Project(p) if p.scan.is_some());
        if matches!(&inner.kind, NodeKind::CteScan(_)) || project_set || is_plain_subquery {
            return Ok(dummy_result(st, node));
        }
    }
    let rows = node.est.rows * cost::selectivity(&predicate)?;
    let f_est = cost::cost_node("filter", rows, node.est.width, &[node.est])?;
    let (vars, ordering, out) = (node.vars.clone(), node.ordering.clone(), node.out.clone());
    let mut filtered = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: node, predicate, gate: false })), out);
    filtered.level = level;
    filtered.vars = vars;
    filtered.ordering = ordering;
    filtered.est = f_est;
    Ok(filtered)
}

/// Conditions on the sub-select `rt_index` that locks rows belong below its locks: it locks the rows that pass (PG
/// `subquery_push_qual`). Takes those that can move from `quals`; `None` when there are none.
fn push_below_locks(
    st: &mut PlannerState,
    rt_index: u32,
    quals: &mut Vec<BoundExpr>,
    child: &LogicalPlan,
) -> Result<Option<LogicalPlan>> {
    let LogicalNode::Project(project) = &child.node else { return Ok(None) };
    let LogicalNode::LockRows(lock) = &project.input.node else { return Ok(None) };
    if project.has_srf || project.exprs.iter().any(|e| e.contains_sublink() || crate::cte::expr_volatile(e)) {
        return Ok(None);
    }
    let env = st.ctx.env;
    let movable = |q: &BoundExpr| {
        if lock.barrier && !qual_order::leakproof(env, q) {
            return false;
        }
        let fixed = |e: &BoundExpr| match &e.kind {
            ExprKind::Column(c) => {
                let known = usize::try_from(c.attnum).is_ok_and(|n| (1..=project.exprs.len()).contains(&n));
                c.levels_up != 0 || c.rt_index != rt_index || !known
            }
            _ => false,
        };
        !q.contains_sublink() && !crate::cte::expr_volatile(q) && !q.any(&mut |e| fixed(e))
    };
    let (down, rest): (Vec<_>, Vec<_>) = std::mem::take(quals).into_iter().partition(movable);
    *quals = rest;
    if down.is_empty() {
        return Ok(None);
    }
    let mut below = Vec::with_capacity(down.len());
    for q in down {
        below.push(q.transform(&mut |e: BoundExpr| {
            Ok(match &e.kind {
                ExprKind::Column(c) => usize::try_from(c.attnum - 1).ok().and_then(|i| project.exprs.get(i)).cloned().unwrap_or(e),
                _ => e,
            })
        })?);
    }
    let mut child = child.clone();
    if let LogicalNode::Project(project) = &mut child.node
        && let LogicalNode::LockRows(lock_rows) = &mut project.input.node
    {
        lock_rows.input = crate::pushdown::push_down_quals(st, lock.input.clone(), below)?;
    }
    Ok(Some(child))
}

/// Conditions on the columns of a sub-select in FROM restrict its own rows where that cannot change the others (PG
/// `qual_is_pushdown_safe`, `subquery_push_qual`): not below a LIMIT, below a window function only on columns that every
/// window partitions by, below `DISTINCT ON` only on its keys, and into all inputs of a set operation but `EXCEPT`. Takes
/// those that can move from `quals`; `None` when there are none.
pub(super) fn push_into_subquery(
    st: &mut PlannerState,
    scan: (u32, u32),
    quals: &mut Vec<BoundExpr>,
    child: &LogicalPlan,
) -> Result<Option<LogicalPlan>> {
    let env = st.ctx.env;
    let barrier = st.barrier_scans.contains(&scan);
    // PostgreSQL asks nothing of the columns: a condition without one, such as a volatile call on constants, goes
    // down too. A volatile condition is kept above a sub-select that would call it another number of times.
    let movable = |q: &BoundExpr| {
        let volatile = crate::cte::expr_volatile(q);
        (volatile || q.any(&mut |e| matches!(e.kind, ExprKind::Column(_))))
            && (!barrier || qual_order::leakproof(env, q))
            && !q.any(&mut |e| match &e.kind {
                ExprKind::SubLink(_) => true,
                ExprKind::SubPlan(s) => !st.subplans.get(s.plan_id as usize).is_some_and(|p| p.is_initplan),
                _ => false,
            })
            && (!volatile || takes_volatile(child))
            && goes_into(st, q, scan.1, child, None, false)
    };
    let (down, rest): (Vec<_>, Vec<_>) = std::mem::take(quals).into_iter().partition(movable);
    *quals = rest;
    // Of the rest, a comparison with the result of a window function that only rises or falls along its
    // partition also says where the window can stop (PG `check_and_push_window_quals`).
    let mut run = Vec::new();
    if let Some((project, keys)) = windowed(child) {
        quals.retain(|q| {
            // Below `DISTINCT ON`, only a column it keeps apart may be filtered on.
            let distinct_on = keys.is_some_and(|keys| {
                q.any(&mut |e| {
                    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.1
                        && !keys.iter().any(|k| i32::from(*k as i16) + 1 == i32::from(c.attnum)))
                })
            });
            let safe = !distinct_on && (!barrier || qual_order::leakproof(env, q)) && !crate::cte::expr_volatile(q);
            match safe.then(|| window::run_condition(env, &st.pulled_sublinks, &project.input, &project.exprs, scan.1, q)).flatten() {
                Some((condition, keep)) => {
                    run.push(condition);
                    keep
                }
                None => true,
            }
        });
    }
    if down.is_empty() && run.is_empty() {
        return Ok(None);
    }
    let mut restricted = child.clone();
    if !down.is_empty() {
        put_into(st, &mut restricted, &down)?;
    }
    for mut condition in run {
        // The condition goes one query level down, so what it compares the window function with reads from around this
        // query one level further out. The function itself is already the sub-select's own.
        if let ExprKind::Op(o) = &mut condition.kind {
            for arg in o.args.iter_mut().filter(|a| !matches!(a.kind, ExprKind::WindowFunc(_))) {
                walk_expr(arg, 0, &mut |e, depth| {
                    if let ExprKind::Column(c) = &mut e.kind
                        && c.levels_up >= depth.max(1) {
                            c.levels_up += 1;
                        }
                    Ok(false)
                })?;
            }
        }
        window::attach_run_condition(&mut restricted, condition);
    }
    Ok(Some(restricted))
}

/// The projection of the sub-select `node`, if it can have windows below it that stop early: not above grouping sets, and
/// not for a set operation. With it the keys of a `DISTINCT ON` above the projection.
fn windowed(node: &LogicalPlan) -> Option<(&LogicalProject, Option<&[u32]>)> {
    let mut node = node;
    let mut keys = None;
    let project = loop {
        match &node.node {
            LogicalNode::Sort(sort) => node = &sort.input,
            LogicalNode::Distinct(distinct) => {
                if distinct.on {
                    keys = Some(distinct.key_slots.as_slice());
                }
                node = &distinct.input;
            }
            LogicalNode::Project(project) => break project,
            _ => return None,
        }
    };
    let mut below = &project.input;
    loop {
        below = match &below.node {
            LogicalNode::Window(window) => &window.input,
            LogicalNode::Project(project) => &project.input,
            LogicalNode::Sort(sort) => &sort.input,
            LogicalNode::Distinct(distinct) => &distinct.input,
            _ => break,
        };
    }
    let sets = matches!(&below.node, LogicalNode::Aggregate(aggregate) if aggregate.grouping_sets.is_some());
    (!sets).then_some((project, keys))
}

/// Whether a volatile condition may go into the sub-select: no `DISTINCT`, window function or set-returning
/// target in it (PG `subquery_is_pushdown_safe`, `unsafeVolatile`). A grouping takes it into its `HAVING`.
fn takes_volatile(node: &LogicalPlan) -> bool {
    match &node.node {
        LogicalNode::Sort(sort) => takes_volatile(&sort.input),
        LogicalNode::SetOp(s) => takes_volatile(&s.left) && takes_volatile(&s.right),
        LogicalNode::Project(project) => {
            let mut below = &project.input;
            while let LogicalNode::Sort(sort) = &below.node {
                below = &sort.input;
            }
            !project.has_srf
                && !matches!(&below.node, LogicalNode::Window(_) | LogicalNode::Distinct(_))
        }
        _ => false,
    }
}

/// Whether the condition `q` on the sub-select `rt_index` can be checked in `node`, a part of it that gives its columns.
/// Only the columns `keys` may be read, if there is a node above that allows no others.
pub(super) fn goes_into(st: &PlannerState, q: &BoundExpr, rt_index: u32, node: &LogicalPlan, keys: Option<&[u32]>, allow_outer: bool) -> bool {
    let tells_apart = || crate::same_value::tells_apart(st, q, &|c| c.levels_up == 0 && c.rt_index == rt_index);
    let project = match &node.node {
        LogicalNode::Sort(sort) => return goes_into(st, q, rt_index, &sort.input, keys, allow_outer),
        LogicalNode::Distinct(distinct) => {
            let keys = if distinct.on { Some(distinct.key_slots.as_slice()) } else { keys };
            return !tells_apart() && goes_into(st, q, rt_index, &distinct.input, keys, allow_outer);
        }
        LogicalNode::SetOp(s) => {
            let except = matches!(s.kind, LogicalSetKind::Setop(SetOpCmd::Except | SetOpCmd::ExceptAll));
            let types = |lp: &LogicalPlan| lp.out.iter().map(|c| c.ty).collect::<Vec<_>>();
            let all = matches!(s.kind, LogicalSetKind::UnionAll);
            return !except
                && (all || !tells_apart())
                && types(&s.left) == types(&s.right)
                && goes_into(st, q, rt_index, &s.left, keys, allow_outer || all)
                && goes_into(st, q, rt_index, &s.right, keys, allow_outer || all);
        }
        LogicalNode::Project(project) => project,
        _ => return false,
    };
    let mut partitions: Vec<&[BoundExpr]> = Vec::new();
    let mut below = &project.input;
    // The windows may compute on a projection of their own.
    loop {
        below = match &below.node {
            LogicalNode::Window(window) => {
                partitions.push(&window.partition_by);
                &window.input
            }
            LogicalNode::Project(project) => &project.input,
            LogicalNode::Sort(sort) => &sort.input,
            // Its keys are slots of a projection further down: nothing is moved past them.
            LogicalNode::Distinct(distinct) if distinct.on => return false,
            LogicalNode::Distinct(distinct) => &distinct.input,
            _ => break,
        };
    }
    if !partitions.is_empty() && tells_apart() {
        return false;
    }
    // Grouping sets put NULLs into the columns they group by, which the condition has to see.
    if matches!(&below.node, LogicalNode::Aggregate(aggregate) if aggregate.grouping_sets.is_some()) {
        return false;
    }
    let fixed = |e: &BoundExpr| {
        let ExprKind::Column(c) = &e.kind else { return false };
        let slot = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1));
        let Some((slot, value)) = slot.and_then(|i| project.exprs.get(i).map(|value| (i, value))) else {
            return !(allow_outer && c.levels_up == MARK_LEVEL);
        };
        // PG `allpaths.c` `qual_is_pushdown_safe`: punt on lateral references (including `MARK_LEVEL`
        // outer-row references) for non-flattened subqueries, while allowing parameterized join pushdown
        // into flattened `UNION ALL` branches (`prepjointree.c` `flatten_simple_union_all`).
        !(allow_outer && c.levels_up == MARK_LEVEL)
            && (c.levels_up != 0
                || c.rt_index != rt_index
                || value.contains_sublink()
                || value.contains_srf()
                || crate::cte::expr_volatile(value)
                || keys.is_some_and(|keys| !keys.iter().any(|k| *k as usize == slot))
                || partitions.iter().any(|by| !by.contains(value)))
    };
    !q.any(&mut |e| fixed(e))
}
