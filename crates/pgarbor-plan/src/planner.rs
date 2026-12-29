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
use pgarbor_catalog::{CatalogSnapshot, ConstraintKind, Relation};
use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::walk_expr;
use pgarbor_sql::ir::{BoolOp, BoundExpr, BoundQuery, BoundStatement, ExprKind, TargetEntry};
use pgarbor_types::{oids, TypeId};

use std::rc::Rc;

use crate::prune;
use crate::build;
use crate::build_dml;
use crate::context::{ConstraintExclusion, PlanContext, PlannerState};
use crate::cost;
use crate::explain;
use crate::explain_scan;
use crate::index;
use crate::join::{self, MARK_LEVEL};
use crate::logical::{LockedTable, LogicalFilter, LogicalNode, LogicalPlan, LogicalProject, LogicalScan, LogicalSetKind, Policy, ScanSource};
use crate::plan::{
    CteBodyPlan,
    ColumnDesc, CteScan, Estimate, FilterNode, FunctionItem, FunctionScan, JoinType, LockRowsNode, LockTarget, NodeKind, OutCol,
    Plan, PlanKind, PlanNode, ProjectNode, ProjectSetNode, ResultNode, SetOpCmd, SortKeySpec, SubqueryScan, TableRef, TransitionScan, UnscannedRelation, ValuesScan, WorkTableScan,
};
use crate::paths::{Goal, Path, Rel};
use crate::scan_cost::Cost;
use crate::wanted::Equal;
use crate::{narrow, qual_order, setrefs, simplify, subplan, window};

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
fn plan_scan(st: &mut PlannerState, lp: &LogicalPlan, scan: &LogicalScan) -> Result<PlanNode> {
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
                let (var, col) = rowid_slot(scan.rt_index);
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
                    let (var, col) = rowid_slot(scan.rt_index);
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
fn push_into_subquery(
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
fn goes_into(st: &PlannerState, q: &BoundExpr, rt_index: u32, node: &LogicalPlan, keys: Option<&[u32]>, allow_outer: bool) -> bool {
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

/// Check `quals`, which [`goes_into`] allows, in the part `plan` of a sub-select.
fn put_into(st: &mut PlannerState, plan: &mut LogicalPlan, quals: &[BoundExpr]) -> Result<()> {
    pgarbor_common::stack::check()?;
    match &mut plan.node {
        LogicalNode::Sort(sort) => put_into(st, &mut sort.input, quals),
        LogicalNode::Distinct(distinct) => put_into(st, &mut distinct.input, quals),
        LogicalNode::SetOp(s) => {
            put_into(st, &mut s.left, quals)?;
            put_into(st, &mut s.right, quals)
        }
        LogicalNode::Project(project) => {
            let mut values = Vec::with_capacity(quals.len());
            for q in quals {
                let value = q.clone().transform(&mut |e: BoundExpr| {
                    Ok(match &e.kind {
                        ExprKind::Column(c) if c.levels_up == 0 => {
                            usize::try_from(c.attnum - 1).ok().and_then(|i| project.exprs.get(i)).cloned().unwrap_or(e)
                        }
                        _ => e,
                    })
                })?;
                let value = simplify::simplify_expr(st, value)?;
                if !matches!(value.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true))) {
                    values.push(value);
                }
            }
            if values.is_empty() { Ok(()) } else { restrict(st, &mut project.input, values) }
        }
        _ => Err(PgError::internal("a condition cannot go into this part of a sub-select")),
    }
}

/// Put the conditions below the projection and the windows of `plan`, into `HAVING` where it groups.
fn restrict(st: &mut PlannerState, plan: &mut LogicalPlan, quals: Vec<BoundExpr>) -> Result<()> {
    pgarbor_common::stack::check()?;
    match &mut plan.node {
        LogicalNode::Sort(sort) => restrict(st, &mut sort.input, quals),
        LogicalNode::Distinct(distinct) => restrict(st, &mut distinct.input, quals),
        LogicalNode::Project(project) => restrict(st, &mut project.input, quals),
        LogicalNode::Window(window) => restrict(st, &mut window.input, quals),
        LogicalNode::Aggregate(aggregate) => {
            let mut down = Vec::new();
            let mut having = Vec::new();
            for q in quals {
                // A condition on whole grouping expressions holds for every row of its group.
                let rest = q.clone().transform(&mut |e: BoundExpr| {
                    Ok(if aggregate.group_exprs.contains(&e) { BoundExpr::null(e.ty) } else { e })
                })?;
                // GROUPING() is evaluated by the aggregate too: its arguments are indexes, so it is not a column.
                let keys_only = !aggregate.group_exprs.is_empty()
                    && !rest.any(&mut |e| matches!(e.kind, ExprKind::Column(_) | ExprKind::Aggref(_) | ExprKind::Grouping(_)))
                    // PG `subquery_planner` leaves a volatile condition in `HAVING`.
                    && !crate::cte::expr_volatile(&q)
                    && !tells_groups_apart(st, &q, &aggregate.group_exprs)?;
                if keys_only { down.push(q) } else { having.push(q) }
            }
            aggregate.having.extend(having);
            if down.is_empty() {
                return Ok(());
            }
            let input = aggregate.input.clone();
            aggregate.input = crate::pushdown::push_down_quals(st, input, down)?;
            Ok(())
        }
        _ => {
            *plan = crate::pushdown::push_down_quals(st, plan.clone(), quals)?;
            Ok(())
        }
    }
}

/// Whether `q` could differ between values that grouping by `keys` takes as one.
fn tells_groups_apart(st: &PlannerState, q: &BoundExpr, keys: &[BoundExpr]) -> Result<bool> {
    // No column of a query is in this range table entry, which stands for the keys here.
    const KEYS: u32 = u32::MAX;
    let named = q.clone().transform(&mut |e: BoundExpr| {
        Ok(match keys.iter().position(|k| *k == e) {
            Some(i) => {
                let mut column = BoundExpr::column(0, KEYS, i16::try_from(i + 1).unwrap_or(i16::MAX), e.ty);
                column.collation = e.collation;
                column
            }
            None => e,
        })
    })?;
    Ok(crate::same_value::tells_apart(st, &named, &|c| c.levels_up == 0 && c.rt_index == KEYS))
}

/// Each path of the input with the conditions of `f` on its rows.
pub(crate) fn filter_paths(st: &mut PlannerState, f: &LogicalFilter, input: Rel) -> Result<Rel> {
    // The conditions belong to the block of their input, which is not the current one here.
    let level = f.input.level;
    let is_gate = |q: &BoundExpr| {
        let lateral = st.setop_inputs.get(&level) == Some(&true)
            && q.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0));
        !lateral && crate::gating::is_gate(q)
    };
    let per_row = f.quals.iter().filter(|q| !is_gate(q)).map(|q| qual_order::per_row(st.ctx.env, &st.subplans, q)).sum::<f64>() * cost::cpu_operator_cost();
    let mut share = 1.0;
    for q in &f.quals {
        if !is_gate(q) {
            share *= cost::selectivity(q)?;
        }
    }
    let shown: Rc<Vec<BoundExpr>> = Rc::new(f.quals.clone());
    input.map(|path| {
        let cost = Cost { total: path.cost.total + per_row * path.rows, ..path.cost };
        let quals = Rc::clone(&shown);
        let made = path.above(st, cost, move |st, child| filter_node(st, child, &quals, level));
        Ok(Path { rows: path.rows * share, ..made })
    })
}

fn plan_filter(st: &mut PlannerState, f: &LogicalFilter) -> Result<PlanNode> {
    let const_false = is_const_false(&f.quals);
    let saved = const_false.then_some((st.subplans.len(), st.next_plan_num, st.initplan_cost, st.converted.len()));
    let child = plan_logical(st, &f.input)?;
    let node = filter_node(st, child, &f.quals, f.input.level)?;
    if let Some((len, plan_num, init_cost, converted_len)) = saved
        && matches!(&node.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const))
    {
        // PG never plans subplans inside a relation gated away by constant WHERE false (`join:9386`).
        st.subplans.truncate(len);
        st.next_plan_num = plan_num;
        st.initplan_cost = init_cost;
        st.converted.truncate(converted_len);
    }
    Ok(node)
}

fn filter_node(st: &mut PlannerState, child: PlanNode, f_quals: &[BoundExpr], level: u32) -> Result<PlanNode> {
    let mut quals = Vec::with_capacity(f_quals.len());
    for q in f_quals {
        quals.push(subplan::process_sublinks_over(st, &child.vars, q.clone())?);
    }
    let predicate = match qual_order::filter(st, quals) {
        Some(p) => p,
        None => return Ok(child),
    };
    let mut inner = &child;
    while let NodeKind::Project(p) = &inner.kind {
        if p.shown.is_some() || p.scan.as_ref().is_some_and(|s| !s.merged) {
            break;
        }
        inner = &p.input;
    }
    let is_relation = matches!(
        inner.kind,
        NodeKind::SeqScan(_)
            | NodeKind::NestedLoop(_)
            | NodeKind::HashJoin(_)
            | NodeKind::MergeJoin(_)
            | NodeKind::Append(_)
            | NodeKind::CteScan(_)
    ) || matches!(
        &inner.kind,
        NodeKind::Project(p) if p.scan.is_some()
    );
    if is_relation && is_const_false(std::slice::from_ref(&predicate)) {
        return Ok(dummy_result(st, child));
    }
    // A condition pushed into a member of an appendrel reads the lateral row as any other of its conditions does.
    let lateral = st.setop_inputs.get(&level) == Some(&true)
        && predicate.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0));
    let gate = !lateral && crate::gating::is_gate(&predicate);
    // PG `create_gating_plan` / `clausesel.c`: a pseudoconstant condition passes all rows or none,
    // so it keeps the input's row estimate and costs no more than the plan below it.
    let est = match gate {
        true => child.est,
        false => cost::cost_node("filter", child.est.rows * cost::selectivity(&predicate)?, child.est.width, &[child.est])?,
    };
    // PG `create_gating_plan` puts no `Result` above a trivial one: the gate becomes its own.
    let mut child = child;
    // A plan that has no rows stays as it is: PG asks its dummy relation nothing else.
    if let NodeKind::Result(r) = &child.kind
        && r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const) && is_const_false(std::slice::from_ref(&predicate)) {
            return Ok(child);
        }
    if let NodeKind::Result(r) = &mut child.kind
        && gate
    {
        match r.one_time_filter.take() {
            None => r.one_time_filter = Some(predicate),
            Some(existing) if existing.is_false_const() => {
                r.one_time_filter = Some(existing);
                return Ok(child);
            }
            Some(existing) => {
                let mut conjuncts = Vec::new();
                for part in [predicate, existing] {
                    match part.kind {
                        ExprKind::Bool(b) if b.op == BoolOp::And => conjuncts.extend(b.args),
                        _ => conjuncts.push(part),
                    }
                }
                r.one_time_filter = Some(BoundExpr::and_all(conjuncts));
            }
        }
        child.est = est;
        return Ok(child);
    }
    if let NodeKind::Filter(f) = &mut child.kind
        && gate
        && f.gate
    {
        let existing = std::mem::replace(&mut f.predicate, BoundExpr::bool_const(true));
        let mut conjuncts = Vec::new();
        for part in [predicate, existing] {
            match part.kind {
                ExprKind::Bool(b) if b.op == BoolOp::And => conjuncts.extend(b.args),
                _ => conjuncts.push(part),
            }
        }
        f.predicate = BoundExpr::and_all(conjuncts);
        child.est = est;
        return Ok(child);
    }
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let out = child.out.clone();
    let mut node = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: child, predicate, gate })), out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// The collapsed form `simplify_quals` gives a qual list that can never be TRUE.
/// The row security conditions of a table scan, and all its conditions with these first, ready to be evaluated.
pub(crate) fn scan_conditions(st: &mut PlannerState, level: u32, scan: &LogicalScan) -> Result<(Vec<Policy>, Vec<BoundExpr>)> {
    let mut quals = scan.quals.clone();
    // `level` is the query level of the scan.
    if judged_by_own_columns(st, level, scan) {
        drop_null_tests(st, scan, &mut quals);
    }
    let mut policies = scan.policies.clone();
    for p in &mut policies {
        p.qual = subplan::process_sublinks(st, p.qual.clone())?;
    }
    if let ScanSource::Table { table, .. } = &scan.source
        && let Some(rel) = st.ctx.env.snapshot().relation(table.oid) {
            quals = quals.into_iter().map(|q| qual_order::without_own_collations(rel, scan.rt_index, q)).collect::<Result<_>>()?;
        }
    let quals = subplan::process_sublinks_in(st, quals)?;
    let mut quals = qual_order::equalities_last(st.ctx.env, !policies.is_empty(), quals);
    for p in &mut policies {
        if p.merged
            && let Some(pos) = quals.iter().position(|q| *q == p.qual) {
                quals.remove(pos);
            }
        p.merged = true;
    }
    let mut all: Vec<BoundExpr> = policies.iter().map(|p| p.qual.clone()).collect();
    all.extend(quals);
    if let Some(never) = all.iter().find(|q| is_const_false(std::slice::from_ref(q))) {
        return Ok((Vec::new(), vec![never.clone()]));
    }
    // `constraint_exclusion = on` looks at every table, not only at the members of an inheritance tree.
    if let ScanSource::Table { table, .. } = &scan.source {
        let entry = (st.current_level(), scan.rt_index);
        if st.ctx.options.constraint_exclusion == ConstraintExclusion::On && !st.is_inherit_scan(entry.0, entry.1) && !st.append_rels.contains_key(&entry) {
            let env = st.ctx.env;
            if let Some(rel) = env.snapshot().relation(table.oid)
                && crate::inherit::excluded(st, rel, scan.rt_index, &all, true)? {
                    return Ok((Vec::new(), vec![BoundExpr::bool_const(false)]));
                }
        }
    }
    Ok((policies, all))
}

/// Decide the tests for NULL among the conditions of a table scan that ask about a column that cannot be NULL
/// (PG `restriction_is_always_true`, `restriction_is_always_false`).
pub(crate) fn drop_null_tests(st: &PlannerState, scan: &LogicalScan, quals: &mut Vec<BoundExpr>) {
    let ScanSource::Table { table, is_virtual: false } = &scan.source else { return };
    decide_null_tests(st, &[(scan.rt_index, table.oid)], quals);
}

/// Whether the NOT NULL columns of the scanned table hold for every row of the scan. The members of an inheritance
/// tree may disagree with their parent, so theirs are judged one by one. Those of a partitioned table go by the
/// parent's constraints (PG `var_is_nonnullable`), which vouch for the partitions even where one has its own NOT VALID.
fn judged_by_own_columns(st: &PlannerState, level: u32, scan: &LogicalScan) -> bool {
    let partitioned = match &scan.source {
        ScanSource::Table { table, .. } => st.ctx.env.snapshot().is_partitioned(table.oid),
        _ => false,
    };
    partitioned || !st.is_inherit_scan(level, scan.rt_index)
}

/// The same for the conditions of a join. A column that a join below may null-extend can be NULL here, and a table
/// that stands for its inheritance tree is judged by its members alone.
pub(crate) fn drop_join_null_tests(st: &PlannerState, left: &LogicalPlan, right: &LogicalPlan, quals: &mut Vec<BoundExpr>) {
    let mut tables = Vec::new();
    collect_never_nulled(st, left, &mut tables);
    collect_never_nulled(st, right, &mut tables);
    decide_null_tests(st, &tables, quals);
}

fn collect_never_nulled(st: &PlannerState, plan: &LogicalPlan, out: &mut Vec<(u32, pgarbor_common::Oid)>) {
    match &plan.node {
        LogicalNode::Scan(scan) => {
            if let ScanSource::Table { table, is_virtual: false } = &scan.source
                && judged_by_own_columns(st, plan.level, scan) {
                    out.push((scan.rt_index, table.oid));
                }
        }
        LogicalNode::Join(j) => {
            if matches!(j.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) {
                collect_never_nulled(st, &j.left, out);
            }
            if matches!(j.join_type, JoinType::Inner | JoinType::Right) {
                collect_never_nulled(st, &j.right, out);
            }
        }
        LogicalNode::Filter(f) => collect_never_nulled(st, &f.input, out),
        _ => {}
    }
}

/// The columns of `rel` that no row has NULL in. A NOT NULL constraint that is NOT VALID says nothing about the rows that
/// were there before it (PG `ATTNULLABLE_VALID`).
pub(crate) fn not_null_columns<'a>(snap: &'a CatalogSnapshot, rel: &'a Relation) -> impl Iterator<Item = i16> + 'a {
    let unproven: Vec<i16> = snap
        .constraints_of(rel.oid)
        .into_iter()
        .filter(|c| c.kind == ConstraintKind::NotNull && !c.validated)
        .flat_map(|c| c.columns.iter().copied())
        .collect();
    rel.columns.iter().filter(move |c| c.not_null && !unproven.contains(&c.attnum)).map(|c| c.attnum)
}

pub(crate) fn decide_null_tests(st: &PlannerState, tables: &[(u32, pgarbor_common::Oid)], quals: &mut Vec<BoundExpr>) {
    let never_null = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => tables.iter().any(|&(rt, oid)| {
            let snap = st.ctx.env.snapshot();
            c.rt_index == rt
                && snap.relation(oid).is_some_and(|rel| {
                    c.attnum < 0 || not_null_columns(snap, rel).any(|attnum| attnum == c.attnum)
                })
        }),
        _ => false,
    };
    // What the condition is in every row, if that is known.
    let decided = |q: &BoundExpr| match &q.kind {
        ExprKind::NullTest(t) if !t.row_semantics && never_null(&t.arg) => Some(!t.is_null),
        _ => None,
    };
    let any = |q: &BoundExpr, value: bool| match &q.kind {
        ExprKind::Bool(b) if b.op == BoolOp::Or && value => b.args.iter().any(|a| decided(a) == Some(true)),
        ExprKind::Bool(b) if b.op == BoolOp::Or => b.args.iter().all(|a| decided(a) == Some(false)),
        _ => decided(q) == Some(value),
    };
    if quals.iter().any(|q| any(q, false)) {
        *quals = vec![BoundExpr::bool_const(false)];
    } else {
        quals.retain(|q| !any(q, true));
    }
}

pub(crate) fn is_const_false(quals: &[BoundExpr]) -> bool {
    matches!(quals, [q] if q.is_false_const() || q.is_null_const())
}

/// PostgreSQL's dummy relation: a `Result` with `One-Time Filter: false` that keeps the replaced
/// node's output layout, so the nodes above resolve their columns as before.
pub(crate) fn dummy_result(st: &mut PlannerState, node: PlanNode) -> PlanNode {
    crate::unscanned::require_scans(st, &node);
    let exprs: Vec<BoundExpr> = node.out.iter().map(|c| BoundExpr::null(c.ty)).collect();
    let mut unscanned = Vec::new();
    unscanned_relations(&node, &mut unscanned);
    let kind = NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned });
    let level = node.vars_level();
    let mut dummy = st.new_node(kind, node.out);
    dummy.level = level;
    dummy.vars = node.vars;
    dummy.est.rows = 0.0;
    dummy.est.width = node.est.width;
    dummy
}

/// The relations the scans under `node` would have opened.
pub(crate) fn unscanned_relations(node: &PlanNode, out: &mut Vec<UnscannedRelation>) {
    let scan = |table: &TableRef, is_virtual| UnscannedRelation { table: table.clone(), is_virtual };
    match &node.kind {
        NodeKind::SeqScan(n) => out.push(scan(&n.table, false)),
        NodeKind::IndexScan(n) => out.push(scan(&n.table, false)),
        NodeKind::BitmapHeapScan(n) => out.push(scan(&n.table, false)),
        NodeKind::VirtualScan(n) => out.push(scan(&n.table, true)),
        NodeKind::ForeignScan(n) => out.push(scan(&n.table, false)),
        NodeKind::Result(n) => out.extend(n.unscanned.iter().cloned()),
        _ => {}
    }
    node.children().into_iter().for_each(|child| unscanned_relations(child, out));
}

/// `FOR UPDATE` / `FOR SHARE`: the input is passed through; each locked table's rowid slot is located
/// in the input layout.
pub(crate) fn lock_rows_node(st: &mut PlannerState, tables: &[LockedTable], child: PlanNode) -> Result<PlanNode> {
    let mut targets = Vec::with_capacity(tables.len());
    for LockedTable { table, rt_index, strength, wait, check_as } in tables {
        // A foreign row has no identity, and its wrapper takes no lock (PG `ROW_MARK_COPY`).
        if st.ctx.env.snapshot().relation(*table).is_some_and(|r| r.kind == pgarbor_catalog::RelKind::ForeignTable) {
            continue;
        }
        // A row of `pg_class` is known by its `oid`, its first column.
        let found = if *table == crate::build::PG_CLASS {
            let oid = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(c) if c.rt_index == *rt_index && c.attnum == 1);
            child.vars.iter().position(oid).map(|slot| slot as u32)
        } else {
            find_rowid_slot(&child, *rt_index)
        };
        match found {
            Some(rowid_slot) => {
                let system = crate::build_dml::target_system(&child.vars, 0, *rt_index);
                let inherited = st.is_inherit_scan(st.cur_level, *rt_index);
                let start = match *table {
                    crate::build::PG_CLASS => rowid_slot,
                    _ => first_column_slot(st, &child, *table, rowid_slot)?,
                };
                targets.push(LockTarget {
                    table_oid: *table,
                    rowid_slot,
                    start,
                    system,
                    inherited,
                    strength: *strength,
                    wait: *wait,
                    check_as: *check_as,
                });
            }
            None => {
                return Err(PgError::internal(format!(
                    "row identity of range entry {rt_index} is not available for row locking"
                )))
            }
        }
    }
    let est = child.est;
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let out = child.out.clone();
    let kind = NodeKind::LockRows(Box::new(LockRowsNode {
        input: child,
        targets,
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// The slot of a locked table's first column: its columns, then perhaps system columns, come before the row identity.
fn first_column_slot(st: &PlannerState, node: &PlanNode, table: pgarbor_common::Oid, rowid_slot: u32) -> Result<u32> {
    let columns = st.ctx.env.snapshot().relation(table).map(|r| r.columns.len());
    let before = node.vars.get(..rowid_slot as usize).unwrap_or_default();
    let system = |v: &&BoundExpr| matches!(&v.kind, ExprKind::Column(c) if (-6..0).contains(&c.attnum));
    columns
        .and_then(|n| before.len().checked_sub(n + before.iter().rev().take_while(system).count()))
        .and_then(|slot| u32::try_from(slot).ok())
        .ok_or_else(|| PgError::internal(format!("columns of table {table} are not available for row locking")))
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Output width estimate of a node with `lp`'s slots using catalog lengths where available.
fn width_of(lp: &LogicalPlan) -> u32 {
    cost::output_width(&lp.out)
}

/// Estimated rows of a leaf scan after its (processed) quals.
fn scan_rows(st: &PlannerState, scan: &LogicalScan, quals: &[BoundExpr]) -> Result<f64> {
    let tuples = cost::table_rows(st, scan)?;
    let mut rows = tuples;
    for q in quals {
        rows *= match uncounted_equality(st, scan, q, tuples) {
            Some(share) => share,
            None => cost::selectivity(q)?,
        };
    }
    Ok(rows.round().max(1.0))
}

/// The share of `column = value` or `column <> value` over a column nothing counted: PostgreSQL's
/// `get_variable_numdistinct` takes each row of a relation with fewer than `DEFAULT_NUM_DISTINCT` (200) rows,
/// and each row of a VALUES list, to hold its own value. `None` leaves the defaults.
fn uncounted_equality(st: &PlannerState, scan: &LogicalScan, q: &BoundExpr, tuples: f64) -> Option<f64> {
    let ExprKind::Op(o) = &q.kind else { return None };
    let [a, b] = o.args.as_slice() else { return None };
    let column = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && e.ty.oid != oids::BOOL);
    let applies = match &scan.source {
        ScanSource::Values { .. } => true,
        // PostgreSQL follows a CTE's column into its query, to the statistics of a table if it comes from one
        // (`examine_simple_variable`): only a VALUES list is known to have none.
        ScanSource::Cte { cte_id } => tuples < 200.0 && st.ctes.get(*cte_id as usize).is_some_and(|c| {
            matches!(&c.body, CteBodyPlan::Query(p) if matches!(p.kind, NodeKind::ValuesScan(_)))
        }),
        ScanSource::Function { .. } => tuples < 200.0,
        _ => false,
    };
    let other = match (column(a), column(b)) {
        (true, false) => b,
        (false, true) => a,
        _ => return None,
    };
    if !applies || !matches!(other.kind, ExprKind::Const(_) | ExprKind::Param(_)) {
        return None;
    }
    let one = 1.0 / tuples.max(1.0);
    match o.op.name.as_str() {
        "=" => Some(one),
        "<>" => Some(1.0 - one),
        _ => None,
    }
}

/// A leaf scan node that reads its own rows (layout and bind-time vars from `lp`), with the quals
/// already stored in `kind`.
/// The name of range table entry `rt_index` of the query level being planned.
fn range_alias(st: &PlannerState, rt_index: u32) -> String {
    let names = st.range_names.get(st.cur_level as usize);
    let entry = names.and_then(|names| names.get((rt_index as usize).checked_sub(1)?));
    entry.map(|(alias, _)| alias.clone()).unwrap_or_default()
}

fn scan_node(st: &PlannerState, lp: &LogicalPlan, kind: NodeKind, shape: &str, rows: f64) -> Result<PlanNode> {
    let est = cost::cost_node(shape, rows, width_of(lp), &[])?;
    let mut node = st.new_node(kind, lp.out.clone());
    node.vars = lp.vars.clone();
    node.est = est;
    Ok(node)
}

/// A scan of rows that no table holds (PostgreSQL `cost_functionscan`, `cost_valuesscan`, `cost_ctescan`):
/// `once` is paid before the first row, `fetch` and the conditions for each row read.
fn rows_node(st: &PlannerState, scan: &LogicalScan, lp: &LogicalPlan, kind: NodeKind, rows: f64, fetch: f64, once: f64) -> Result<PlanNode> {
    let mut node = scan_node(st, lp, kind, "result", rows)?;
    let test = scan.quals.iter().map(|q| qual_order::per_row(st.ctx.env, &st.subplans, q)).sum::<f64>();
    let tuples = cost::table_rows(st, scan)?;
    node.est.startup_cost = once;
    // Summed in PostgreSQL's order, so that a cost that ends in a half prints alike.
    let each = if fetch > cost::cpu_tuple_cost() * 1.5 { cost::cpu_tuple_cost() + (cost::cpu_tuple_cost() + test * cost::cpu_operator_cost()) } else { fetch + test * cost::cpu_operator_cost() };
    node.est.total_cost = once + tuples * each;
    Ok(node)
}

/// Fill the layout of a node built by another module when it left it empty.
fn fill_layout(node: &mut PlanNode, lp: &LogicalPlan) {
    if node.vars.is_empty() {
        node.vars = lp.vars.clone();
    }
    if node.out.is_empty() {
        node.out = lp.out.clone();
    }
}

/// Keys of `keys` (over the input's terms) that are some `exprs[i]`, rewritten to `outs[i]`. The result
/// is the longest prefix whose keys all survive the projection.
fn map_ordering(keys: &[SortKeySpec], exprs: &[BoundExpr], outs: &[BoundExpr]) -> Vec<SortKeySpec> {
    let mut result = Vec::new();
    for key in keys {
        let mapped = exprs.iter().position(|e| key.orders(e)).and_then(|i| outs.get(i));
        match mapped {
            Some(out) => {
                let mut k = key.clone();
                k.expr = out.clone();
                result.push(k);
            }
            None => break,
        }
    }
    result
}

/// The rowid slot of range entry `rt` in the output row of `node`, if `node` exposes it.
/// Scans with rowids put it after the table's columns; joins concatenate outer ++ inner (only the outer side survives
/// Semi/Anti joins); row-preserving nodes pass it through.
fn find_rowid_slot(node: &PlanNode, rt: u32) -> Option<u32> {
    let rowid_scan = match &node.kind {
        NodeKind::SeqScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::ForeignScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::IndexScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::BitmapHeapScan(s) => s.with_rowid.then_some(s.system.len()),
        _ => None,
    };
    if let Some(after) = rowid_scan {
        let of_rt = matches!(node.vars.first().map(|v| &v.kind), Some(ExprKind::Column(c)) if c.levels_up == 0 && c.rt_index == rt);
        if !of_rt {
            return None;
        }
        return node.width().checked_sub(1 + after).map(|w| w as u32);
    }
    match &node.kind {
        NodeKind::Filter(_)
        | NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Distinct(_)
        | NodeKind::LockRows(_)
        | NodeKind::BindCtes(_)
        | NodeKind::Memoize(_)
        | NodeKind::Materialize(_) => node.children().first().and_then(|c| find_rowid_slot(c, rt)),
        NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
            let join_type = match &node.kind {
                NodeKind::NestedLoop(j) => j.join_type,
                NodeKind::HashJoin(j) => j.join_type,
                NodeKind::MergeJoin(j) => j.join_type,
                _ => return None,
            };
            let children = node.children();
            if children.len() != 2 {
                return None;
            }
            let outer = children[0];
            if let Some(slot) = find_rowid_slot(outer, rt) {
                return Some(slot);
            }
            if matches!(join_type, JoinType::Semi | JoinType::Anti) {
                return None;
            }
            find_rowid_slot(children[1], rt).map(|slot| slot + outer.width() as u32)
        }
        // The `Project` that puts the sides of a swapped join back in order, and the members of an inheritance tree
        // (`Result` if there is none), whose rows are all in the layout of their parent.
        NodeKind::Project(_) | NodeKind::Append(_) | NodeKind::Result(_) => node
            .vars
            .iter()
            .position(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == ROWID_ATTNUM))
            .and_then(|slot| u32::try_from(slot).ok()),
        _ => None,
    }
}

/// `call`, a function in FROM, with its arguments folded as PG's `eval_const_expressions` folds them. The call itself
/// is left alone: it returns the rows.
fn simplify_arguments(st: &mut PlannerState, mut call: BoundExpr) -> Result<BoundExpr> {
    let arguments: Vec<&mut BoundExpr> = match &mut call.kind {
        ExprKind::FuncCall(f) => f.args.iter_mut().collect(),
        ExprKind::JsonTable(t) => std::iter::once(&mut t.context).chain(t.passing.iter_mut().map(|(_, value)| value)).collect(),
        _ => Vec::new(),
    };
    for argument in arguments {
        *argument = crate::simplify::simplify_expr(st, argument.clone())?;
    }
    Ok(call)
}

#[cfg(test)]
mod tests {

    use pgarbor_catalog::testing;
    use pgarbor_catalog::CatalogEnv;
    use pgarbor_common::{PgError, Result, SqlState};
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_sql::{bind, parse_one, BindContext, BindOutput, BindSession};
    use pgarbor_types::{IoConfig, TypeId};

    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{NodeKind, PlanKind};

    fn bind_sql(env: &CatalogEnv, sql: &str) -> Result<BindOutput> {
        let raw = parse_one(sql)?;
        let bind_ctx = BindContext {
            env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        bind(&raw, &bind_ctx)
    }

    fn plan_ctx(env: &CatalogEnv) -> PlanContext<'_> {
        PlanContext {
            env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        }
    }

    #[test]
    fn select_one_plans_result_node() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let bound = bind_sql(&env, "select 1")?;
        let plan = crate::plan(&bound.statement, &plan_ctx(&env))?;
        assert_eq!(plan.kind, PlanKind::Select);
        assert!(matches!(plan.root.kind, NodeKind::Result(_)));
        assert_eq!(plan.output.len(), 1);
        assert_eq!(plan.output[0].name, "?column?");
        assert_eq!(plan.output[0].type_id, TypeId::INT4);
        assert_eq!(plan.output[0].column_attnum, 0);
        assert_eq!(plan.catalog_version, env.snapshot().version());
        Ok(())
    }

    #[test]
    fn utility_statement_is_not_plannable() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let err = crate::plan(&BoundStatement::Empty, &plan_ctx(&env))
            .err()
            .ok_or_else(|| PgError::internal("expected a planning error"))?;
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(err.message, "statement is not plannable");
        Ok(())
    }

    #[test]
    fn filter_order_limit_plans_over_a_table() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let ddl = bind_sql(&env, "create table t (a int4)")?;
        let spec = match ddl.statement {
            BoundStatement::CreateTable(spec) => spec,
            _ => return Err(PgError::internal("expected CREATE TABLE")),
        };
        let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let bound = bind_sql(&env, "select a from t where a > 1 order by a limit 3")?;
        let plan = crate::plan(&bound.statement, &plan_ctx(&env))?;
        assert_eq!(plan.kind, PlanKind::Select);
        assert_eq!(plan.output.len(), 1);
        assert_eq!(plan.output[0].name, "a");
        assert_eq!(plan.output[0].column_attnum, 1);
        assert!(!plan.deps.relations.is_empty());
        Ok(())
    }

    #[test]
    fn filter_node_merges_nested_one_time_gates() -> Result<()> {
        use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = plan_ctx(&env);
        let mut st = crate::context::PlannerState::new(&ctx);
        let inner = BoundExpr::new(ExprKind::Param(0), TypeId::BOOL);
        let outer = BoundExpr::new(ExprKind::Param(1), TypeId::BOOL);
        let result = st.new_node(
            super::NodeKind::Result(super::ResultNode {
                exprs: vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)],
                one_time_filter: Some(inner),
                unscanned: Vec::new(),
            }),
            vec![crate::plan::OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
        );
        let merged = super::filter_node(&mut st, result, &[outer], 0)?;
        let super::NodeKind::Result(r) = &merged.kind else {
            panic!("expected single merged Result, got {:?}", merged.kind);
        };
        let Some(ExprKind::Bool(b)) = r.one_time_filter.as_ref().map(|e| &e.kind) else {
            panic!("expected merged AND one_time_filter, got {:?}", r.one_time_filter);
        };
        assert_eq!(b.op, BoolOp::And);
        assert_eq!(b.args.len(), 2);
        Ok(())
    }

    #[test]
    fn cte_scan_propagates_body_ordering_only_when_requested() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut cur_env = env;
        for sql in [
            "create table tenk_like (unique1 int4)",
            "create index tenk_like_unique1 on tenk_like (unique1)",
        ] {
            let bound = bind_sql(&cur_env, sql)?;
            let (_res, next) = testing::run(&mut kv, &cur_env, |t| match &bound.statement {
                BoundStatement::CreateTable(spec) => t.create_table(spec).map(|_| ()),
                BoundStatement::CreateIndex(spec) => t.create_index(spec).map(|_| ()),
                _ => Ok(()),
            })?;
            cur_env = next;
        }
        let ctx = PlanContext {
            options: PlanOptions {
                for_explain: false,
                enable_hashjoin: false,
                enable_nestloop: false,
                enable_hashagg: false,
                ..PlanOptions::default()
            },
            ..plan_ctx(&cur_env)
        };
        let bound_ordered = bind_sql(
            &cur_env,
            "with x as materialized (select unique1 from tenk_like b order by unique1) select count(*) from tenk_like a where unique1 in (select * from x)",
        )?;
        let mut st_ord = crate::context::PlannerState::new(&ctx);
        let BoundStatement::Query(q_ord) = &bound_ordered.statement else {
            return Err(PgError::internal("expected query"));
        };
        let lp_ord = crate::build::build_query(&mut st_ord, q_ord)?;
        assert!(
            matches!(&st_ord.ctes[0].body, super::CteBodyPlan::Query(body) if !body.ordering.is_empty()),
            "ordered CTE body should retain ordering"
        );
        let cte_scan_ord = super::plan_scan(
            &mut st_ord,
            &crate::logical::LogicalPlan {
                node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                    rt_index: 2,
                    source: crate::logical::ScanSource::Cte { cte_id: 0 },
                    quals: Vec::new(),
                    with_rowid: false,
                    system: Vec::new(),
                    policies: Vec::new(),
                    reads: None,
                })),
                vars: vec![pgarbor_sql::ir::BoundExpr::column(0, 2, 1, TypeId::INT4)],
                out: vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
                rels: vec![2],
                level: 0,
            },
            &crate::logical::LogicalScan {
                rt_index: 2,
                source: crate::logical::ScanSource::Cte { cte_id: 0 },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            },
        )?;
        assert_eq!(cte_scan_ord.ordering.len(), 1, "CTE Scan must inherit body ordering");
        assert!(matches!(&cte_scan_ord.ordering[0].expr.kind, pgarbor_sql::ir::ExprKind::Column(c) if c.rt_index == 2 && c.attnum == 1));
        let _ = lp_ord;

        let bound_plain = bind_sql(
            &cur_env,
            "with x as materialized (select unique1 from tenk_like b) select count(*) from tenk_like a where unique1 in (select * from x)",
        )?;
        let mut st_plain = crate::context::PlannerState::new(&ctx);
        let BoundStatement::Query(q_plain) = &bound_plain.statement else {
            return Err(PgError::internal("expected query"));
        };
        let _ = crate::build::build_query(&mut st_plain, q_plain)?;
        assert!(
            matches!(&st_plain.ctes[0].body, super::CteBodyPlan::Query(body) if body.ordering.is_empty()),
            "unordered plain SELECT CTE body should not expose incidental ordering"
        );
        Ok(())
    }

    #[test]
    fn goes_into_refuses_lateral_mark_level_quals() -> Result<()> {
        use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = plan_ctx(&env);
        let mut st = crate::context::PlannerState::new(&ctx);
        let mut child_scan = crate::logical::LogicalPlan {
            node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 1,
                source: crate::logical::ScanSource::Values { rows: vec![vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)]] },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            out: vec![crate::plan::OutCol { name: "two".to_string(), ty: TypeId::INT4 }],
            rels: vec![1],
            level: 1,
        };
        child_scan = crate::logical::LogicalPlan {
            node: crate::logical::LogicalNode::Project(Box::new(crate::logical::LogicalProject {
                input: child_scan,
                exprs: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
                n_visible: 1,
                has_srf: false,
            })),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            out: vec![crate::plan::OutCol { name: "two".to_string(), ty: TypeId::INT4 }],
            rels: vec![1],
            level: 1,
        };
        let gt = OpRef {
            op: 521,
            proc: 147,
            name: ">".to_string(),
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let outer_col = BoundExpr::column(crate::join::MARK_LEVEL, 1, 1, TypeId::INT4);
        let inner_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let lateral_qual = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: gt.clone(), args: vec![outer_col, inner_col.clone()] })), TypeId::BOOL);
        let local_qual = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: gt, args: vec![inner_col, BoundExpr::constant(pgarbor_types::Datum::Int4(0), TypeId::INT4)] })),
            TypeId::BOOL,
        );
        assert!(!super::goes_into(&st, &lateral_qual, 2, &child_scan, None, false));
        assert!(super::goes_into(&st, &local_qual, 2, &child_scan, None, false));
        let mut quals = vec![lateral_qual.clone(), local_qual];
        let restricted = super::push_into_subquery(&mut st, (0, 2), &mut quals, &child_scan)?;
        assert!(restricted.is_some());
        assert_eq!(quals, vec![lateral_qual], "lateral join qual must stay on Subquery Scan");
        Ok(())
    }

    fn find_values_scan(node: &crate::plan::PlanNode) -> Option<&crate::plan::ValuesScan> {
        match &node.kind {
            NodeKind::ValuesScan(v) => Some(v),
            _ => node.children().into_iter().find_map(find_values_scan),
        }
    }

    fn bind_sql_with_params(env: &CatalogEnv, sql: &str, declared_params: Vec<TypeId>) -> Result<BindOutput> {
        let raw = parse_one(sql)?;
        let bind_ctx = BindContext {
            env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params,
            transform_null_equals: false,
        };
        bind(&raw, &bind_ctx)
    }

    fn plan_ctx_with_params(env: &CatalogEnv, param_types: Vec<TypeId>) -> PlanContext<'_> {
        PlanContext {
            env,
            param_types,
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        }
    }

    #[test]
    fn values_scan_all_const_classification_and_explain_parity() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let ddl = bind_sql(&env, "create table b_bulk (id int4, val text)")?;
        let spec = match ddl.statement {
            BoundStatement::CreateTable(spec) => spec,
            _ => return Err(PgError::internal("expected CREATE TABLE")),
        };
        let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;

        // Backward compatibility: ValuesScan::new defaults all_const to false.
        let compat = crate::plan::ValuesScan::new(Vec::new(), None);
        assert!(!compat.all_const);

        // Pure constant INSERT ... VALUES -> all_const = true.
        let bound_const = bind_sql(&env, "insert into b_bulk (id, val) values (1, 'a'), (2, 'b')")?;
        let plan_const = crate::plan(&bound_const.statement, &plan_ctx(&env))?;
        let vs_const = find_values_scan(&plan_const.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(vs_const.all_const, "pure constant INSERT VALUES must set all_const = true");

        // Constant-foldable expression (1 + 2) -> folds to Const -> all_const = true.
        let bound_fold = bind_sql(&env, "insert into b_bulk (id, val) values (1 + 2, 'a'), (4, 'b')")?;
        let plan_fold = crate::plan(&bound_fold.statement, &plan_ctx(&env))?;
        let vs_fold = find_values_scan(&plan_fold.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(vs_fold.all_const, "constant-folded INSERT VALUES must set all_const = true");

        // Volatile call -> all_const = false.
        let bound_vol = bind_sql(&env, "insert into b_bulk (id, val) values (1, 'a'), (2, random()::text)")?;
        let plan_vol = crate::plan(&bound_vol.statement, &plan_ctx(&env))?;
        let vs_vol = find_values_scan(&plan_vol.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(!vs_vol.all_const, "volatile call must set all_const = false");

        // Param -> all_const = false.
        let bound_param = bind_sql_with_params(&env, "insert into b_bulk (id, val) values ($1, 'a'), (2, 'b')", vec![TypeId::INT4])?;
        let plan_param = crate::plan(&bound_param.statement, &plan_ctx_with_params(&env, vec![TypeId::INT4]))?;
        let vs_param = find_values_scan(&plan_param.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(!vs_param.all_const, "Param must set all_const = false");

        // SubPlan -> all_const = false.
        let bound_sub = bind_sql(&env, "insert into b_bulk (id, val) values ((select 1), 'a'), (2, 'b')")?;
        let plan_sub = crate::plan(&bound_sub.statement, &plan_ctx(&env))?;
        let vs_sub = find_values_scan(&plan_sub.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(!vs_sub.all_const, "SubPlan must set all_const = false");

        // regclass constant -> all_const = false and records relation dependency.
        let ddl_reg = bind_sql(&env, "create table reg_t (r regclass)")?;
        let spec_reg = match ddl_reg.statement {
            BoundStatement::CreateTable(spec) => spec,
            _ => return Err(PgError::internal("expected CREATE TABLE")),
        };
        let (_res_reg, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec_reg).map(|_| ()))?;
        let b_bulk_oid = match &bound_const.statement {
            BoundStatement::Insert(ins) => ins.target.oid,
            _ => return Err(PgError::internal("expected INSERT")),
        };
        let bound_reg = bind_sql(&env, "insert into reg_t (r) values ('reg_t'::regclass), ('b_bulk'::regclass)")?;
        let plan_reg = crate::plan(&bound_reg.statement, &plan_ctx(&env))?;
        let vs_reg = find_values_scan(&plan_reg.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(!vs_reg.all_const, "regclass constants must set all_const = false so deps are recorded");
        assert!(plan_reg.deps.relations.contains(&b_bulk_oid), "regclass constant must record referenced relation dep");

        // SELECT FROM VALUES: pure const with WHERE filter keeps all_const = true and finalizes filter.
        let bound_sel_const = bind_sql(&env, "select id, val from (values (1, 'a'), (2, 'b')) as v(id, val) where id > 1")?;
        let plan_sel_const = crate::plan(&bound_sel_const.statement, &plan_ctx(&env))?;
        let vs_sel_const = find_values_scan(&plan_sel_const.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(vs_sel_const.all_const);
        assert!(vs_sel_const.filter.is_some(), "VALUES filter must still be preserved");

        // SELECT FROM VALUES: correlated Var -> all_const = false.
        let bound_var = bind_sql(&env, "select b.id from b_bulk b join lateral (select x from (values (b.id), (2)) as v(x)) s on true")?;
        let plan_var = crate::plan(&bound_var.statement, &plan_ctx(&env))?;
        let vs_var = find_values_scan(&plan_var.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(!vs_var.all_const, "correlated Var in VALUES must set all_const = false");

        // SELECT FROM VALUES: non-const expression / Param / SubPlan -> all_const = false.
        let bound_expr = bind_sql(&env, "select x from (values (1), (random()::int4)) as v(x)")?;
        let plan_expr = crate::plan(&bound_expr.statement, &plan_ctx(&env))?;
        let vs_expr = find_values_scan(&plan_expr.root)
            .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
        assert!(!vs_expr.all_const);

        // EXPLAIN (VERBOSE, COSTS ON) matches identically with all_const = true vs all_const = false.
        let mut explain_ctx = plan_ctx(&env);
        explain_ctx.options.for_explain = true;
        let mut plan_fast = crate::plan(&bound_const.statement, &explain_ctx)?;
        let mut plan_slow = plan_fast.clone();
        if let NodeKind::ModifyTable(m) = &mut plan_slow.root.kind {
            if let NodeKind::ValuesScan(vs) = &mut m.input.kind {
                assert!(vs.all_const);
                vs.all_const = false;
            }
        }
        let explain_opts = pgarbor_sql::ir::ExplainOptions {
            verbose: true,
            costs: true,
            ..pgarbor_sql::ir::ExplainOptions::default()
        };
        let session = crate::explain_fmt::ExplainSession {
            planner: PlanOptions::default(),
            settings: Vec::new(),
            query_id: None,
            planning: crate::explain_fmt::PlanningUsage::default(),
            io_timing: false,
        };
        let out_fast = crate::explain_plan(&plan_fast, &explain_opts, &session)?;
        let out_slow = crate::explain_plan(&plan_slow, &explain_opts, &session)?;
        assert_eq!(out_fast, out_slow, "EXPLAIN (VERBOSE, COSTS ON) must match identically");
        // Also ensure plan_fast itself is unchanged and valid.
        if let NodeKind::ModifyTable(m) = &mut plan_fast.root.kind {
            assert!(matches!(&m.input.kind, NodeKind::ValuesScan(vs) if vs.all_const));
        }

        // Same EXPLAIN check for SELECT FROM VALUES with filter.
        let plan_sel_fast = crate::plan(&bound_sel_const.statement, &explain_ctx)?;
        let mut plan_sel_slow = plan_sel_fast.clone();
        if let NodeKind::ValuesScan(vs) = &mut plan_sel_slow.root.kind {
            assert!(vs.all_const);
            vs.all_const = false;
        }
        let sel_out_fast = crate::explain_plan(&plan_sel_fast, &explain_opts, &session)?;
        let sel_out_slow = crate::explain_plan(&plan_sel_slow, &explain_opts, &session)?;
        assert_eq!(sel_out_fast, sel_out_slow, "SELECT VALUES EXPLAIN (VERBOSE, COSTS ON) must match identically");
        Ok(())
    }

    #[test]
    fn sampled_catalog_skips_relation_deps() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let bound = bind_sql(&env, "SELECT * FROM pg_class TABLESAMPLE SYSTEM(10)")?;
        let plan = crate::plan(&bound.statement, &plan_ctx(&env))?;
        assert!(plan.deps.relations.is_empty(), "sampled system catalog must not record catalog OID in plan.deps.relations");
        Ok(())
    }

    #[test]
    #[ignore]
    fn bench_bulk_insert_50k_values_plan() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let ddl = bind_sql(&env, "create table b_bulk (id int4, val text)")?;
        let spec = match ddl.statement {
            BoundStatement::CreateTable(spec) => spec,
            _ => return Err(PgError::internal("expected CREATE TABLE")),
        };
        let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let bound = bind_sql(&env, "insert into b_bulk (id, val) values (1, 'v1')")?;
        let mut ins = match bound.statement {
            BoundStatement::Insert(ins) => ins,
            _ => return Err(PgError::internal("expected INSERT")),
        };
        let rows: Vec<Vec<pgarbor_sql::ir::BoundExpr>> = (1..=50_000i32)
            .map(|i| {
                vec![
                    pgarbor_sql::ir::BoundExpr::constant(pgarbor_types::Datum::Int4(i), TypeId::INT4),
                    pgarbor_sql::ir::BoundExpr::constant(pgarbor_types::Datum::Text(format!("v{i}")), TypeId::TEXT),
                ]
            })
            .collect();
        let mut clone_times = Vec::with_capacity(9);
        for _ in 0..9 {
            let t0 = std::time::Instant::now();
            let c = rows.to_vec();
            clone_times.push(t0.elapsed().as_secs_f64() * 1000.0);
            drop(c);
        }
        clone_times.sort_by(f64::total_cmp);

        ins.source = pgarbor_sql::ir::InsertSource::Values(rows);
        let stmt = BoundStatement::Insert(ins);
        // Warmup
        let _ = crate::plan(&stmt, &plan_ctx(&env))?;
        let mut times = Vec::with_capacity(9);
        let mut plan_only_times = Vec::with_capacity(9);
        let mut drop_times = Vec::with_capacity(9);
        for _ in 0..9 {
            let t0 = std::time::Instant::now();
            let p = crate::plan(&stmt, &plan_ctx(&env))?;
            let t1 = std::time::Instant::now();
            drop(p);
            let t2 = std::time::Instant::now();
            plan_only_times.push((t1 - t0).as_secs_f64() * 1000.0);
            drop_times.push((t2 - t1).as_secs_f64() * 1000.0);
            times.push((t2 - t0).as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        plan_only_times.sort_by(f64::total_cmp);
        drop_times.sort_by(f64::total_cmp);
        let mut explain_ctx = plan_ctx(&env);
        explain_ctx.options.for_explain = true;
        let _ = crate::plan(&stmt, &explain_ctx)?;
        let mut etimes = Vec::with_capacity(9);
        for _ in 0..9 {
            let t0 = std::time::Instant::now();
            let _ = crate::plan(&stmt, &explain_ctx)?;
            etimes.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        etimes.sort_by(f64::total_cmp);
        eprintln!("rows.to_vec() floor (no drop): median={:.3} ms", clone_times[4]);
        eprintln!("AFTER plan 50k INSERT (plan only): median={:.3} ms (min={:.3} max={:.3})", plan_only_times[4], plan_only_times[0], plan_only_times[8]);
        eprintln!("AFTER plan 50k INSERT (drop only): median={:.3} ms", drop_times[4]);
        eprintln!("AFTER plan 50k INSERT (plan+drop): median={:.3} ms (min={:.3} max={:.3})", times[4], times[0], times[8]);
        eprintln!("AFTER plan 50k INSERT (for_explain=true, plan+drop): median={:.3} ms (min={:.3} max={:.3})", etimes[4], etimes[0], etimes[8]);
        Ok(())
    }
}
