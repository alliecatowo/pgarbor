//! Planner orchestration: `BoundStatement` -> `Plan` (PLN-13). PG reference: `planner.c`
//! (`standard_planner`, `subquery_planner`, `grouping_planner`), `createplan.c` (`create_plan`),
//! `setrefs.c` (`set_plan_references`), `plancat.c`.
//!
//! ## `plan_statement(stmt, ctx)`
//! 1. `PlannerState::new(ctx)`.
//! 2. By statement: `Query` -> `plan_query_plan`; `Insert`/`Update`/`Delete`/`CreateTableAs` ->
//!    `build_dml::plan_dml_statement` (PlanKind Insert/Update/Delete/Populate); anything else ->
//!    `PgError::internal("statement is not plannable")` (XX000).
//! 3. Query: `build::build_query` -> [`plan_logical`] -> root `PlanNode`.
//! 4. If `ctx.options.for_explain`: `explain::annotate_plan` (properties) BEFORE finalization.
//! 5. `setrefs::finalize` converts expressions to executable form (consumes `vars`/`ordering`).
//! 6. Assemble [`Plan`]: `subplans`/`ctes` from the state, `output` from [`output_columns`], `param_types`
//!    from the context, `deps` (`PlanDeps { relations, types, functions, uses_search_path: true }`),
//!    `catalog_version = ctx.env.snapshot().version()`.
//!
//! ## `plan_logical(st, lp)`: physical conversion of a logical node (recursive)
//! * `Scan`: `Table` -> `index::choose_scan` (virtual -> `VirtualScan` with `eq_filters`); `Subquery` ->
//!   `plan_logical` of the child, then a PASS-THROUGH `Project` on top: `exprs` = the child's `vars`
//!   (inner-level terms, unchanged), `vars` = `Column{0, rt_index, i+1}` for the parent's range entry,
//!   `out` from the range entry. NEVER mutate the child's own `vars` (its filters are still expressed in
//!   its own level's terms; `setrefs` removes identity projections later); keep the child's `ordering`
//!   translated through the projection when it is a plain column mapping. `Function` -> `FunctionScan`; `Values` -> `ValuesScan`
//!   (`subplan::process_sublinks_in` over cells); `Cte` -> `CteScan`; `WorkTable` -> `WorkTableScan`;
//!   `OneRow` -> `Result` with no exprs. Scan quals: sub-links processed first
//!   (`subplan::process_sublinks_in`), then given to the path chooser.
//! * The steps above FROM (`Aggregate`, `Window`, `Project`, `Sort`, `Limit`, `Distinct`, `SetOp`, `LockRows`) offer paths
//!   in `upper::paths`, and the cheapest one is built here ([`plan_logical`]); joins and tables do the same in `joins`. See
//!   `contracts/amendments/pgarbor-plan-paths.md`.
//! * Every node gets `out` (names/types), `vars`, `est` (via `cost::cost_node`), `ordering`, and
//!   `level`: `plan_logical` sets `st.cur_level = lp.level` on entry (restoring the previous value on exit)
//!   and every module creates nodes with `PlannerState::new_node`, so EXPLAIN can find the range table names
//!   of each node (`PlanNode::level`).
//!
//! ## `plan_project`
//! Evaluates the target list. Simplify every expression (`simplify::simplify_expr`), process sub-links,
//! build `Project` (or `ProjectSet` when `has_srf`). Do NOT elide identity projections here: `setrefs`
//! does it after translation (an identity can only be recognized in slot terms). `LIMIT` above a `Project` containing
//! expensive/volatile expressions is still applied after projection (semantics). `ordering` passes
//! through for expressions that merely rename columns.
//!
//! ## `output_columns(q)`
//! `ColumnDesc { name, type_id, table_oid, column_attnum }` from `BoundQuery::output` (`origin`).
use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, BoundQuery, BoundStatement, ExprKind, TargetEntry};
use pgarbor_types::TypeId;

use std::rc::Rc;

use crate::build;
use crate::build_dml;
use crate::context::{PlanContext, PlannerState};
use crate::cost;
use crate::explain;
use crate::join;
use crate::prune;
use crate::logical::{LogicalNode, LogicalPlan, LogicalProject};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{
    ColumnDesc, Estimate, NodeKind, OutCol, Plan, PlanKind, PlanNode, ProjectNode,
    ProjectSetNode, ResultNode,
};
use crate::scan_cost::Cost;
use crate::{narrow, setrefs, simplify, subplan};

#[path = "planner_scan.rs"]
mod planner_scan;
#[path = "planner_filter.rs"]
mod planner_filter;

pub(crate) use planner_filter::{
    decide_null_tests, drop_join_null_tests, drop_null_tests, dummy_result, filter_paths,
    is_const_false, lock_rows_node, not_null_columns, scan_conditions, unscanned_relations,
};
pub(crate) use planner_scan::subquery_paths;
use planner_filter::{fill_layout, map_ordering, plan_filter};
use planner_scan::plan_scan;

/// `ColumnRef::attnum` of the system column `ctid`.
pub(crate) const CTID_ATTNUM: i16 = -1;

/// Bind-time name of a scan's row identity slot, by which UPDATE, DELETE and row locks find the stored
/// row. No column of PostgreSQL has this number: a query cannot name it. It is not the row's `ctid`,
/// which changes with every update.
pub(crate) const ROWID_ATTNUM: i16 = -7;

/// The slot of a scan that says how each stored row keeps its values, for the functions below. Like
/// [`ROWID_ATTNUM`] no query can name it.
pub const STORED_FORMS_ATTNUM: i16 = -8;

/// Functions that tell how a column is stored.
pub const PG_COLUMN_SIZE: pgarbor_common::Oid = 1269;
pub const PG_COLUMN_COMPRESSION: pgarbor_common::Oid = 2121;
pub const PG_COLUMN_TOAST_CHUNK_ID: pgarbor_common::Oid = 6316;

/// The row identity slot of range entry `rt`.
pub(crate) fn rowid_slot(rt: u32) -> (BoundExpr, OutCol) {
    (BoundExpr::column(0, rt, ROWID_ATTNUM, TypeId::TID), OutCol { name: "ctid".to_string(), ty: TypeId::TID })
}

/// Name and type of the system column `attnum`.
pub(crate) fn system_column(attnum: i16) -> (&'static str, TypeId) {
    match attnum {
        CTID_ATTNUM => ("ctid", TypeId::TID),
        -2 => ("xmin", TypeId::of(pgarbor_types::oids::XID)),
        -3 => ("cmin", TypeId::of(pgarbor_types::oids::CID)),
        -4 => ("xmax", TypeId::of(pgarbor_types::oids::XID)),
        -5 => ("cmax", TypeId::of(pgarbor_types::oids::CID)),
        STORED_FORMS_ATTNUM => ("stored forms", TypeId::of(pgarbor_types::oids::BYTEA)),
        _ => ("tableoid", TypeId::OID),
    }
}

/// Plan one statement (module docs).
pub fn plan_statement(stmt: &BoundStatement, ctx: &PlanContext) -> Result<Plan> {
    let (_cost_guard, mut st) = (crate::context::install_cost_params(ctx.options.cost), PlannerState::new(ctx));
    let (mut root, kind, output) = match stmt {
        BoundStatement::Query(q) => {
            let root = plan_query_share(&mut st, q, ctx.options.cursor_fraction)?;
            (root, PlanKind::Select, output_columns(q))
        }
        BoundStatement::Insert(_)
        | BoundStatement::Update(_)
        | BoundStatement::Delete(_)
        | BoundStatement::Merge(_)
        | BoundStatement::CreateTableAs(_)
        | BoundStatement::CreateView(_) => {
            let (mut root, kind) = build_dml::plan_dml_statement(&mut st, stmt)?;
            root.est.startup_cost += st.initplan_cost;
            root.est.total_cost += st.initplan_cost;
            let output = dml_output(stmt);
            (root, kind, output)
        }
        _ => return Err(PgError::internal("statement is not plannable")),
    };
    crate::placeholder::merge_projections(&mut st, &mut root)?;
    narrow::cut_plan(&mut st, &mut root)?;
    if ctx.options.cursor_scroll && !root.supports_backward_scan() {
        root = crate::join::materialized(&st, root)?;
    }
    if ctx.options.enable_partitionwise_aggregate {
        crate::optimizer::parallel_append_agg::push(&st, &mut root);
    }
    if ctx.options.for_explain {
        crate::optimizer::parallel_append_agg::restore_nested_append_levels(&st, &mut root);
        if let Some(values) = &ctx.options.start_params {
            prune::prune_at_start(ctx.env, &mut root, &mut prune::Parameters { ctx, values, unknown: false })?;
        }
        explain::annotate_plan(&mut st, &mut root)?;
    }
    let deps = PlanDeps {
        relations: std::mem::take(&mut st.dep_relations),
        types: std::mem::take(&mut st.dep_types),
        functions: std::mem::take(&mut st.dep_functions),
        uses_search_path: true,
    };
    let mut plan = Plan {
        kind,
        root,
        subplans: std::mem::take(&mut st.subplans),
        ctes: std::mem::take(&mut st.ctes),
        output,
        param_types: ctx.param_types.clone(),
        view_access: std::mem::take(&mut st.view_access),
        depends_on_role: st.depends_on_role,
        deps,
        unscanned: std::mem::take(&mut st.unscanned),
        partitioned: std::mem::take(&mut st.partitioned),
        catalog_version: ctx.env.snapshot().version(),
    };
    setrefs::finalize(&mut plan)?;
    setrefs::stamp_rows(&mut plan, ctx.env)?;
    setrefs::note_function_deps(&mut plan);
    // A plan also depends on the functions whose bodies it has in place of a call.
    plan.deps.functions.extend(ctx.functions.used.take());
    crate::parallel::parallelize(&st, &mut plan)?;
    Ok(plan)
}

/// Plan a query (SELECT) into its physical root node (steps 3 of the module docs, without
/// finalization). Also used for sub-plans, CTAS sources and INSERT ... SELECT sources.
pub fn plan_query_node(st: &mut PlannerState, q: &BoundQuery) -> Result<PlanNode> {
    plan_query_share(st, q, 0.0)
}

/// [`plan_query_node`] for a query of which only the share `fraction` is read (`Share::fraction`).
pub(crate) fn plan_query_share(st: &mut PlannerState, q: &BoundQuery, fraction: f64) -> Result<PlanNode> {
    // An expression of a node that has not planned its input yet may hold the query.
    let outer = st.wanted.take();
    let mut planned = crate::initplans::charged(st, |st| {
        build::build_query(st, q).and_then(|lp| plan_goal(st, &lp, Goal::part(fraction)))
    });
    st.wanted = outer;
    // PG `subquery_planner`: a plain SELECT with no ORDER BY / GROUP BY / DISTINCT / WINDOW leaves
    // `query_pathkeys` empty, so an incidental index-scan order is not propagated to CTE consumers.
    if let Ok(node) = &mut planned
        && q.order_by.is_empty()
        && let pgarbor_sql::ir::QueryBody::Select(sel) = &q.body
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, pgarbor_sql::ir::DistinctSpec::None)
        && !sel.has_aggs
        && !sel.has_windows
        && sel.windows.is_empty()
    {
        node.ordering.clear();
    }
    planned
}

/// Physical conversion of a logical plan whose rows are all read, in any order (module docs).
pub fn plan_logical(st: &mut PlannerState, lp: &LogicalPlan) -> Result<PlanNode> {
    plan_goal(st, lp, Goal::default())
}

/// The best plan of `lp` for what is above it.
pub(crate) fn plan_goal(st: &mut PlannerState, lp: &LogicalPlan, goal: Goal) -> Result<PlanNode> {
    let fraction = goal.fraction;
    // Mirror PG 18.7 `subquery_planner`: process targetlist sublinks before `query_planner`
    // processes join/scan qual sublinks so `SubPlan` numbering matches PG (`partition_prune:2082`).
    let planned_lp = if let LogicalNode::Project(p) = &lp.node
        && !p.has_srf
        && p.exprs.iter().any(subplan::has_sublink)
        && !sublinks_below(&p.input)
        && has_qual_sublink(&p.input)
    {
        let exprs = at_level(st, lp.level, |st| {
            let mut out = Vec::with_capacity(p.exprs.len());
            for e in &p.exprs {
                if subplan::has_sublink(e) {
                    let e = simplify::simplify_expr(st, e.clone())?;
                    out.push(subplan::process_sublinks_over(st, &p.input.vars, e)?);
                } else {
                    out.push(e.clone());
                }
            }
            Ok(out)
        })?;
        let mut owned = lp.clone();
        if let LogicalNode::Project(p_mut) = &mut owned.node {
            p_mut.exprs = exprs;
        }
        Some(owned)
    } else {
        None
    };
    let rel = crate::upper::paths(st, planned_lp.as_ref().unwrap_or(lp), goal)?;
    let best = Rc::clone(rel.cheapest_part(fraction)?);
    best.build(st)
}

/// Whether a join/scan/filter below a target list has sub-links in its quals.
fn has_qual_sublink(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Join(j) => {
            j.quals.iter().any(subplan::has_sublink)
                || has_qual_sublink(&j.left)
                || has_qual_sublink(&j.right)
        }
        LogicalNode::Scan(s) => s.quals.iter().any(subplan::has_sublink),
        LogicalNode::Filter(f) => f.quals.iter().any(subplan::has_sublink) || has_qual_sublink(&f.input),
        _ => false,
    }
}

/// Do something in the scope of query level `level`.
pub(crate) fn at_level<T>(st: &mut PlannerState, level: u32, step: impl FnOnce(&mut PlannerState) -> Result<T>) -> Result<T> {
    let saved_level = st.cur_level;
    st.cur_level = level;
    // Re-install the WITH scopes that were visible when this level was built.
    let snapshot = st.level_cte_scopes.get(level as usize).cloned();
    let saved_scopes = snapshot.map(|s| std::mem::replace(&mut st.cte_scopes, s));
    let result = step(st);
    if let Some(saved) = saved_scopes {
        st.cte_scopes = saved;
    }
    st.cur_level = saved_level;
    result
}

/// Each path of the input with the target list `p` of `lp` above it.
pub(crate) fn project_paths(st: &mut PlannerState, lp: &LogicalPlan, p: &LogicalProject, input: Rel) -> Result<Rel> {
    // Sub-plans are numbered in the order they are planned: those of a step below, planned as it is made, come first.
    let ahead = !sublinks_below(&p.input);
    let mut costed = Vec::with_capacity(p.exprs.len());
    for e in &p.exprs {
        if ahead && subplan::has_sublink(e) {
            let e = simplify::simplify_expr(st, e.clone())?;
            costed.push(subplan::plan_ahead(st, &p.input.vars, e)?);
        } else {
            costed.push(e.clone());
        }
    }
    if p.has_srf {
        costed = costed.iter().map(|e| crate::srf_cost::above(e, &p.input.vars)).collect();
    }
    // A Sort, Unique or set operation computes nothing, so what is computed above one takes a Result node,
    // which hands every row on once more (PG `create_projection_path`).
    let sorted = matches!(p.input.node, LogicalNode::Sort(_) | LogicalNode::Distinct(_) | LogicalNode::SetOp(_));
    let fresh = sorted && !p.has_srf && p.exprs.iter().any(|e| !p.input.vars.contains(e));
    let target = Rc::new(Target { fresh, costed, exprs: p.exprs.clone(), has_srf: p.has_srf, vars: lp.vars.clone(), out: lp.out.clone() });
    let width = f64::from(cost::output_width(&lp.out));
    input.map_preserve(|path| {
        let mut parts = Vec::with_capacity(path.parts.len());
        for part in &path.parts {
            parts.push(Rc::new(project(st, part, &target)));
        }
        Ok(Path { width, order: map_ordering(&path.order, &p.exprs, &p.exprs), parts, prune: path.prune.clone(), ..project(st, path, &target) })
    })
}

/// Whether grouping or a window below a target list has sub-links of its own still to plan.
fn sublinks_below(lp: &LogicalPlan) -> bool {
    let any = |exprs: &[BoundExpr]| exprs.iter().any(subplan::has_sublink);
    match &lp.node {
        LogicalNode::Aggregate(a) => any(&a.group_exprs) || any(&a.aggrefs) || sublinks_below(&a.input),
        LogicalNode::Window(w) => any(&w.partition_by) || w.order_by.iter().any(|k| subplan::has_sublink(&k.expr)) || any(&lp.vars) || sublinks_below(&w.input),
        LogicalNode::Filter(f) => sublinks_below(&f.input),
        LogicalNode::Sort(s) => sublinks_below(&s.input),
        _ => false,
    }
}

/// `path` with the target list `target`.
fn project(st: &PlannerState, path: &Path, target: &Rc<Target>) -> Path {
    let (rows, added) = if target.has_srf {
        crate::srf_cost::set_projection(st, &target.costed, path.rows)
    } else {
        let handed = if target.fresh { cost::cpu_tuple_cost() * path.rows } else { 0.0 };
        (path.rows, handed + cost::projection_cost(st, &target.costed, path.rows))
    };
    let cost = Cost { total: path.cost.total + added, ..path.cost };
    let target = Rc::clone(target);
    let made = path.above(st, cost, move |st, child| {
        let mut node = project_node(st, child, &target.exprs, target.has_srf)?;
        if node.out.len() != target.out.len() {
            return Err(PgError::internal("projection width does not match its output columns"));
        }
        node.out.clone_from(&target.out);
        // A presence marker is known upwards by its identity column, not by its constant, and the value of a merged
        // sub-query by the column it was.
        if target.vars.iter().zip(&target.exprs).any(|(v, e)| v != e && matches!(v.kind, ExprKind::Column(_))) {
            node.vars.clone_from(&target.vars);
        }
        Ok(node)
    });
    Path { rows, ..made }
}

struct Target {
    /// The list takes a node of its own.
    fresh: bool,
    exprs: Vec<BoundExpr>,
    /// The expressions with their sub-links planned, which is what a row of them costs.
    costed: Vec<BoundExpr>,
    has_srf: bool,
    vars: Vec<BoundExpr>,
    out: Vec<OutCol>,
}

/// Target-list projection (module docs).
fn project_node(st: &mut PlannerState, child: PlanNode, p_exprs: &[BoundExpr], has_srf: bool) -> Result<PlanNode> {
    let mut simplified = Vec::with_capacity(p_exprs.len());
    // Volatile targets that are written alike have each their own value: the Nth of them reads the Nth such column.
    let mut taken: Vec<usize> = Vec::new();
    for e in p_exprs {
        // Junk-column removal and other upper projections reuse computed expressions. In
        // particular, do not plan a second SubLink above a projection that consumed its inputs.
        let places: Vec<usize> = child.vars.iter().enumerate().filter(|(_, v)| *v == e).map(|(i, _)| i).collect();
        let slot = if places.len() > 1 && crate::pushdown::is_volatile(e) {
            let free = places.iter().copied().find(|i| !taken.contains(i));
            taken.extend(free);
            free.or(places.last().copied())
        } else {
            places.first().copied()
        };
        if let Some(slot) = slot {
            simplified.push(BoundExpr::input_ref(slot as u32, e.ty));
        } else {
            let e = simplify::simplify_expr(st, e.clone())?;
            simplified.push(subplan::process_sublinks_over(st, &child.vars, e)?);
        }
    }
    let exprs = simplified;
    // Output names are fixed by the caller (`set_names`); the types are the expression types.
    let outs: Vec<OutCol> = exprs.iter().map(|e| OutCol { name: "?column?".to_string(), ty: e.ty }).collect();
    let width = cost::output_width(&outs);
    // Ordering of the input that survives the projection (keys that are output expressions).
    let ordering = map_ordering(&child.ordering, p_exprs, p_exprs);
    let child_est = child.est;
    // A projection over the one-row `Result` (no input columns) is the `Result` node itself
    // (`SELECT 1`): PG folds the target list into the Result as well.
    let fold = match &child.kind {
        NodeKind::Result(r) if child.out.is_empty() && !has_srf => Some(r.one_time_filter.clone()),
        _ => None,
    };
    let mut node = if let Some(one_time_filter) = fold {
        let est = cost::cost_node("result", 1.0, width, &[])?;
        let mut n = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter, unscanned: Vec::new() }), outs);
        n.est = est;
        n
    } else if has_srf {
        let child = project_inner_srfs(st, child, &exprs);
        let child_est = child.est;
        let (rows, added) = crate::srf_cost::set_projection(st, &exprs, child_est.rows);
        let est = Estimate { rows, total_cost: child_est.total_cost + added, width, ..child_est };
        // What is computed from the results of the calls is projected above them.
        let remaining = exprs.iter().any(|e| crate::srf_cost::makes_set(e, &child.vars));
        let kind = if remaining {
            NodeKind::ProjectSet(Box::new(ProjectSetNode { input: child, exprs }))
        } else {
            NodeKind::Project(Box::new(ProjectNode::new(child, exprs)))
        };
        let mut n = st.new_node(kind, outs);
        n.est = est;
        n
    } else {
        let mut est = cost::cost_node("project", child_est.rows, width, &[child_est])?;
        est.total_cost += cost::projection_cost(st, &exprs, child_est.rows);
        let mut n = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(child, exprs))), outs);
        n.est = est;
        n
    };
    node.vars = p_exprs.to_vec();
    node.ordering = ordering;
    Ok(node)
}

fn is_set_call(e: &BoundExpr) -> bool {
    matches!(&e.kind, ExprKind::FuncCall(f) if f.retset)
}

/// PG `split_pathtarget_at_srfs`: a set-returning call with set-returning calls in its arguments
/// runs over their rows, so each inner level is a `ProjectSet` of its own below. That level passes the
/// input through and computes every call that has no set in its arguments, siblings included. Where an
/// expression computes something from a call's result, the last level is below as well.
fn project_inner_srfs(st: &mut PlannerState, mut input: PlanNode, exprs: &[BoundExpr]) -> PlanNode {
    // The calls of `e` that the rows below do not hold, outermost first. What is inside a part they hold is not
    // one of them; `setrefs` reads that part from its column.
    let open = |e: &BoundExpr, computed: &[BoundExpr]| crate::srf_cost::parts_above(e, computed, is_set_call);
    let over = exprs.iter().any(|e| !is_set_call(e) && !open(e, &input.vars).is_empty());
    let takes_set = |e: &BoundExpr| matches!(&e.kind, ExprKind::FuncCall(f) if f.args.iter().any(BoundExpr::contains_srf));
    loop {
        let calls: Vec<BoundExpr> = exprs.iter().flat_map(|e| open(e, &input.vars)).collect();
        if !over && !calls.iter().any(takes_set) {
            return input;
        }
        let mut ready: Vec<BoundExpr> = Vec::new();
        let mut nested = false;
        for call in calls {
            let waits = matches!(&call.kind, ExprKind::FuncCall(f)
                if f.args.iter().any(|a| crate::srf_cost::makes_set(a, &input.vars)));
            if waits {
                nested = true;
            } else if !ready.contains(&call) {
                ready.push(call);
            }
        }
        if (!nested && !over) || ready.is_empty() {
            return input;
        }
        let mut vars = input.vars.clone();
        let mut list: Vec<BoundExpr> =
            vars.iter().enumerate().map(|(i, v)| BoundExpr::input_ref(i as u32, v.ty)).collect();
        for call in &ready {
            list.push(call.clone());
            vars.push(call.clone());
        }
        let outs: Vec<OutCol> = list.iter().map(|e| OutCol { name: "?column?".to_string(), ty: e.ty }).collect();
        let (rows, added) = crate::srf_cost::set_projection(st, &list, input.est.rows);
        let est = Estimate { rows, total_cost: input.est.total_cost + added, ..input.est };
        let mut node = st.new_node(NodeKind::ProjectSet(Box::new(ProjectSetNode { input, exprs: list })), outs);
        node.est = est;
        node.vars = vars;
        input = node;
    }
}

/// RowDescription columns of a query (module docs).
pub fn output_columns(q: &BoundQuery) -> Vec<ColumnDesc> {
    q.output
        .iter()
        .map(|c| ColumnDesc {
            name: c.name.clone(),
            type_id: c.ty,
            table_oid: c.origin.map(|o| o.table).unwrap_or(0),
            column_attnum: c.origin.map(|o| o.attnum).unwrap_or(0),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Statement output
// ---------------------------------------------------------------------------------------------

/// Result columns of a DML / CTAS statement (`Plan::output`).
fn dml_output(stmt: &BoundStatement) -> Vec<ColumnDesc> {
    match stmt {
        BoundStatement::Insert(ins) => returning_columns(&ins.returning),
        BoundStatement::Update(upd) => returning_columns(&upd.returning),
        BoundStatement::Delete(del) => returning_columns(&del.returning),
        BoundStatement::Merge(m) => returning_columns(&m.returning),
        BoundStatement::CreateView(v) => v
            .spec
            .columns
            .iter()
            .map(|c| ColumnDesc { name: c.name.clone(), type_id: c.type_id, table_oid: 0, column_attnum: 0 })
            .collect(),
        BoundStatement::CreateTableAs(ctas) => ctas
            .table
            .columns
            .iter()
            .map(|c| ColumnDesc { name: c.name.clone(), type_id: c.type_id, table_oid: 0, column_attnum: 0 })
            .collect(),
        _ => Vec::new(),
    }
}

/// RETURNING columns report the table column the binder traced them to, as query outputs do.
fn returning_columns(entries: &[TargetEntry]) -> Vec<ColumnDesc> {
    entries
        .iter()
        .filter(|e| !e.junk)
        .map(|e| ColumnDesc {
            name: e.name.clone(),
            type_id: e.expr.ty,
            table_oid: e.origin.map(|o| o.table).unwrap_or(0),
            column_attnum: e.origin.map(|o| o.attnum).unwrap_or(0),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Logical -> physical
// ---------------------------------------------------------------------------------------------

/// A part of the FROM clause that is planned in one way only. `fraction` of its rows is read (`Goal::fraction`).
pub(crate) fn plan_rows(st: &mut PlannerState, lp: &LogicalPlan, fraction: f64) -> Result<PlanNode> {
    let mut node = match &lp.node {
        LogicalNode::Scan(scan) => return plan_scan(st, lp, scan),
        LogicalNode::Filter(f) => return plan_filter(st, f),
        LogicalNode::Join(j) => join::plan_join(st, j, fraction)?,
        _ => return Err(PgError::internal("not a part of a FROM clause")),
    };
    fill_layout(&mut node, lp);
    Ok(node)
}

/// Leaf scans (module docs, `Scan`).

#[cfg(test)]
#[path = "planner_tests.rs"]
mod tests;
