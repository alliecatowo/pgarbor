//! Leaf scan construction, identity propagation, and subquery output pruning for [`super`].
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::binder::rule_walk::walk_expr;
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, DistinctSpec, ExprKind, QueryBody, RangeEntry, RangeKind,
};
use pgarbor_types::{Datum, TypeId};

use super::{
    entry_at, internal, build_query, column_vars, ScanExtras, DML_VIEW_ROWMARKS, FIRST_NORMAL_OID,
};
use crate::context::PlannerState;
use crate::cte;
use crate::logical::{LogicalNode, LogicalPlan, LogicalProject, LogicalScan, Policy, ScanReads, ScanSource};
use crate::plan::{FunctionItem, JoinType, OutCol, TableRef};
use crate::planner::system_column;
use crate::qual_order;
use crate::row_marks;

/// Simplify `FieldSelect(Column(0, rt, 0), field)` directly to `Column(0, rt, field)` when `field`
/// is a live attribute of the composite type (matching PG's handling of inlined SQL functions).
pub(super) fn collapse_whole_row_field(env: &pgarbor_catalog::CatalogEnv, expr: BoundExpr) -> BoundExpr {
    match &expr.kind {
        ExprKind::FieldSelect(fs)
            if fs.field > 0
                && matches!(&fs.arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0)
                && pgarbor_types::TypeEnv::composite_fields(env, fs.arg.ty.oid).is_some_and(|fields| {
                    usize::try_from(fs.field - 1).ok().is_some_and(|idx| idx < fields.len() && !fields[idx].dropped)
                }) =>
        {
            let ExprKind::Column(c) = &fs.arg.kind else { return expr };
            BoundExpr::column(c.levels_up, c.rt_index, fs.field, expr.ty).collated(expr.collation)
        }
        _ => expr,
    }
}

/// Carry table identity through joins as a real slot, so outer joins null-extend it too.
/// Whole-row references use the same slot to distinguish an absent tuple from an all-NULL tuple.
/// Other row sources have no identity: where an outer join can null-extend one (`nullable`), a
/// constant projected beside its columns stands in for it.
pub(crate) fn add_table_identity(plan: &mut LogicalPlan, refs: &[(u32, i16)], nullable: bool) {
    match &mut plan.node {
        LogicalNode::Scan(scan) => {
            let rt = scan.rt_index;
            if !matches!(scan.source, ScanSource::Table { .. } | ScanSource::Sample { .. }) {
                if nullable && rt != 0 && refs.iter().any(|&(r, attnum)| r == rt && attnum == 0) {
                    add_presence_marker(plan, rt);
                }
                return;
            }
            if refs.iter().any(|&(r, att)| r == rt && (nullable || att == -6)) {
                plan.vars.push(BoundExpr::column(0, rt, -6, TypeId::OID));
                plan.out.push(OutCol { name: "tableoid".into(), ty: TypeId::OID });
            }
        }
        LogicalNode::Join(j) => {
            let left_nullable = nullable || matches!(j.join_type, JoinType::Right | JoinType::Full);
            let right_nullable = nullable || matches!(j.join_type, JoinType::Left | JoinType::Full);
            add_table_identity(&mut j.left, refs, left_nullable);
            add_table_identity(&mut j.right, refs, right_nullable);
            plan.vars = j.left.vars.iter().chain(&j.right.vars).cloned().collect();
            plan.out = j.left.out.iter().chain(&j.right.out).cloned().collect();
        }
        _ => {}
    }
}

/// The scan under the projection that [`add_table_identity`] puts on a row source without an identity: for the join search
/// the two are one range entry.
pub(crate) fn marked_scan(plan: &LogicalPlan) -> Option<&LogicalScan> {
    let LogicalNode::Project(p) = &plan.node else { return None };
    let LogicalNode::Scan(scan) = &p.input.node else { return None };
    let marks = plan.vars.last().is_some_and(|v| matches!(&v.kind, ExprKind::Column(c) if c.rt_index == scan.rt_index && c.attnum == -6));
    let table = matches!(scan.source, ScanSource::Table { .. } | ScanSource::Sample { .. });
    (marks && !table && plan.vars.len() == p.input.vars.len() + 1).then_some(scan)
}

/// Project a non-null constant under the identity column of range entry `rt`.
fn add_presence_marker(plan: &mut LogicalPlan, rt: u32) {
    let input = plan.clone();
    let mut exprs = input.vars.clone();
    exprs.push(BoundExpr::constant(Datum::Oid(1), TypeId::OID));
    plan.vars.push(BoundExpr::column(0, rt, -6, TypeId::OID));
    plan.out.push(OutCol { name: "tableoid".into(), ty: TypeId::OID });
    let n_visible = exprs.len();
    plan.node = LogicalNode::Project(Box::new(LogicalProject { input, exprs, n_visible, has_srf: false }));
}

/// Leaf scan for range entry `rt_index` (1-based) of `sel.range_table`.
pub fn build_range_scan(st: &mut PlannerState, entries: &[RangeEntry], rt_index: u32, extras: &ScanExtras) -> Result<LogicalScan> {
    let entry = entry_at(entries, rt_index)?;
    // Any policy at all, also one that is always true, bars what is not leakproof from the statistics.
    let has_policies = entry.access.rls_wrapper;
    let secured;
    let (entry, policies) = match secured_table(entry, rt_index)? {
        Some((table, levels)) => {
            secured = table;
            (&secured, qual_order::policies(st, levels)?)
        }
        None => (entry, Vec::new()),
    };
    crate::unscanned::require_lock(st, entry);
    if st.ctx.options.for_explain {
        let named = extras.columns.iter().filter(|c| c.0 == rt_index).map(|c| c.1).collect();
        st.named_columns.insert((st.current_level(), rt_index), named);
    }
    let source = match &entry.kind {
        RangeKind::Relation { .. } => {
            match build_relation_scan(st, entry, rt_index, extras, has_policies)? {
                Ok(source) => source,
                Err(seq_scan) => return Ok(seq_scan),
            }
        }
        RangeKind::Subquery { query } => {
            build_subquery_scan(st, entries, entry, rt_index, extras, query)?
        }
        RangeKind::Function { funcs, with_ordinality } => {
            build_function_scan(st, funcs, *with_ordinality)?
        }
        RangeKind::Values { values } => ScanSource::Values {
            rows: super::simplify_rows(st, &values.rows)?,
        },
        RangeKind::Cte { .. } => {
            let (source, _columns) = cte::plan_cte_reference(st, &entry.kind)?;
            source
        }
        RangeKind::Computed { .. } => ScanSource::OneRow,
        RangeKind::Transition { name, table } => ScanSource::Transition { name: name.clone(), table: table.clone() },
    };
    // Row-id slots are only meaningful for base tables (UPDATE/DELETE targets, FOR UPDATE).
    let is_table = matches!(entry.kind, RangeKind::Relation { .. });
    // The conditions of row security are not part of the statement, so their system columns are noted here.
    let mut noted = ScanExtras::default();
    for p in &policies {
        walk_expr(&mut p.qual.clone(), 0, &mut |e, depth| {
            noted.note(e, depth);
            Ok(false)
        })?;
    }
    noted.system.extend(extras.system_of(rt_index).into_iter().map(|attnum| (rt_index, attnum)));
    let system = noted.system_of(rt_index);
    Ok(LogicalScan {
        rt_index,
        source,
        quals: without_rows(st, entry),
        with_rowid: is_table && extras.rowid.contains(&rt_index),
        system,
        reads: match extras.columns_known && !extras.class_locks.contains(&rt_index) {
            true => Some(ScanReads { columns: read_columns(rt_index, extras, &policies)?, ..ScanReads::default() }),
            false => None,
        },
        policies,
    })
}

/// Build the `ScanSource` for a `RangeKind::Relation` entry, returning `Err(scan)` for sequences
/// which short-circuit directly to a one-row virtual relation `LogicalScan`.
fn build_relation_scan(
    st: &mut PlannerState,
    entry: &RangeEntry,
    rt_index: u32,
    extras: &ScanExtras,
    has_policies: bool,
) -> Result<std::result::Result<ScanSource, LogicalScan>> {
    let RangeKind::Relation { oid, schema, name, only, sample, .. } = &entry.kind else {
        return Err(internal("expected relation range entry"));
    };
    let oid = *oid;
    let env = st.ctx.env;
    // A sequence (`SELECT * FROM seq`) is a one-row virtual relation: last_value, log_cnt, is_called.
    if env.snapshot().relation(oid).is_none() && env.snapshot().sequence(oid).is_some() {
        if entry.access.select || !entry.access.select_cols.is_empty() {
            st.unscanned.push(pgarbor_sql::ir::RulePrivilege {
                table: oid,
                mode: pgarbor_catalog::model::acl_mode::SELECT,
                columns: entry.access.select_cols.clone(),
                check_as: entry.access.check_as,
            });
        }
        return Ok(Err(LogicalScan {
            rt_index,
            source: ScanSource::Table {
                table: TableRef {
                    check_as: entry.access.check_as,
                    select_cols: entry.access.select_cols.clone(),
                    select_acl: (entry.access.select || !entry.access.select_cols.is_empty()).then_some(oid),
                    oid,
                    schema: schema.clone(),
                    name: name.clone(),
                    alias: entry.alias.clone(),
                    ncols: 3,
                    col_types: vec![TypeId::of(pgarbor_types::oids::INT8), TypeId::of(pgarbor_types::oids::INT8), TypeId::of(pgarbor_types::oids::BOOL)],
                },
                is_virtual: true,
            },
            quals: Vec::new(),
            with_rowid: false, system: extras.system_of(rt_index), policies: Vec::new(), reads: None,
        }));
    }
    let rel = env
        .snapshot()
        .relation(oid)
        .ok_or_else(|| internal(format!("could not open relation with OID {}", oid)))?;
    let is_virtual = oid < FIRST_NORMAL_OID || rel.kind == RelKind::Toast;
    if oid >= FIRST_NORMAL_OID {
        st.note_relation(oid)?;
    }
    if !is_virtual {
        // A partitioned table stores nothing itself, so without a partition nothing is scanned.
        let partitioned = rel.kind == RelKind::PartitionedTable;
        // PG `has_subclass`: `rte->inh` follows `relhassubclass`, which outlives the last child until
        // ANALYZE; `expand_inherited_rtentry` then makes the table a child of itself.
        if !*only && (partitioned || rel.had_subclass || env.inheritance_members(oid).len() > 1) {
            let key = (st.current_level(), rt_index);
            if !st.inherit_scans.contains(&key) {
                st.inherit_scans.push(key);
            }
        }
    }
    let col_types: Vec<TypeId> = rel
        .columns
        .iter()
        .map(|c| if c.dropped { TypeId::of(0) } else { c.type_id })
        .collect();
    let reader = crate::relstats::StatReader { table: oid, check_as: entry.access.check_as, secured: has_policies, root: None };
    if !st.stat_readers.contains(&reader) {
        st.stat_readers.push(reader);
    }
    if entry.access.select || !entry.access.select_cols.is_empty() {
        st.unscanned.push(pgarbor_sql::ir::RulePrivilege {
            table: oid,
            mode: pgarbor_catalog::model::acl_mode::SELECT,
            columns: entry.access.select_cols.clone(),
            check_as: entry.access.check_as,
        });
    }
    Ok(Ok(ScanSource::Table {
        table: TableRef {
            check_as: entry.access.check_as,
            select_cols: entry.access.select_cols.clone(),
            select_acl: (entry.access.select || !entry.access.select_cols.is_empty()).then_some(oid),
            oid,
            schema: schema.clone(),
            name: name.clone(),
            alias: entry.alias.clone(),
            ncols: rel.columns.len() as u32,
            col_types,
        },
        is_virtual,
    }
    .sampled(sample.clone())))
}

/// Build the `ScanSource` for a `RangeKind::Subquery` entry.
fn build_subquery_scan(
    st: &mut PlannerState,
    entries: &[RangeEntry],
    entry: &RangeEntry,
    rt_index: u32,
    extras: &ScanExtras,
    query: &BoundQuery,
) -> Result<ScanSource> {
    if let Some(view) = entry.access.view {
        let (select_cols, check_as) = (entry.access.select_cols.clone(), entry.access.check_as);
        // PG checks the view before the underlying relations it expands to.
        st.unscanned.push(pgarbor_sql::ir::RulePrivilege {
            table: view,
            mode: pgarbor_catalog::model::acl_mode::SELECT,
            columns: select_cols.clone(),
            check_as,
        });
        st.view_access.push(crate::plan::ViewAccess { view, select_cols, check_as });
    }
    if !entry.access.rls_wrapper && row_marks::is_barrier(st, entry.access.view) {
        let level = st.current_level();
        st.barrier_scans.insert((level, rt_index));
    }
    let read = if extras.columns_known {
        without_unread_outputs(query, &extras.columns_of(rt_index), entry.lateral && entries.len() >= 2)
    } else {
        None
    };
    let is_dml_view_target = st.changed_scan == Some((st.current_level(), rt_index));
    if entry.lateral {
        let mut refs = Vec::new();
        let mut qcopy = query.clone();
        let _ = pgarbor_sql::binder::rule_walk::walk_query(&mut qcopy, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &e.kind
                && c.levels_up == depth + 1
            {
                let col = BoundExpr::column(0, c.rt_index, c.attnum, e.ty).collated(e.collation);
                if !refs.contains(&col) {
                    refs.push(col);
                }
            }
            Ok(false)
        });
        if !refs.is_empty() {
            st.lateral_reads.insert((st.current_level(), rt_index), refs);
        }
    }
    let saved_vm = if is_dml_view_target {
        st.scratch.insert(DML_VIEW_ROWMARKS, 1)
    } else {
        None
    };
    let built = build_query(st, read.as_ref().unwrap_or(query));
    if is_dml_view_target {
        match saved_vm {
            Some(v) => {
                st.scratch.insert(DML_VIEW_ROWMARKS, v);
            }
            None => {
                st.scratch.remove(DML_VIEW_ROWMARKS);
            }
        }
    }
    let mut plan = built?;
    if entry.lateral && matches!(query.body, QueryBody::SetOp(_)) {
        fn mark_setop_branches(plan: &LogicalPlan, out: &mut std::collections::HashSet<u32>) {
            match &plan.node {
                LogicalNode::SetOp(s) => {
                    mark_setop_branches(&s.left, out);
                    mark_setop_branches(&s.right, out);
                }
                _ => {
                    out.insert(plan.level);
                }
            }
        }
        mark_setop_branches(&plan, &mut st.lateral_setop_branches);
    }
    if let LogicalNode::Project(project) = &mut plan.node
        && let LogicalNode::LockRows(lock) = &mut project.input.node
    {
        lock.barrier = crate::row_marks::is_barrier(st, entry.access.view);
    }
    if let Some(outputs) = result_outputs(query) {
        st.result_outputs.insert((st.current_level(), rt_index), outputs);
    }
    Ok(ScanSource::Subquery(plan))
}

/// Build the `ScanSource` for a `RangeKind::Function` entry.
fn build_function_scan(
    st: &mut PlannerState,
    funcs: &[pgarbor_sql::ir::RangeFunction],
    with_ordinality: bool,
) -> Result<ScanSource> {
    let body = if with_ordinality { None } else { crate::inline::plan_range_function(st, funcs)? };
    let mut items: Vec<FunctionItem> = Vec::with_capacity(funcs.len());
    for f in funcs {
        let mut called: Vec<Oid> = Vec::new();
        f.expr.walk(&mut |e: &BoundExpr| {
            if let ExprKind::FuncCall(call) = &e.kind {
                called.push(call.func);
            }
            true
        });
        for oid in called {
            if !st.dep_functions.contains(&oid) {
                st.dep_functions.push(oid);
            }
        }
        let expr = crate::simplify::simplify_node(st.ctx, f.expr.clone())?;
        // PG simplifies `t.col` inside an inlined scalar function in FROM (e.g. `extractq2(int8_tbl)`)
        // directly to `int8_tbl.q2` instead of `(int8_tbl.*).q2`.
        let expr = collapse_whole_row_field(st.ctx.env, expr);
        items.push(FunctionItem {
            expr,
            columns: f.columns.iter().map(|c| c.ty).collect(),
            names: f.columns.iter().map(|c| c.name.clone()).collect(),
        });
    }
    Ok(match body {
        Some(query) => ScanSource::Subquery(query),
        None => ScanSource::Function { funcs: items, with_ordinality },
    })
}

/// What `PlannerState::result_outputs` keeps of `query`: `None` unless it reads no table and only computes a row.
fn result_outputs(query: &BoundQuery) -> Option<Vec<Option<BoundExpr>>> {
    let QueryBody::Select(sel) = &query.body else { return None };
    let computes_a_row = sel.range_table.is_empty()
        && sel.where_.is_none()
        && sel.having.is_none()
        && sel.distinct == DistinctSpec::None
        && sel.group_by.exprs.is_empty()
        && !(sel.has_aggs || sel.has_windows || sel.has_target_srfs || sel.has_sublinks)
        && query.order_by.is_empty();
    if !computes_a_row {
        return None;
    }
    let reads_a_column =
        |e: &BoundExpr| e.any(&mut |p| matches!(p.kind, ExprKind::Column(_) | ExprKind::OuterRef(_)));
    let visible = sel.target_list.iter().filter(|t| !t.junk);
    Some(visible.map(|t| Some(t.expr.clone()).filter(|e| !reads_a_column(e))).collect())
}

/// Whether `query` is a simple table-less SELECT (optional LIMIT/OFFSET, no joins/WHERE/GROUP/HAVING/ORDER/DISTINCT/SRFs/sublinks).
fn is_simple_tableless_query(query: &BoundQuery) -> bool {
    let QueryBody::Select(sel) = &query.body else { return false };
    sel.range_table.is_empty()
        && sel.where_.is_none()
        && sel.having.is_none()
        && sel.distinct == DistinctSpec::None
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && !(sel.has_aggs || sel.has_windows || sel.has_target_srfs || sel.has_sublinks)
        && query.order_by.is_empty()
        && query.ctes.is_empty()
        && query.locking.is_empty()
}

/// Whether `e` references a column of an enclosing query level.
fn reads_outer_col(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up > 0))
}

/// The sub-query with NULL in place of the outputs the query around it does not read, so nothing computes them (PG
/// `remove_unused_subquery_outputs`). `read` are the attribute numbers it reads. `None` if there are none to replace.
///
/// When `defer_lateral` is true and `query` is a simple table-less SELECT, unread outputs that reference an outer
/// column are left intact so `prepjointree::settle_entries` records lateral ordering dependencies before replacing
/// them with NULL (matching PG `extract_lateral_references` running before `remove_unused_subquery_outputs`).
pub(super) fn without_unread_outputs(query: &BoundQuery, read: &[i16], defer_lateral: bool) -> Option<BoundQuery> {
    let QueryBody::Select(sel) = &query.body else { return None };
    if sel.distinct != DistinctSpec::None || read.contains(&0) {
        return None;
    }
    let defer_outer = defer_lateral && is_simple_tableless_query(query);
    let by_position = |i: usize| query.order_by.iter().any(|k| k.target_idx == i) || sel.group_by.exprs.contains(&i);
    let visible = sel.target_list.iter().enumerate().filter(|(_, t)| !t.junk);
    let unread: Vec<usize> = visible
        .zip(1i16..)
        .filter(|((i, t), attnum)| {
            !read.contains(attnum)
                && !by_position(*i)
                && !matches!(&t.expr.kind, ExprKind::Const(Datum::Null))
                && !t.expr.contains_srf()
                && !crate::cte::calls_volatile(&t.expr)
                && !(defer_outer && reads_outer_col(&t.expr))
        })
        .map(|((i, _), _)| i)
        .collect();
    if unread.is_empty() {
        return None;
    }
    let mut query = query.clone();
    if let QueryBody::Select(sel) = &mut query.body {
        for i in unread {
            sel.target_list[i].expr = BoundExpr::null(sel.target_list[i].expr.ty);
        }
    }
    Some(query)
}

/// The table behind the sub-select that stands for a table with row security, and its conditions, one for each
/// security level, over range entry `rt_index`.
pub(super) fn secured_table(entry: &RangeEntry, rt_index: u32) -> Result<Option<(RangeEntry, Vec<BoundExpr>)>> {
    let RangeKind::Subquery { query } = &entry.kind else { return Ok(None) };
    let QueryBody::Select(sel) = &query.body else { return Ok(None) };
    let [table] = sel.range_table.as_slice() else { return Ok(None) };
    if !entry.access.rls_wrapper {
        return Ok(None);
    }
    let mut table = RangeEntry { alias: entry.alias.clone(), columns: entry.columns.clone(), ..table.clone() };
    // The statement reads these; the columns that only the conditions read need no privilege.
    table.access.select_cols = entry.access.select_cols.clone();
    let mut levels = sel.where_.clone().map(pgarbor_sql::binder::rls::security_levels).unwrap_or_default();
    for qual in &mut levels {
        walk_expr(qual, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind
                && c.levels_up == depth
            {
                c.rt_index = rt_index;
            }
            Ok(false)
        })?;
    }
    Ok(Some((table, levels)))
}

/// Columns of range entry `rt` that the statement or its row security conditions read, ascending.
fn read_columns(rt: u32, extras: &ScanExtras, policies: &[Policy]) -> Result<Vec<i16>> {
    let mut columns = extras.columns_of(rt);
    for p in policies {
        walk_expr(&mut p.qual.clone(), 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &e.kind
                && c.levels_up == depth
            {
                columns.push(c.attnum);
            }
            Ok(false)
        })?;
    }
    columns.sort_unstable();
    columns.dedup();
    Ok(columns)
}

/// Wrap a scan into a [`LogicalPlan`] with `vars`/`out`/`rels` filled in.
///
/// `rt_index == 0` is only valid for `OneRow` (no columns) and for a `VALUES` body (columns from the
/// first row's cells, named `column1..`); every other scan names a range entry of `entries`.
pub fn scan_to_plan(st: &mut PlannerState, entries: &[RangeEntry], scan: LogicalScan) -> Result<LogicalPlan> {
    let (vars, out, rels): (Vec<BoundExpr>, Vec<OutCol>, Vec<u32>) = if scan.rt_index == 0 {
        match &scan.source {
            ScanSource::OneRow => (Vec::new(), Vec::new(), Vec::new()),
            ScanSource::Values { rows } => {
                let first = rows.first().ok_or_else(|| internal("VALUES scan without rows"))?;
                let vars: Vec<BoundExpr> = first
                    .iter()
                    .enumerate()
                    .map(|(i, cell)| BoundExpr::column(0, 0, (i + 1) as i16, cell.type_id()))
                    .collect();
                let out: Vec<OutCol> = first
                    .iter()
                    .enumerate()
                    .map(|(i, cell)| OutCol {
                        name: format!("column{}", i + 1),
                        ty: cell.type_id(),
                    })
                    .collect();
                (vars, out, Vec::new())
            }
            _ => return Err(internal("range table index 0 is only valid for OneRow and VALUES scans")),
        }
    } else {
        let entry = entry_at(entries, scan.rt_index)?;
        let (mut vars, mut out) = column_vars(scan.rt_index, entry);
        for attnum in &scan.system {
            let (name, ty) = system_column(*attnum);
            vars.push(BoundExpr::column(0, scan.rt_index, *attnum, ty));
            out.push(OutCol { name: name.to_string(), ty });
        }
        (vars, out, vec![scan.rt_index])
    };
    let level = st.current_level();
    Ok(LogicalPlan {
        node: LogicalNode::Scan(Box::new(scan)),
        vars,
        out,
        rels,
        level,
    })
}

/// `ONLY` on a partitioned table, which stores nothing itself, reads no row: a condition that says so.
fn without_rows(st: &PlannerState, entry: &RangeEntry) -> Vec<BoundExpr> {
    let RangeKind::Relation { oid, only: true, .. } = &entry.kind else { return Vec::new() };
    if st.ctx.env.snapshot().is_partitioned(*oid) { vec![BoundExpr::bool_const(false)] } else { Vec::new() }
}
