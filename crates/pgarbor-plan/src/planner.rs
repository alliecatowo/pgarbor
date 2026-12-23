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
//! * `Join` -> `join::plan_join`; `Filter` -> `Filter` node (sub-links processed); `Aggregate` ->
//!   `agg::plan_aggregate`; `Window` -> `window::plan_window`; `Project` -> [`plan_project`]; `Sort` ->
//!   `sort_limit::plan_sort` (the parent `Limit` passes top-N); `Limit` -> `sort_limit::plan_limit`;
//!   `Distinct` -> `sort_limit::plan_distinct`; `SetOp` -> `setop::plan_setop`; `LockRows` ->
//!   `LockRows` node.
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
use pgarbor_common::{PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoolOp, BoundExpr, BoundQuery, BoundStatement, ExprKind, FrameBound, FrameExclusion, FrameUnits, OpExpr, OpRef, TargetEntry};
use pgarbor_types::resolve::oper::resolve_builtin_operator;
use pgarbor_types::TypeId;

use crate::prune;
use crate::agg;
use crate::build;
use crate::build_dml;
use crate::context::{PlanContext, PlannerState};
use crate::cost;
use crate::explain;
use crate::explain_scan;
use crate::index;
use crate::join;
use crate::logical::{LockedTable, LogicalFilter, LogicalLockRows, LogicalNode, LogicalPlan, LogicalProject, LogicalScan, LogicalWindow, Policy, ScanSource};
use crate::plan::{
    ColumnDesc, CteScan, FilterNode, FunctionItem, FunctionScan, JoinType, LockRowsNode, LockTarget, NodeKind, OutCol,
    Plan, PlanKind, PlanNode, ProjectNode, ProjectSetNode, ResultNode, SortKeySpec, SubqueryScan, TableRef, TransitionScan, UnscannedRelation, ValuesScan, WorkTableScan,
};
use crate::wanted::{Share, Then, Wanted};
use crate::{narrow, qual_order, setop, setrefs, simplify, sort_limit, subplan, window};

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
    let mut st = PlannerState::new(ctx);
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
            let (root, kind) = build_dml::plan_dml_statement(&mut st, stmt)?;
            let output = dml_output(stmt);
            (root, kind, output)
        }
        _ => return Err(PgError::internal("statement is not plannable")),
    };
    narrow::cut_plan(&mut st, &mut root)?;
    if ctx.options.cursor_scroll && !root.supports_backward_scan() {
        root = crate::join::materialized(&st, root)?;
    }
    if ctx.options.for_explain {
        if let Some(values) = &ctx.options.start_params {
            prune::prune_at_start(ctx.env, &mut root, &mut prune::Parameters { ctx, values })?;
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
    setrefs::note_function_deps(&mut plan);
    // A plan also depends on the functions whose bodies it has in place of a call.
    plan.deps.functions.extend(ctx.functions.used.take());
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
    let planned = build::build_query(st, q).and_then(|lp| {
        st.wanted = Some(Wanted::some(Share { fraction, ..Share::default() }));
        plan_logical(st, &lp)
    });
    st.wanted = outer;
    planned
}

/// Physical conversion of a logical plan (module docs).
pub fn plan_logical(st: &mut PlannerState, lp: &LogicalPlan) -> Result<PlanNode> {
    pgarbor_common::stack::check()?;
    let saved_level = st.cur_level;
    st.cur_level = lp.level;
    // Re-install the WITH scopes that were visible when this level was built.
    let snapshot = st.level_cte_scopes.get(lp.level as usize).cloned();
    let saved_scopes = snapshot.map(|s| std::mem::replace(&mut st.cte_scopes, s));
    let result = plan_logical_node(st, lp);
    if let Some(saved) = saved_scopes {
        st.cte_scopes = saved;
    }
    st.cur_level = saved_level;
    result
}

/// Target-list projection (module docs).
pub fn plan_project(st: &mut PlannerState, p: &LogicalProject) -> Result<PlanNode> {
    let child = plan_logical(st, &p.input)?;
    let mut simplified = Vec::with_capacity(p.exprs.len());
    for e in &p.exprs {
        // Junk-column removal and other upper projections reuse computed expressions. In
        // particular, do not plan a second SubLink above a projection that consumed its inputs.
        if let Some(slot) = child.vars.iter().position(|v| v == e) {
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
    let ordering = map_ordering(&child.ordering, &p.exprs, &p.exprs);
    let child_est = child.est;
    // A projection over the one-row `Result` (no input columns) is the `Result` node itself
    // (`SELECT 1`): PG folds the target list into the Result as well.
    let fold = match &child.kind {
        NodeKind::Result(r) if child.out.is_empty() && !p.has_srf => Some(r.one_time_filter.clone()),
        _ => None,
    };
    let mut node = if let Some(one_time_filter) = fold {
        let est = cost::cost_node("result", 1.0, width, &[])?;
        let mut n = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter, unscanned: Vec::new() }), outs);
        n.est = est;
        n
    } else if p.has_srf {
        let child = project_inner_srfs(st, child, &exprs);
        let child_est = child.est;
        let est = cost::cost_node("project", child_est.rows, width, &[child_est])?;
        let mut n = st.new_node(NodeKind::ProjectSet(Box::new(ProjectSetNode { input: child, exprs })), outs);
        n.est = est;
        n
    } else {
        let mut est = cost::cost_node("project", child_est.rows, width, &[child_est])?;
        est.total_cost += cost::projection_cost(st, &exprs, child_est.rows);
        let mut n = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(child, exprs))), outs);
        n.est = est;
        n
    };
    node.vars = p.exprs.clone();
    node.ordering = ordering;
    Ok(node)
}

/// PG `split_pathtarget_at_srfs`: a set-returning call with set-returning calls in its arguments
/// runs over their rows, so each inner level is a `ProjectSet` of its own below. That level passes the
/// input through and computes every call that has no set in its arguments, siblings included.
fn project_inner_srfs(st: &mut PlannerState, mut input: PlanNode, exprs: &[BoundExpr]) -> PlanNode {
    let is_srf = |e: &BoundExpr| matches!(&e.kind, ExprKind::FuncCall(f) if f.retset);
    let takes_set = |e: &BoundExpr| match &e.kind {
        ExprKind::FuncCall(f) => f.retset && f.args.iter().any(BoundExpr::contains_srf),
        _ => false,
    };
    // Calls already computed below, which no longer count as sets above.
    let mut done: Vec<BoundExpr> = Vec::new();
    loop {
        let mut ready: Vec<BoundExpr> = Vec::new();
        let mut nested = false;
        let mut visit = |e: &BoundExpr| {
            if is_srf(e) && !done.contains(e) {
                let waits = match &e.kind {
                    ExprKind::FuncCall(f) => {
                        f.args.iter().any(|a| a.any(&mut |n| is_srf(n) && !done.contains(n)))
                    }
                    _ => false,
                };
                if waits {
                    nested = true;
                } else if !ready.contains(e) {
                    ready.push(e.clone());
                }
            }
            false
        };
        if !exprs.iter().any(|e| e.any(&mut |n| takes_set(n) && !done.contains(n))) {
            return input;
        }
        for e in exprs {
            e.any(&mut visit);
        }
        if !nested || ready.is_empty() {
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
        let est = input.est;
        let mut node = st.new_node(NodeKind::ProjectSet(Box::new(ProjectSetNode { input, exprs: list })), outs);
        node.est = est;
        node.vars = vars;
        input = node;
        done.extend(ready);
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

fn plan_logical_node(st: &mut PlannerState, lp: &LogicalPlan) -> Result<PlanNode> {
    let wanted = st.wanted.take();
    // The first rows of a join with nothing left to sort come sooner from some joins than from others.
    let share = wanted.as_ref().filter(|w| w.keys.is_empty() && matches!(w.then, Then::Read(_))).map(Wanted::share).unwrap_or_default();
    let passes_on = match &lp.node {
        LogicalNode::Project(p) => !p.has_srf,
        LogicalNode::Scan(_) | LogicalNode::Aggregate(_) | LogicalNode::Sort(_) => true,
        LogicalNode::Limit(_) | LogicalNode::Distinct(_) | LogicalNode::LockRows(_) | LogicalNode::BindCtes(_) => true,
        LogicalNode::Join(_) | LogicalNode::Filter(_) | LogicalNode::Window(_) | LogicalNode::SetOp(_) => false,
    };
    if matches!(lp.node, LogicalNode::Join(_) | LogicalNode::Filter(_)) {
        if let Some(node) = crate::partitionwise::plan(st, lp, wanted.as_ref())? {
            return Ok(node);
        }
        if let Some(mut node) = crate::joins::plan(st, lp, wanted.as_ref().unwrap_or(&Wanted::default()))? {
            fill_layout(&mut node, lp);
            return Ok(node);
        }
    }
    if passes_on {
        st.wanted = wanted;
    } else if let Some(Wanted { keys, .. }) = wanted.filter(|_| matches!(lp.node, LogicalNode::Project(_))) {
        // How many rows a set-returning function makes of one is not known.
        st.wanted = Some(Wanted { keys, ..Wanted::default() });
    }
    match &lp.node {
        LogicalNode::Scan(scan) => plan_scan(st, lp, scan),
        LogicalNode::Join(j) => {
            let mut node = join::plan_join(st, j, share)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::Filter(f) => plan_filter(st, f),
        LogicalNode::Aggregate(a) => {
            let mut node = agg::plan_aggregate(st, a)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::Window(w) => {
            let mut node = window::plan_window(st, w)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::Project(p) => {
            let mut node = plan_project(st, p)?;
            set_names(&mut node, lp)?;
            // A presence marker is known upwards by its identity column, not by its constant.
            if matches!(lp.vars.last().map(|v| &v.kind), Some(ExprKind::Column(c)) if c.attnum == -6) {
                node.vars = lp.vars.clone();
            }
            Ok(node)
        }
        LogicalNode::Sort(s) => {
            let share = st.wanted.take().map_or_else(Share::default, |w| w.share());
            let mut node = sort_limit::plan_sort(st, s, share, None)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::Limit(l) => {
            let mut node = sort_limit::plan_limit(st, l)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::Distinct(d) => {
            let mut node = sort_limit::plan_distinct(st, d)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::SetOp(s) => {
            let mut node = setop::plan_setop(st, s)?;
            fill_layout(&mut node, lp);
            Ok(node)
        }
        LogicalNode::LockRows(l) => plan_lock_rows(st, l),
        LogicalNode::BindCtes(b) => crate::cte::plan_bind_ctes(st, b),
    }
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
                ScanSource::Sample { table, .. } => (table, false),
                _ => return Err(PgError::internal("not a base table scan")),
            };
            if !is_virtual && st.is_inherit_scan(lp.level, scan.rt_index) {
                let mut inherited = scan.clone();
                inherited.source = source.clone();
                return crate::inherit::plan_inherited_scan(st, lp, &inherited, table, wanted.loops);
            }
            if !is_virtual {
                st.note_relation(table.oid)?;
            }
            let (policies, quals) = scan_conditions(st, scan)?;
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
            // A relation that is provably empty is never scanned. Row-identity scans (DML, row locks)
            // keep their scan: the nodes above locate the table through it.
            if never && !scan.with_rowid {
                node = dummy_result(st, node);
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
        ScanSource::Subquery(child_lp) => plan_subquery_scan(st, lp, scan, child_lp),
        ScanSource::Function { funcs, with_ordinality } => {
            let mut items = Vec::with_capacity(funcs.len());
            for f in funcs {
                let expr = subplan::process_sublinks(st, f.expr.clone())?;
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
            scan_node(st, lp, kind, "function", rows)
        }
        ScanSource::Values { rows } => {
            let mut cells = Vec::with_capacity(rows.len());
            for row in rows {
                cells.push(subplan::process_sublinks_in(st, row.clone())?);
            }
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let est_rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::ValuesScan(ValuesScan { rows: cells, filter: qual_order::filter(st, quals) });
            scan_node(st, lp, kind, "values", est_rows)
        }
        ScanSource::Cte { cte_id } => {
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::CteScan(CteScan { cte_id: *cte_id, alias: range_alias(st, scan.rt_index), filter: qual_order::filter(st, quals) });
            scan_node(st, lp, kind, "seqscan", rows)
        }
        ScanSource::WorkTable { cte_id } => {
            let quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
            let rows = scan_rows(st, scan, &quals)?;
            let kind = NodeKind::WorkTableScan(WorkTableScan { cte_id: *cte_id, alias: range_alias(st, scan.rt_index), filter: qual_order::filter(st, quals) });
            scan_node(st, lp, kind, "seqscan", rows)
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

/// Sub-query in FROM: the child plan under a pass-through projection (module docs).
fn plan_subquery_scan(st: &mut PlannerState, lp: &LogicalPlan, scan: &LogicalScan, child_lp: &LogicalPlan) -> Result<PlanNode> {
    let mut scan_quals = scan.quals.clone();
    let narrowed = push_below_locks(st, scan.rt_index, &mut scan_quals, child_lp)?;
    let child_lp = narrowed.as_ref().unwrap_or(child_lp);
    let restricted = push_into_subquery(st, (lp.level, scan.rt_index), &mut scan_quals, child_lp)?;
    let child_lp = restricted.as_ref().unwrap_or(child_lp);
    let mut child = plan_logical(st, child_lp)?;
    apply_run_conditions(st, scan.rt_index, &mut scan_quals, child_lp, &mut child)?;
    if child.vars.len() != child.width() || child.vars.len() != lp.out.len() {
        return Err(PgError::internal("sub-query plan output does not match its range entry"));
    }
    let child_exprs = child.vars.clone();
    let child_est = child.est;
    let child_ordering = child.ordering.clone();
    let outs: Vec<BoundExpr> = lp
        .out
        .iter()
        .enumerate()
        .map(|(i, c)| BoundExpr::column(0, scan.rt_index, (i + 1) as i16, c.ty))
        .collect();
    let ordering = map_ordering(&child_ordering, &child_exprs, &outs);
    let mut est = cost::cost_node("project", child_est.rows, width_of(lp), &[child_est])?;
    est.total_cost += cost::projection_cost(st, &child_exprs, child_est.rows);
    let width = match &child.kind {
        NodeKind::Project(p) if explain::drops_junk(&child) => p.input.width(),
        _ => child.width() + usize::from(explain_scan::keys_left_out(&child)),
    };
    let merged = st.merged_levels.contains(&child_lp.level) && !st.barrier_scans.contains(&(lp.level, scan.rt_index));
    let boundary = SubqueryScan { level: lp.level, rt_index: scan.rt_index, width, merged, whole: false };
    let mut projection = ProjectNode::new(child, child_exprs);
    projection.scan = Some(Box::new(boundary));
    let kind = NodeKind::Project(Box::new(projection));
    let mut node = st.new_node(kind, lp.out.clone());
    // The projection's expressions are the child's (its own level's) terms.
    node.level = child_lp.level;
    node.vars = outs;
    node.ordering = ordering;
    node.est = est;

    // Quals pushed onto the sub-query scan (outer WHERE on its columns) apply on top of the projection.
    // They are terms of this level, as the columns of the projection are.
    let quals = subplan::process_sublinks_in(st, scan_quals)?;
    let predicate = match qual_order::filter(st, quals) {
        Some(p) => p,
        None => return Ok(node),
    };
    let rows = node.est.rows * cost::selectivity(&predicate)?;
    let f_est = cost::cost_node("filter", rows, node.est.width, &[node.est])?;
    let (vars, ordering, out, level) = (node.vars.clone(), node.ordering.clone(), node.out.clone(), lp.level);
    let mut filtered = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: node, predicate, run_condition: false })), out);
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
/// window partitions by, below `DISTINCT ON` only on its keys. Takes those that can move from `quals`; `None` when there
/// are none.
fn push_into_subquery(
    st: &mut PlannerState,
    scan: (u32, u32),
    quals: &mut Vec<BoundExpr>,
    child: &LogicalPlan,
) -> Result<Option<LogicalPlan>> {
    // The columns that a condition may read: all of them, unless a node on the way down allows only some.
    let mut node = child;
    let mut keys: Option<&[u32]> = None;
    let project = loop {
        match &node.node {
            LogicalNode::Sort(sort) => node = &sort.input,
            LogicalNode::Distinct(distinct) => {
                if distinct.on {
                    keys = Some(&distinct.key_slots);
                }
                node = &distinct.input;
            }
            LogicalNode::Project(project) => break project,
            _ => return Ok(None),
        }
    };
    let mut partitions: Vec<&[BoundExpr]> = Vec::new();
    let mut below = &project.input;
    while let LogicalNode::Window(window) = &below.node {
        partitions.push(&window.partition_by);
        below = &window.input;
    }
    // Grouping sets put NULLs into the columns they group by, which the condition has to see.
    if matches!(&below.node, LogicalNode::Aggregate(aggregate) if aggregate.grouping_sets.is_some()) {
        return Ok(None);
    }
    let env = st.ctx.env;
    let barrier = st.barrier_scans.contains(&scan);
    let movable = |q: &BoundExpr| {
        let fixed = |e: &BoundExpr| {
            let ExprKind::Column(c) = &e.kind else { return false };
            let slot = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1));
            let Some((slot, value)) = slot.and_then(|i| project.exprs.get(i).map(|value| (i, value))) else { return true };
            c.levels_up != 0
                || c.rt_index != scan.1
                || value.contains_sublink()
                || value.contains_srf()
                || crate::cte::expr_volatile(value)
                || keys.is_some_and(|keys| !keys.iter().any(|k| *k as usize == slot))
                || partitions.iter().any(|by| !by.contains(value))
        };
        q.any(&mut |e| matches!(e.kind, ExprKind::Column(_)))
            && (!barrier || qual_order::leakproof(env, q))
            && !q.contains_sublink()
            && !crate::cte::expr_volatile(q)
            && !q.any(&mut |e| fixed(e))
    };
    let (down, rest): (Vec<_>, Vec<_>) = std::mem::take(quals).into_iter().partition(movable);
    *quals = rest;
    if down.is_empty() {
        return Ok(None);
    }
    let mut values = Vec::with_capacity(down.len());
    for q in down {
        values.push(q.transform(&mut |e: BoundExpr| {
            Ok(match &e.kind {
                ExprKind::Column(c) => usize::try_from(c.attnum - 1).ok().and_then(|i| project.exprs.get(i)).cloned().unwrap_or(e),
                _ => e,
            })
        })?);
    }
    let mut restricted = child.clone();
    restrict(st, &mut restricted, values)?;
    Ok(Some(restricted))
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
                let keys_only = !aggregate.group_exprs.is_empty()
                    && !rest.any(&mut |e| matches!(e.kind, ExprKind::Column(_) | ExprKind::Aggref(_)));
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

/// Conditions that compare a window function's result with a constant in the direction in which the function moves
/// become the run condition of its `WindowAgg` (PG `find_window_run_conditions`): once false it stays so for the rest of
/// the partition. Only the topmost `WindowAgg` takes them here, where the condition can filter its rows.
fn apply_run_conditions(
    st: &mut PlannerState,
    rt_index: u32,
    quals: &mut Vec<BoundExpr>,
    logical: &LogicalPlan,
    plan: &mut PlanNode,
) -> Result<()> {
    let LogicalNode::Project(project) = &logical.node else { return Ok(()) };
    let LogicalNode::Window(window) = &project.input.node else { return Ok(()) };
    let NodeKind::Project(targets) = &mut plan.kind else { return Ok(()) };
    if !matches!(targets.input.kind, NodeKind::WindowAgg(_)) {
        return Ok(());
    }
    let mut run = Vec::new();
    let mut kept = Vec::with_capacity(quals.len());
    for q in std::mem::take(quals) {
        match run_condition(st, rt_index, project, window, &q)? {
            Some((condition, decides)) => {
                run.push(condition);
                if !decides {
                    kept.push(q);
                }
            }
            None => kept.push(q),
        }
    }
    *quals = kept;
    let Some(predicate) = qual_order::filter(st, run) else { return Ok(()) };
    let input = targets.input.clone();
    let (vars, ordering, out, level, est) = (input.vars.clone(), input.ordering.clone(), input.out.clone(), input.level, input.est);
    let filter = FilterNode { input, predicate, run_condition: true };
    let mut node = st.new_node(NodeKind::Filter(Box::new(filter)), out);
    (node.level, node.vars, node.ordering, node.est) = (level, vars, ordering, est);
    targets.input = node;
    Ok(())
}

/// Whether a count over a frame with this exclusion still moves one way: leaving rows out can lower it again, except
/// that one row at most is taken from a count of every row.
fn counts_on(exclusion: FrameExclusion, every_row: bool) -> bool {
    exclusion == FrameExclusion::NoOthers || (exclusion == FrameExclusion::CurrentRow && every_row)
}

/// The run condition that `q` gives, and whether it says all that `q` says.
fn run_condition(
    st: &PlannerState,
    rt_index: u32,
    project: &LogicalProject,
    window: &LogicalWindow,
    q: &BoundExpr,
) -> Result<Option<(BoundExpr, bool)>> {
    let ExprKind::Op(op) = &q.kind else { return Ok(None) };
    let [left, right] = op.args.as_slice() else { return Ok(None) };
    if !matches!(op.op.name.as_str(), "<" | "<=" | "=" | ">=" | ">") || op.op.op >= FIRST_NORMAL_OID {
        return Ok(None);
    }
    let value = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt_index => {
            let slot = usize::try_from(c.attnum).ok()?.checked_sub(1)?;
            project.exprs.get(slot).filter(|value| window.funcs.contains(value))
        }
        _ => None,
    };
    let constant = |e: &BoundExpr| matches!(e.kind, ExprKind::Const(_) | ExprKind::Param(_));
    let (call, on_left) = match (value(left), value(right)) {
        (Some(call), None) if constant(right) => (call, true),
        (None, Some(call)) if constant(left) => (call, false),
        _ => return Ok(None),
    };
    let ExprKind::WindowFunc(wf) = &call.kind else { return Ok(None) };
    let volatile = wf.args.iter().chain(wf.filter.as_deref()).any(crate::cte::expr_volatile);
    if wf.func >= FIRST_NORMAL_OID || volatile {
        return Ok(None);
    }
    let (rises, falls) = match wf.name.as_str() {
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" | "ntile" if !wf.is_agg => (true, false),
        "count" if wf.is_agg && wf.args.iter().any(BoundExpr::contains_sublink) => return Ok(None),
        // Rows left out of the frame can lower a count again, except where every row counts.
        "count" if wf.is_agg && !counts_on(window.exclusion, wf.star && wf.filter.is_none()) => {
            return Ok(None);
        }
        "count" if wf.is_agg && window.order_by.is_empty() && window.units != FrameUnits::Rows => (true, true),
        "count" if wf.is_agg => (
            matches!(window.start, FrameBound::UnboundedPreceding),
            matches!(window.end, FrameBound::UnboundedFollowing),
        ),
        _ => return Ok(None),
    };
    let mut args = vec![left.clone(), right.clone()];
    if let Some(arg) = args.get_mut(usize::from(!on_left)) {
        *arg = call.clone();
    }
    let condition = |op: OpRef, args| BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op, args })), ..q.clone() };
    if rises && falls {
        return Ok(Some((condition(op.op.clone(), args), true)));
    }
    // Written with the function on the left: whether the condition bounds it from above.
    let above = match op.op.name.as_str() {
        "<" | "<=" => Some(on_left),
        ">" | ">=" => Some(!on_left),
        _ => None,
    };
    match above {
        Some(above) if (above && rises) || (!above && falls) => Ok(Some((condition(op.op.clone(), args), true))),
        Some(_) => Ok(None),
        None => {
            // An equality stops the window where the function has passed the value.
            let name = if rises == on_left { "<=" } else { ">=" };
            let (Some(left), Some(right)) = (args.first().map(|a| a.ty.oid), args.get(1).map(|a| a.ty.oid)) else {
                return Ok(None);
            };
            let found = resolve_builtin_operator(st.ctx.env, name, Some(left), right)?;
            if found.left != Some(left) || found.right != right {
                return Ok(None);
            }
            let bound = OpRef { op: found.oid, proc: found.proc, name: name.to_string(), ..op.op.clone() };
            Ok(Some((condition(bound, args), false)))
        }
    }
}

/// Residual filter (module docs, `Filter`).
fn plan_filter(st: &mut PlannerState, f: &LogicalFilter) -> Result<PlanNode> {
    let child = plan_logical(st, &f.input)?;
    let mut quals = Vec::with_capacity(f.quals.len());
    for q in &f.quals {
        quals.push(subplan::process_sublinks_over(st, &child.vars, q.clone())?);
    }
    let predicate = match qual_order::filter(st, quals) {
        Some(p) => p,
        None => return Ok(child),
    };
    let is_relation = matches!(
        child.kind,
        NodeKind::SeqScan(_) | NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) | NodeKind::Append(_)
    );
    if is_relation && is_const_false(std::slice::from_ref(&predicate)) {
        return Ok(dummy_result(st, child));
    }
    let rows = child.est.rows * cost::selectivity(&predicate)?;
    let est = cost::cost_node("filter", rows, child.est.width, &[child.est])?;
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let out = child.out.clone();
    let mut node = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: child, predicate, run_condition: false })), out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// The collapsed form `simplify_quals` gives a qual list that can never be TRUE.
/// The row security conditions of a table scan, and all its conditions with these first, ready to be evaluated.
pub(crate) fn scan_conditions(st: &mut PlannerState, scan: &LogicalScan) -> Result<(Vec<Policy>, Vec<BoundExpr>)> {
    let mut quals = scan.quals.clone();
    // The members of an inheritance tree may disagree on what cannot be NULL.
    if !st.is_inherit_scan(st.current_level(), scan.rt_index) {
        drop_null_tests(st, scan, &mut quals);
    }
    let mut policies = scan.policies.clone();
    for p in &mut policies {
        p.qual = subplan::process_sublinks(st, p.qual.clone())?;
    }
    if let ScanSource::Table { table, .. } = &scan.source {
        if let Some(rel) = st.ctx.env.snapshot().relation(table.oid) {
            quals = quals.into_iter().map(|q| qual_order::without_own_collations(rel, scan.rt_index, q)).collect::<Result<_>>()?;
        }
    }
    let quals = subplan::process_sublinks_in(st, quals)?;
    let quals = qual_order::equalities_last(st.ctx.env, !policies.is_empty(), quals);
    let mut all: Vec<BoundExpr> = policies.iter().map(|p| p.qual.clone()).collect();
    all.extend(quals.into_iter().filter(|q| !policies.iter().any(|p| p.qual == *q)));
    if let Some(never) = all.iter().find(|q| is_const_false(std::slice::from_ref(q))) {
        return Ok((Vec::new(), vec![never.clone()]));
    }
    Ok((policies, all))
}

/// Decide the tests for NULL among the conditions of a table scan that ask about a column that cannot be NULL
/// (PG `restriction_is_always_true`, `restriction_is_always_false`).
pub(crate) fn drop_null_tests(st: &PlannerState, scan: &LogicalScan, quals: &mut Vec<BoundExpr>) {
    let ScanSource::Table { table, is_virtual: false } = &scan.source else { return };
    decide_null_tests(st, &[(scan.rt_index, table.oid)], quals);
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
            if let ScanSource::Table { table, is_virtual: false } = &scan.source {
                if !st.is_inherit_scan(st.current_level(), scan.rt_index) {
                    out.push((scan.rt_index, table.oid));
                }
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

pub(crate) fn decide_null_tests(st: &PlannerState, tables: &[(u32, pgarbor_common::Oid)], quals: &mut Vec<BoundExpr>) {
    let never_null = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => tables.iter().any(|&(rt, oid)| {
            c.rt_index == rt
                && st.ctx.env.snapshot().relation(oid).is_some_and(|rel| {
                    c.attnum < 0 || rel.columns.iter().any(|k| k.attnum == c.attnum && k.not_null)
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
    let mut dummy = st.new_node(kind, node.out);
    dummy.level = node.level;
    dummy.vars = node.vars;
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
        NodeKind::Result(n) => out.extend(n.unscanned.iter().cloned()),
        _ => {}
    }
    node.children().into_iter().for_each(|child| unscanned_relations(child, out));
}

/// `FOR UPDATE` / `FOR SHARE`: the input is passed through; each locked table's rowid slot is located
/// in the input layout.
fn plan_lock_rows(st: &mut PlannerState, l: &LogicalLockRows) -> Result<PlanNode> {
    let child = plan_logical(st, &l.input)?;
    let mut targets = Vec::with_capacity(l.tables.len());
    for LockedTable { table, rt_index, strength, wait, check_as } in &l.tables {
        match find_rowid_slot(&child, *rt_index) {
            Some(rowid_slot) => {
                let system = crate::build_dml::target_system(&child.vars, 0, *rt_index);
                let inherited = st.is_inherit_scan(st.cur_level, *rt_index);
                let start = first_column_slot(st, &child, *table, rowid_slot)?;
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
    let mut rows = cost::estimate_scan_rows(st, scan)?;
    for q in quals {
        rows *= cost::selectivity(q)?;
    }
    Ok(rows)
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

/// Set the names of a projection's output slots from the logical node.
fn set_names(node: &mut PlanNode, lp: &LogicalPlan) -> Result<()> {
    if node.out.len() != lp.out.len() {
        return Err(PgError::internal("projection width does not match its output columns"));
    }
    node.out = lp.out.clone();
    Ok(())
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
        | NodeKind::Materialize(_) => node.children().first().and_then(|c| find_rowid_slot(*c, rt)),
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
}
