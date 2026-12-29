//! INSERT / UPDATE / DELETE / CREATE TABLE AS planning (PLN-17, sonnet). PG references:
//! `planner.c` (`inheritance_planner` not needed), `plan/createplan.c` (`create_modifytable_plan`),
//! `rewrite/rewriteHandler.c` (`rewriteTargetListIU`, `rewriteTargetListUD`, `build_column_default`,
//! `ApplyRetrieveRule` n/a), `prep/preptlist.c` (`preprocess_targetlist`, `expand_insert_targetlist`),
//! `parser/analyze.c`, `nodeModifyTable.c` (`ExecInsert`/`ExecUpdate`/`ExecOnConflictUpdate` semantics).
//!
//! Output: `Plan` pieces assembled by `planner::plan_statement`; each function returns the root
//! `PlanNode` (a `ModifyTable`, or for CTAS a plain query node) plus nothing else.
//!
//! ## INSERT (`plan_insert`, `BoundInsert`)
//! * Input node: `InsertSource::Values(rows)` -> `ValuesScan` (cells simplified; sub-links processed;
//!   `SetToDefault{attnum}` cells replaced by the column's default expression `TargetColumn::default` or
//!   `Const(NULL)` of the column type; identity defaults are `nextval(..)` calls and remain per-row);
//!   `InsertSource::Query(q)` -> `planner::plan_query_node`; `DefaultValues` -> a `Result` node (zero
//!   columns, one row).
//! * `InsertSpec.columns = BoundInsert::columns`; `defaults` for every live attnum not in `columns` and
//!   not a stored generated column: `TargetColumn::default` simplified, else `Const(NULL)`; with
//!   `OVERRIDING USER VALUE` the identity columns listed in `columns` are moved to `defaults` (supplied
//!   value discarded); `generated` = stored generated columns' expressions rewritten from
//!   `Column{rt_index: 1, attnum}` to `InputRef(attnum-1)` over the new row. Identity/generated
//!   ALWAYS checks for a non-DEFAULT value were done by the binder for VALUES; for query sources the
//!   planner raises 428C9 `cannot insert a non-DEFAULT value into column "id"` DETAIL `Column "id" is an
//!   identity column defined as GENERATED ALWAYS.` HINT `Use OVERRIDING SYSTEM VALUE to override.` unless
//!   `overriding == Some(System)`.
//! * `ModifyTarget.checks`: each `TargetCheck.expr` rewritten to `InputRef(attnum-1)` form (these are
//!   already executable forms; setrefs leaves `InputRef` alone).
//! * `ON CONFLICT`: `ConflictSpec { arbiter_indexes, any_unique, action }`; `DoUpdate` assignments/where
//!   rewritten over `existing ++ excluded` layout: `Column{rt_index: target_rt}` -> `InputRef(attnum-1)`,
//!   `Column{rt_index: excluded_rt}` -> `InputRef(ncols + attnum-1)`; `SetToDefault` in assignments ->
//!   default expression.
//! * RETURNING: `returning` target entries' expressions over the RETURNING input row (new row,
//!   `ncols` slots): `Column{rt_index: 1, attnum}` -> `InputRef(attnum-1)`; `returning_extra_from = None`.
//!
//! ## UPDATE (`plan_update`)
//! * Input = the join of the target scan (`LogicalScan` with `with_rowid = true`, quals = WHERE conjuncts
//!   on the target) and the `FROM` items via `build::build_from_item` / `join::order_join_tree` +
//!   `pushdown`, WHERE conjuncts distributed; sub-links processed; the input node's row layout MUST be
//!   `target table row (ncols) ++ rowid ++ remaining FROM columns` (project explicitly if the join order
//!   put another relation first: use a `Project` to restore the layout). `rowid_slot = ncols`.
//! * `UpdateSpec.assignments`: `(attnum, value)` per target column per `Assignment` (multi-column
//!   `SET (a,b) = (SELECT ..)`: evaluate the `SubLink{Row}` once per row via a `Project` that adds the row
//!   value and `FieldSelect` slots - or one `SubPlan` per target column when uncorrelated); `SetToDefault`
//!   -> column default; values are bind-time expressions translated by setrefs over the input row.
//!   `generated`: stored generated columns recomputed over the NEW row (`InputRef(attnum-1)` form).
//! * RETURNING over `[new target row] ++ [input slots from rowid_slot+1]`: `returning_extra_from =
//!   Some(ncols + 1)`; `Column{rt_index: target}` -> `InputRef(attnum-1)`, FROM-table columns ->
//!   `InputRef(ncols + k)` where k is the extra-column index.
//! ## DELETE (`plan_delete`): like UPDATE without assignments; `USING` items are the extra columns.
//!
//! ## CREATE TABLE AS (`plan_create_table_as`): `PlanKind::Populate`: the plan root is the query
//! node; `Plan::output` = the new table's columns (names after the column list, types from the query).
//!
//! ## Common
//! * `PlanKind` per statement; data-modifying CTE bodies are planned with the same functions via
//!   [`plan_dml_statement`].
//! * `Plan::deps` includes the target table, referenced sequences (from defaults) and functions.
use pgarbor_catalog::model::{GeneratedKind, IdentityKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::stored::spell_out_row;
use pgarbor_sql::ir::{
    CaseArm, CaseExpr, NullTest, RowExpr, AssignTarget, Assignment, BoundCreateTableAs, BoundCte, BoundDelete, BoundExpr, BoundInsert, BoundQuery, BoundStatement, BoundUpdate, ColumnRef, ConflictAction, ExprKind, FieldSelect, FromItem, InsertSource, Overriding, RangeEntry, RangeKind, SubLink, SubLinkKind, TargetColumn, TargetEntry, TargetTable, WcoKind, WCO_SYSTEM_COLUMNS, BoundSelect,
};
use pgarbor_types::{Datum, TypeId};

use crate::carried;
use crate::build;
use crate::cte;
use crate::context::PlannerState;
use crate::join;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, ScanSource};
use crate::plan::{
    ConflictPlanAction, ConflictSpec, InsertSpec, JoinType, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind, OutCol,
    PlanKind, PlanNode, ProjectNode, ResultNode, TableRef, UpdateSpec, ValuesScan,
};
use crate::{planner, pushdown, simplify, subplan};

/// SQLSTATE 428C9 (`ERRCODE_GENERATED_ALWAYS`).
const GENERATED_ALWAYS: SqlState = SqlState(*b"428C9");
/// SQLSTATE 0A000 (`ERRCODE_FEATURE_NOT_SUPPORTED`).
const FEATURE_NOT_SUPPORTED: SqlState = SqlState(*b"0A000");
/// SQLSTATE 42601 (`ERRCODE_SYNTAX_ERROR`), used for column-count mismatches in multi-column SET.
const SYNTAX_ERROR: SqlState = SqlState(*b"42601");

/// Plan any DML/CTAS statement; returns the root node and the plan kind.
pub fn plan_dml_statement(st: &mut PlannerState, stmt: &BoundStatement) -> Result<(PlanNode, PlanKind)> {
    match stmt {
        BoundStatement::Insert(ins) => Ok((plan_insert(st, ins)?, PlanKind::Insert)),
        BoundStatement::Update(upd) => Ok((plan_update(st, upd)?, PlanKind::Update)),
        BoundStatement::Delete(del) => Ok((plan_delete(st, del)?, PlanKind::Delete)),
        BoundStatement::Merge(m) => Ok((crate::build_merge::plan_merge(st, m)?, PlanKind::Merge)),
        BoundStatement::CreateTableAs(ctas) => Ok((plan_create_table_as(st, ctas)?, PlanKind::Populate)),
        // Only EXPLAIN plans CREATE MATERIALIZED VIEW: its execution binds the stored definition.
        BoundStatement::CreateView(v) if v.spec.materialized => {
            Ok((planner::plan_query_node(st, &v.query)?, PlanKind::Populate))
        }
        _ => Err(PgError::internal("statement is not plannable")),
    }
}

/// INSERT.
pub fn plan_insert(st: &mut PlannerState, ins: &BoundInsert) -> Result<PlanNode> {
    with_ctes(st, &ins.ctes, |st| in_level(st, &ins.range_table, |st| plan_insert_inner(st, ins)))
}

/// UPDATE.
pub fn plan_update(st: &mut PlannerState, upd: &BoundUpdate) -> Result<PlanNode> {
    with_ctes(st, &upd.ctes, |st| {
        let pulled = pull_up_update(st, upd)?;
        let upd = pulled.as_ref().unwrap_or(upd);
        in_level(st, &upd.range_table, |st| {
            crate::placeholder::register(st, &upd.range_table)?;
            plan_update_inner(st, upd)
        })
    })
}

/// DELETE.
pub fn plan_delete(st: &mut PlannerState, del: &BoundDelete) -> Result<PlanNode> {
    with_ctes(st, &del.ctes, |st| {
        let pulled = pull_up_delete(st, del)?;
        let del = pulled.as_ref().unwrap_or(del);
        in_level(st, &del.range_table, |st| {
            crate::placeholder::register(st, &del.range_table)?;
            plan_delete_inner(st, del)
        })
    })
}

/// The simple sub-queries of `FROM` / `USING` become part of the statement (PG `pull_up_subqueries`, which treats them as
/// those of a `SELECT`; the result relation is not in the join tree it walks). `exprs` are the other expressions of the
/// statement, which `perform_pullup_replace_vars` rewrites with the conditions.
fn pull_up_sources(
    st: &mut PlannerState,
    entries: &mut Vec<RangeEntry>,
    from: &mut Vec<FromItem>,
    where_: &mut Option<BoundExpr>,
    exprs: Vec<&mut BoundExpr>,
) -> Result<bool> {
    if from.is_empty() {
        return Ok(false);
    }
    let mut sel = BoundSelect::empty();
    sel.range_table = entries.clone();
    sel.from = from.clone();
    sel.where_ = where_.clone();
    sel.target_list =
        exprs.iter().map(|e| TargetEntry { expr: (**e).clone(), name: String::new(), junk: false, origin: None }).collect();
    let inlined = crate::cte::inline_simple_ctes_for_dml(st, &sel);
    let sel_ref = inlined.as_ref().unwrap_or(&sel);
    let Some(out) = crate::pull_up::pull_up_subqueries(st, sel_ref)? else { return Ok(false) };
    for (e, t) in exprs.into_iter().zip(out.target_list) {
        *e = t.expr;
    }
    (*entries, *from, *where_) = (out.range_table, out.from, out.where_);
    Ok(true)
}

fn is_plain_same_target_rule_rows(entries: &[RangeEntry], from: &[FromItem], target_oid: Oid) -> bool {
    let [FromItem::Range(rt)] = from else { return false };
    let Some(entry) = usize::try_from(*rt).ok().and_then(|i| i.checked_sub(1)).and_then(|i| entries.get(i)) else {
        return false;
    };
    if entry.alias != pgarbor_sql::ir::RULE_ROWS_ALIAS {
        return false;
    }
    let RangeKind::Subquery { query } = &entry.kind else { return false };
    let pgarbor_sql::ir::QueryBody::Select(sel) = &query.body else { return false };
    let [FromItem::Range(srt)] = sel.from.as_slice() else { return false };
    let Some(sub) = usize::try_from(*srt).ok().and_then(|i| i.checked_sub(1)).and_then(|i| sel.range_table.get(i)) else {
        return false;
    };
    matches!(&sub.kind, RangeKind::Relation { oid, pseudo: None, .. } if *oid == target_oid)
}

/// Swap two 1-based range-table indices `a` and `b` at the top query level of `u` (used when
/// pulling up a `DELETE -> UPDATE` rule's `*rule_rows*` source on the same table so the original
/// scan precedes the rule action target, matching PG 18.7 `returning:682`).
fn swap_update_rts(u: &mut BoundUpdate, a: u32, b: u32) -> Result<()> {
    if a == b || a == 0 || b == 0 {
        return Ok(());
    }
    let (ia, ib) = ((a - 1) as usize, (b - 1) as usize);
    if ia >= u.range_table.len() || ib >= u.range_table.len() {
        return Ok(());
    }
    let swap = |rt: u32| if rt == a { b } else if rt == b { a } else { rt };
    u.range_table.swap(ia, ib);
    u.target_rt = swap(u.target_rt);
    if u.old_rt != 0 {
        u.old_rt = swap(u.old_rt);
    }
    if u.new_rt != 0 {
        u.new_rt = swap(u.new_rt);
    }
    fn swap_from(item: &mut FromItem, swap: &dyn Fn(u32) -> u32) {
        match item {
            FromItem::Range(rt) => *rt = swap(*rt),
            FromItem::Join(j) => {
                swap_from(&mut j.left, swap);
                swap_from(&mut j.right, swap);
            }
        }
    }
    for item in &mut u.from {
        swap_from(item, &swap);
    }
    let rewrite = |e: &mut BoundExpr| -> Result<()> {
        pgarbor_sql::binder::rule_walk::walk_expr(e, 0, &mut |x, depth| {
            if let ExprKind::Column(c) = &mut x.kind
                && c.levels_up == depth
            {
                c.rt_index = swap(c.rt_index);
            }
            Ok(false)
        })
    };
    if let Some(w) = &mut u.where_ {
        rewrite(w)?;
    }
    for a in &mut u.assignments {
        rewrite(&mut a.value)?;
    }
    for t in &mut u.returning {
        rewrite(&mut t.expr)?;
    }
    for p in &mut u.policies {
        rewrite(p)?;
    }
    Ok(())
}

fn pull_up_update(st: &mut PlannerState, upd: &BoundUpdate) -> Result<Option<BoundUpdate>> {
    if upd.from.is_empty() {
        return Ok(None);
    }
    let rule_same_target = is_plain_same_target_rule_rows(&upd.range_table, &upd.from, upd.target.oid);
    let mut out = upd.clone();
    let exprs = out.assignments.iter_mut().map(|a| &mut a.value).chain(out.returning.iter_mut().map(|t| &mut t.expr)).collect();
    let pulled = pull_up_sources(st, &mut out.range_table, &mut out.from, &mut out.where_, exprs)?;
    if !pulled {
        return Ok(None);
    }
    if rule_same_target
        && let [FromItem::Range(old_rt)] = out.from.as_slice()
        && *old_rt > out.target_rt
    {
        let (target_rt, old_rt) = (out.target_rt, *old_rt);
        swap_update_rts(&mut out, target_rt, old_rt)?;
    }
    Ok(Some(out))
}

fn pull_up_delete(st: &mut PlannerState, del: &BoundDelete) -> Result<Option<BoundDelete>> {
    if del.using.is_empty() {
        return Ok(None);
    }
    let mut out = del.clone();
    let exprs = out.returning.iter_mut().map(|t| &mut t.expr).collect();
    let pulled = pull_up_sources(st, &mut out.range_table, &mut out.using, &mut out.where_, exprs)?;
    Ok(pulled.then_some(out))
}

/// CREATE TABLE AS source query.
pub fn plan_create_table_as(st: &mut PlannerState, ctas: &BoundCreateTableAs) -> Result<PlanNode> {
    // The new table's columns are declared with no method.
    let targets: Vec<(i16, Option<u8>)> = (1..).zip(&ctas.table.columns).map(|(attnum, _)| (attnum, None)).collect();
    let carried = carried::carried_query(st.ctx.env, &ctas.query, &targets)?;
    let query = carried.as_ref().unwrap_or(&ctas.query);
    let mut root = planner::plan_query_node(st, query)?;
    if root.width() != ctas.table.columns.len() + query.output.len() - ctas.query.output.len() {
        return Err(PgError::internal("CREATE TABLE AS column count does not match the query"));
    }
    // The column list (or the query's own names) becomes the new table's column names.
    for (out, col) in root.out.iter_mut().zip(ctas.table.columns.iter()) {
        out.name = col.name.clone();
    }
    // WITH NO DATA has the same plan (EXPLAIN shows it); the executor fetches no rows from it.
    Ok(root)
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Range-table names of a DML statement, registered as one query level (EXPLAIN names).
fn level_names(entries: &[RangeEntry]) -> Vec<(String, Vec<String>)> {
    // Reuse `build::range_names` so `(VALUES ...) AS v(...)` keeps `"*VALUES*"(column1, ...)`.
    build::range_names(entries)
}

/// Run `f` inside a fresh query level built from the statement's range table.
/// Register the statement's top-level WITH list (if any) around planning the statement, so CTE
/// references (`levels_up` counts WITH frames) resolve and data-modifying CTEs are planned.
pub(crate) fn with_ctes<'a, T>(
    st: &mut PlannerState<'a>,
    ctes: &[BoundCte],
    f: impl FnOnce(&mut PlannerState<'a>) -> Result<T>,
) -> Result<T> {
    if ctes.is_empty() {
        return f(st);
    }
    cte::register_ctes(st, ctes)?;
    let result = f(&mut *st)?;
    if !cte::unregister_ctes(st).is_empty() {
        return Err(PgError::internal("WITH query of a data-modifying statement reads outer columns"));
    }
    Ok(result)
}

pub(crate) fn in_level<'a, T>(
    st: &mut PlannerState<'a>,
    entries: &[RangeEntry],
    f: impl FnOnce(&mut PlannerState<'a>) -> Result<T>,
) -> Result<T> {
    let prev = st.cur_level;
    let level = st.enter_level(level_names(entries));
    st.cur_level = level;
    let result = f(&mut *st);
    st.cur_level = prev;
    st.leave_level();
    result
}

pub(crate) fn column_of(target: &TargetTable, attnum: i16) -> Result<&TargetColumn> {
    target
        .column(attnum)
        .ok_or_else(|| PgError::internal(format!("attnum {attnum} is not a column of the DML target")))
}

pub(crate) fn table_ref(target: &TargetTable, alias: &str) -> TableRef {
    TableRef {
        check_as: target.check_as,
        select_cols: Vec::new(),
        select_acl: None,
        oid: target.oid,
        schema: target.schema.clone(),
        name: target.name.clone(),
        alias: alias.to_string(),
        ncols: target.columns.len() as u32,
        col_types: target.columns.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.ty }).collect(),
    }
}

/// Whether the target entry `rt` is a view whose INSTEAD OF triggers do the work: its rows come from the
/// view's query and have no rowid.
pub(crate) fn is_triggered_view(entries: &[RangeEntry], rt: u32) -> bool {
    let entry = (rt as usize).checked_sub(1).and_then(|i| entries.get(i));
    entry.is_some_and(|e| matches!(e.kind, RangeKind::Subquery { .. }))
}

/// Alias of range-table entry `rt` (1-based), or `fallback` when the entry is missing.
pub(crate) fn target_alias(entries: &[RangeEntry], rt: u32, fallback: &str) -> String {
    match (rt as usize).checked_sub(1).and_then(|i| entries.get(i)) {
        Some(e) => e.alias.clone(),
        None => fallback.to_string(),
    }
}

/// Record the functions and sequences an expression depends on (plan invalidation).
pub(crate) fn note_expr_deps(st: &mut PlannerState, e: &BoundExpr) {
    let mut funcs: Vec<Oid> = Vec::new();
    let mut seqs: Vec<Oid> = Vec::new();
    e.walk(&mut |x: &BoundExpr| -> bool {
        if let ExprKind::FuncCall(f) = &x.kind {
            funcs.push(f.func);
            if f.name == "nextval" {
                if let Some(ExprKind::Const(Datum::Oid(seq))) = f.args.first().map(|a| &a.kind) {
                    seqs.push(*seq);
                }
            }
        }
        true
    });
    for f in funcs {
        if !st.dep_functions.contains(&f) {
            st.dep_functions.push(f);
        }
    }
    for s in seqs {
        st.note_dependency(s);
    }
}

/// `tableoid` system column attnum.
pub(crate) const TABLEOID_ATTNUM: i16 = -6;
use crate::planner::CTID_ATTNUM;

/// Slot of a column of the DML target row (`attnum - 1`). Whole-row references and the system columns
/// of a row that is not read from a scan or changed by the statement are not supported.
pub(crate) fn row_slot(c: &ColumnRef, ncols: u32) -> Result<u32> {
    if c.attnum < 1 {
        return Err(PgError::unimplemented("PLN-17", "whole-row or system column reference in a DML expression"));
    }
    let a = c.attnum as u32;
    if a > ncols {
        return Err(PgError::internal(format!("column reference {a} is outside the DML target row")));
    }
    Ok(a - 1)
}

/// Slot of a reference to the target relation `rt` (level 0) in a row laid out as the table row.
fn target_slot(c: &ColumnRef, rt: u32, ncols: u32) -> Result<u32> {
    if c.levels_up != 0 || c.rt_index != rt {
        return Err(PgError::internal("unexpected column reference in a DML expression"));
    }
    row_slot(c, ncols)
}

/// Slot of a FROM/USING column: `from_base + k`, where `k` is the position of the column in the
/// flattened FROM output (`from_vars`, the planner's bind-time vars of the FROM plan).
fn from_slot(c: &ColumnRef, from_vars: &[BoundExpr], from_base: u32) -> Result<u32> {
    if c.levels_up != 0 {
        return Err(PgError::internal("unexpected outer column reference in a DML expression"));
    }
    match from_vars.iter().position(|v| matches!(&v.kind, ExprKind::Column(vc) if vc == c)) {
        Some(k) => Ok(from_base + k as u32),
        None => Err(PgError::internal("column reference not found in the DML input")),
    }
}

/// UPDATE/DELETE input row: `table row (ncols) ++ rowid ++ system columns of the target ++ FROM columns`;
/// `from_vars` names everything after the rowid.
fn dml_input_slot(c: &ColumnRef, target_rt: u32, ncols: u32, from_vars: &[BoundExpr]) -> Result<u32> {
    if c.levels_up == 0 && c.rt_index == target_rt && c.attnum >= 0 {
        return row_slot(c, ncols);
    }
    from_slot(c, from_vars, ncols + 1)
}

/// UPDATE/DELETE RETURNING input row: `new/deleted table row (ncols) ++ what follows the rowid`.
fn dml_returning_slot(c: &ColumnRef, target_rt: u32, ncols: u32, from_vars: &[BoundExpr], system: &[i16]) -> Result<u32> {
    if c.levels_up == 0 && c.rt_index == target_rt {
        if let Some(k) = returned_system_slot(c.attnum, system) {
            return Ok(ncols + from_vars.len() as u32 + k);
        }
    }
    if c.levels_up == 0 && c.rt_index == target_rt {
        return row_slot(c, ncols);
    }
    from_slot(c, from_vars, ncols)
}

/// Position of the system column `attnum` among those the executor appends to a row of the RETURNING
/// input: `tableoid`, then `ModifyTableNode::returning_system`.
pub(crate) fn returned_system_slot(attnum: i16, system: &[i16]) -> Option<u32> {
    if attnum == TABLEOID_ATTNUM {
        return Some(0);
    }
    system.iter().position(|a| *a == attnum).map(|k| k as u32 + 1)
}

/// The system columns a RETURNING list reads of the row versions `rows` (range table indexes).
pub(crate) fn returning_system(entries: &[TargetEntry], rows: &[u32]) -> Result<Vec<i16>> {
    let exprs: Vec<&BoundExpr> = entries.iter().map(|t| &t.expr).collect();
    let read = build::dml_extras(&[], &[], &exprs)?;
    let mut attrs: Vec<i16> = read.system.iter().filter(|(rt, _)| rows.contains(rt)).map(|(_, a)| *a).collect();
    attrs.sort_unstable();
    attrs.dedup();
    Ok(attrs)
}

/// `ModifyTableNode::returning_routed_system` for an INSERT into `target`, `rows` being the entries that name
/// the inserted row.
pub(crate) fn reads_routed_system(st: &PlannerState, target: Oid, entries: &[TargetEntry], rows: &[u32]) -> Result<bool> {
    Ok(st.ctx.env.snapshot().is_partitioned(target) && returning_system(entries, rows)?.iter().any(|a| *a <= -2))
}

/// INSERT ON CONFLICT: `existing row (ncols) ++ excluded row (ncols) ++ system` (of the existing row).
fn conflict_slot(c: &ColumnRef, excluded_rt: u32, ncols: u32, system: &[i16]) -> Result<u32> {
    if c.levels_up != 0 {
        return Err(PgError::internal("unexpected outer column reference in ON CONFLICT"));
    }
    if c.rt_index == 1 && build::is_stored_system_column(c.attnum) {
        let k = system.iter().position(|a| *a == c.attnum);
        let k = k.ok_or_else(|| PgError::internal("system column not found in the ON CONFLICT input"))?;
        return Ok(2 * ncols + k as u32);
    }
    if c.rt_index == 1 {
        row_slot(c, ncols)
    } else if c.rt_index == excluded_rt {
        Ok(ncols + row_slot(c, ncols)?)
    } else {
        Err(PgError::internal("unexpected column reference in ON CONFLICT"))
    }
}

/// Rewrite every level-0 `Column` of `e` into `InputRef(map(column))`, bottom-up. Sub-plan
/// arguments are rewritten too (they are evaluated over the same input row).
pub(crate) fn remap_columns(e: BoundExpr, map: &dyn Fn(&ColumnRef) -> Result<u32>) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let slot = match &x.kind {
            ExprKind::Column(c) => Some(map(c)?),
            _ => None,
        };
        match slot {
            Some(s) => Ok(BoundExpr::input_ref(s, x.ty)),
            None => Ok(x),
        }
    })
}

/// `SetToDefault` must have been replaced by the time an expression reaches the plan.
pub(crate) fn reject_default(e: &BoundExpr) -> Result<()> {
    if e.any(&mut |x: &BoundExpr| matches!(x.kind, ExprKind::SetToDefault { .. })) {
        return Err(PgError::new(FEATURE_NOT_SUPPORTED, "DEFAULT is not allowed in this context"));
    }
    Ok(())
}

/// The value a column gets when the statement says DEFAULT (or supplies nothing): the column's default
/// expression (over no input row) or NULL.
pub(crate) fn default_expr(st: &mut PlannerState, target: &TargetTable, attnum: i16) -> Result<BoundExpr> {
    let col = column_of(target, attnum)?;
    match &col.default {
        Some(d) => {
            if d.any(&mut |x: &BoundExpr| matches!(x.kind, ExprKind::Column(_))) {
                return Err(PgError::internal("column default references a column"));
            }
            note_expr_deps(st, d);
            Ok(d.clone())
        }
        None => {
            let null = BoundExpr::null(col.ty);
            // rewriteHandler.c `build_column_default`: a domain-typed column without a default gets
            // `coerce_to_domain(NULL)`, so the domain's NOT NULL / CHECK constraints still apply.
            let is_domain =
                pgarbor_types::TypeEnv::type_info(st.ctx.env, col.ty.oid).is_some_and(|t| t.typtype == b'd');
            if !is_domain {
                return Ok(null);
            }
            Ok(BoundExpr::new(
                ExprKind::CoerceToDomain(Box::new(pgarbor_sql::ir::CoerceToDomain {
                    arg: null,
                    domain: col.ty.oid,
                    form: pgarbor_sql::ir::CoercionForm::Implicit,
                    pos: None,
                })),
                col.ty,
            ))
        }
    }
}

/// Lower one value of a DML statement for column `attnum`: DEFAULT becomes the column default, then
/// constant folding and sub-link planning. Column references are still bind-time (remapped later).
pub(crate) fn lower_value(st: &mut PlannerState, e: BoundExpr, target: &TargetTable, attnum: i16) -> Result<BoundExpr> {
    let e = if matches!(e.kind, ExprKind::SetToDefault { .. }) { default_expr(st, target, attnum)? } else { e };
    let e = simplify::simplify_expr(st, e)?;
    let e = subplan::process_sublinks(st, e)?;
    reject_default(&e)?;
    Ok(e)
}

/// `(attnum, is_default)` for every target column an assignment sets (PG `SetToDefault` detection).
fn assignment_defaults(a: &Assignment) -> Vec<(i16, bool)> {
    let is_default = |e: &BoundExpr| matches!(e.kind, ExprKind::SetToDefault { .. });
    if let [only] = a.targets.as_slice() {
        return vec![(only.attnum, is_default(&a.value))];
    }
    match &a.value.kind {
        ExprKind::Row(row) => a.targets.iter().zip(row.args.iter()).map(|(t, e)| (t.attnum, is_default(e))).collect(),
        _ => a.targets.iter().map(|t| (t.attnum, false)).collect(),
    }
}

/// PG `rewriteTargetListIU` for UPDATE and ON CONFLICT DO UPDATE: identity GENERATED ALWAYS and generated
/// columns can only be assigned DEFAULT. Checked in column order, like PG.
pub(crate) fn check_update_targets(target: &TargetTable, assigns: &[Assignment]) -> Result<()> {
    let mut assigned: Vec<(i16, bool)> = Vec::new();
    for a in assigns {
        assigned.extend(assignment_defaults(a));
    }
    for col in target.columns.iter() {
        let non_default = assigned.iter().any(|(n, d)| *n == col.attnum && !*d);
        if !non_default {
            continue;
        }
        if matches!(col.identity, Some(IdentityKind::Always)) {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("column \"{}\" can only be updated to DEFAULT", col.name),
            )
            .with_detail(format!("Column \"{}\" is an identity column defined as GENERATED ALWAYS.", col.name)));
        }
        if col.generated.is_some() {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("column \"{}\" can only be updated to DEFAULT", col.name),
            )
            .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
        }
    }
    Ok(())
}

/// PG `rewriteTargetListIU` for INSERT ... SELECT: identity GENERATED ALWAYS (unless OVERRIDING) and
/// generated columns cannot receive a non-DEFAULT value. VALUES sources are checked by the binder.
fn check_query_insert(target: &TargetTable, columns: &[i16], overriding: Option<Overriding>) -> Result<()> {
    for col in target.columns.iter() {
        if col.dropped || !columns.contains(&col.attnum) {
            continue;
        }
        if matches!(col.identity, Some(IdentityKind::Always))
            && overriding != Some(Overriding::System)
            && overriding != Some(Overriding::User)
        {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name),
            )
            .with_detail(format!(
                "Column \"{}\" is an identity column defined as GENERATED ALWAYS.",
                col.name
            ))
            .with_hint("Use OVERRIDING SYSTEM VALUE to override."));
        }
        if col.generated.is_some() {
            return Err(PgError::new(
                GENERATED_ALWAYS,
                format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name),
            )
            .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
        }
    }
    Ok(())
}

/// Lower one assignment into `(attnum, value)` pairs (values still bind-time). A multi-column SET takes
/// a row constructor (one value per column) or a row sub-link (one field selection per column).
pub(crate) fn lower_assignment(st: &mut PlannerState, target: &TargetTable, a: &Assignment) -> Result<Vec<(i16, BoundExpr)>> {
    if row_source(a).is_some() {
        // One sub-plan evaluates the row; each target column selects its field from that row.
        let whole = plan_row_source(st, a)?;
        return assign_fields(st, target, a, &whole);
    }
    if let [only] = a.targets.as_slice() {
        let v = lower_value(st, a.value.clone(), target, only.attnum)?;
        return Ok(vec![(only.attnum, v)]);
    }
    match &a.value.kind {
        ExprKind::Row(row) => {
            if row.args.len() != a.targets.len() {
                return Err(PgError::new(SYNTAX_ERROR, "number of columns does not match number of values"));
            }
            let mut out = Vec::with_capacity(a.targets.len());
            for (t, arg) in a.targets.iter().zip(row.args.iter()) {
                let v = lower_value(st, arg.clone(), target, t.attnum)?;
                out.push((t.attnum, v));
            }
            Ok(out)
        }
        _ => Err(PgError::internal("multi-column assignment value is neither a row nor a sub-link")),
    }
}

/// The sub-select of `(a, b) = (SELECT ..)` (PG `MULTIEXPR_SUBLINK`); `None` for any other assignment.
pub(crate) fn row_source(a: &Assignment) -> Option<&SubLink> {
    row_sublink(a).map(|(_, link)| link)
}

/// The row sub-link of an assignment: its whole value, or the one that the new column values of
/// `(a[1], b) = (SELECT ..)` select their fields from.
fn row_sublink(a: &Assignment) -> Option<(BoundExpr, &SubLink)> {
    fn find(e: &BoundExpr) -> Option<(&BoundExpr, &SubLink)> {
        match &e.kind {
            ExprKind::SubLink(link) if link.kind == SubLinkKind::Row => Some((e, link)),
            ExprKind::Row(row) => row.args.iter().find_map(find),
            ExprKind::FieldSelect(sel) => find(&sel.arg),
            ExprKind::FieldAssign(f) => find(&f.value).or_else(|| find(&f.container)),
            ExprKind::SubscriptAssign(s) => find(&s.value).or_else(|| find(&s.container)),
            _ => None,
        }
    }
    find(&a.value).map(|(e, link)| (e.clone(), link))
}

/// Plan the sub-select of [`row_source`].
pub(crate) fn plan_row_source(st: &mut PlannerState, a: &Assignment) -> Result<BoundExpr> {
    let source = row_sublink(a).map(|(e, _)| e).ok_or_else(|| PgError::internal("assignment without a row sub-select"))?;
    let whole = simplify::simplify_expr(st, source)?;
    let whole = subplan::process_sublinks(st, whole)?;
    reject_default(&whole)?;
    Ok(whole)
}

/// Each target column of `a` takes its field of the planned row `whole`.
pub(crate) fn assign_fields(st: &mut PlannerState, target: &TargetTable, a: &Assignment, whole: &BoundExpr) -> Result<Vec<(i16, BoundExpr)>> {
    if matches!(a.value.kind, ExprKind::SubLink(_)) {
        let field = |(t, field): (&AssignTarget, i16)| {
            let sel = FieldSelect { arg: whole.clone(), field, field_name: t.name.clone() };
            (t.attnum, BoundExpr::new(ExprKind::FieldSelect(Box::new(sel)), t.ty))
        };
        return Ok(a.targets.iter().zip(1i16..).map(field).collect());
    }
    // New column values that select from the sub-select themselves: the planned row takes its place.
    let values: &[BoundExpr] = match &a.value.kind {
        ExprKind::Row(row) if a.targets.len() > 1 => &row.args,
        _ => std::slice::from_ref(&a.value),
    };
    let mut out = Vec::with_capacity(a.targets.len());
    for (t, value) in a.targets.iter().zip(values) {
        let held = value.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            match &x.kind {
                ExprKind::SubLink(link) if link.kind == SubLinkKind::Row => Ok(BoundExpr::new(ExprKind::InputRef(u32::MAX), x.ty)),
                _ => Ok(x),
            }
        })?;
        let lowered = lower_value(st, held, target, t.attnum)?;
        let placed = lowered.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            match x.kind {
                ExprKind::InputRef(u32::MAX) => Ok(whole.clone()),
                _ => Ok(x),
            }
        })?;
        out.push((t.attnum, placed));
    }
    Ok(out)
}

/// Rewrite the stored generated columns of the target as expressions over the NEW row (`InputRef(attnum-1)`).
pub(crate) fn generated_exprs(st: &mut PlannerState, target: &TargetTable) -> Result<Vec<(i16, BoundExpr)>> {
    let ncols = target.columns.len() as u32;
    let mut out = Vec::new();
    for col in target.columns.iter() {
        if col.dropped {
            continue;
        }
        if let Some((GeneratedKind::Stored, expr)) = &col.generated {
            let e = simplify::simplify_expr(st, expr.clone())?;
            note_expr_deps(st, &e);
            // `tableoid` in a generation expression is the target relation's OID (PG stores the OID of
            // the table the row is written to); it is not a column of the row being computed.
            let target_oid = target.oid;
            let e = e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
                let is_tableoid = matches!(&x.kind, ExprKind::Column(c)
                    if c.levels_up == 0 && c.rt_index == 1 && c.attnum == TABLEOID_ATTNUM);
                if is_tableoid {
                    return Ok(BoundExpr::new(ExprKind::Const(Datum::Oid(target_oid)), TypeId::OID));
                }
                Ok(x)
            })?;
            let e = remap_columns(e, &|c: &ColumnRef| target_slot(c, 1, ncols))?;
            out.push((col.attnum, e));
        }
    }
    Ok(out)
}

/// Whole-row and `tableoid` references of an expression over the new row, spelled out.
fn target_row(e: BoundExpr, target: &TargetTable) -> Result<BoundExpr> {
    spell_out_row(e, target.oid, target.columns.iter().map(|c| (c.name.as_str(), c.ty, c.dropped)))
}

/// CHECK constraints over the NEW row (`InputRef(attnum-1)`).
pub(crate) fn target_checks(target: &TargetTable) -> Result<Vec<(Oid, String, BoundExpr)>> {
    let ncols = target.columns.len() as u32;
    let mut out = Vec::with_capacity(target.checks.len());
    for c in target.checks.iter() {
        let e = target_row(c.expr.clone(), target)?;
        let e = remap_columns(e, &|cr: &ColumnRef| target_slot(cr, 1, ncols))?;
        out.push((c.constraint, c.name.clone(), e));
    }
    Ok(out)
}

/// The new row is checked before it has a place: its `ctid` is (InvalidBlockNumber,0).
fn unstored_ctid(mut e: BoundExpr) -> Result<BoundExpr> {
    pgarbor_sql::binder::rule_walk::walk_expr(&mut e, 0, &mut |x, depth| {
        if matches!(&x.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == 1 && c.attnum == CTID_ATTNUM) {
            *x = BoundExpr::constant(pgarbor_types::Datum::Int8(i64::from(u32::MAX) << 16), TypeId::TID);
        }
        Ok(false)
    })?;
    Ok(e)
}

/// The system columns a check option reads, which follow the row's columns (see `WCO_SYSTEM_COLUMNS`).
/// `tableoid` is that of the relation that holds the row, which may be a partition or a child of the
/// target. The others are there for a stored row only.
fn wco_system_columns(e: BoundExpr, ncols: u32, stored: bool) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let ExprKind::Column(c) = &x.kind else { return Ok(x) };
        let system = c.levels_up == 0 && c.rt_index == 1 && c.attnum < 0;
        let k = u32::from(c.attnum.unsigned_abs()).wrapping_sub(1);
        if system && k < WCO_SYSTEM_COLUMNS && (stored || c.attnum == TABLEOID_ATTNUM) {
            return Ok(BoundExpr::new(ExprKind::InputRef(ncols + k), x.ty));
        }
        Ok(x)
    })
}

/// WITH CHECK OPTIONs over the NEW row (`InputRef(attnum-1)`) and its system columns, sub-links planned.
pub(crate) fn target_wco(st: &mut PlannerState, target: &TargetTable) -> Result<Vec<pgarbor_sql::ir::TargetWco>> {
    let ncols = target.columns.len() as u32;
    let mut out = Vec::with_capacity(target.wco.len());
    for w in target.wco.iter() {
        // A conflicting row is stored already, and a view's check option runs after the write: both read
        // the system columns of the row. The policies check a new row before it is stored.
        let stored = matches!(w.kind, WcoKind::ViewCheck | WcoKind::ViewConflict | WcoKind::RlsConflict);
        let e = if stored { w.expr.clone() } else { unstored_ctid(w.expr.clone())? };
        let e = simplify::simplify_expr(st, e)?;
        let e = target_row(wco_system_columns(subplan::process_sublinks(st, e)?, ncols, stored)?, target)?;
        let e = remap_columns(e, &|cr: &ColumnRef| target_slot(cr, 1, ncols))?;
        out.push(pgarbor_sql::ir::TargetWco { kind: w.kind, relname: w.relname.clone(), polname: w.polname.clone(), expr: e });
    }
    Ok(out)
}

/// Slot of a reference to the `old` or `new` row, which follow the `base` columns of the RETURNING input
/// (see `ModifyTableNode::returning_versions`); `None` for any other reference.
fn version_slot(c: &ColumnRef, old_rt: u32, new_rt: u32, base: u32, ncols: u32, system: &[i16]) -> Option<Result<u32>> {
    let start = match c.rt_index {
        _ if c.levels_up != 0 => return None,
        rt if rt == old_rt => base,
        rt if rt == new_rt => base + ncols + 1 + system.len() as u32,
        _ => return None,
    };
    Some(match returned_system_slot(c.attnum, system) {
        Some(k) => Ok(start + ncols + k),
        None => row_slot(c, ncols).map(|slot| start + slot),
    })
}

/// Where the whole rows that a data-modifying statement reads come from.
pub(crate) struct WholeRows<'a> {
    pub target: &'a TargetTable,
    /// The range table indexes of the target and its row versions, and whether the row may be missing.
    pub versions: &'a [(u32, bool)],
    /// The bind-time vars of the FROM items, with their `tableoid` where a row may be missing.
    pub input: &'a [BoundExpr],
}

impl WholeRows<'_> {
    /// `e` with whole-row references spelled out as row constructors, which are NULL for a missing row.
    pub(crate) fn spell_out(&self, e: BoundExpr) -> Result<BoundExpr> {
        e.transform(&mut |x: BoundExpr| {
            Ok(match &x.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0 => self.row(c.rt_index, x.ty).unwrap_or(x),
                _ => x,
            })
        })
    }

    fn row(&self, rt: u32, ty: TypeId) -> Option<BoundExpr> {
        let (args, names, identity): (Vec<BoundExpr>, Vec<String>, _);
        match self.versions.iter().find(|(version, _)| *version == rt) {
            Some((_, may_be_missing)) => {
                let columns = &self.target.columns;
                args = columns.iter().map(|c| row_field(rt, c.attnum, c.ty, c.dropped)).collect();
                names = columns.iter().map(|c| c.name.clone()).collect();
                identity = may_be_missing.then(|| BoundExpr::column(0, rt, TABLEOID_ATTNUM, TypeId::OID));
            }
            None => {
                let attr = |v: &BoundExpr| match &v.kind {
                    ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt => Some(c.attnum),
                    _ => None,
                };
                let mut fields: Vec<(i16, TypeId)> =
                    self.input.iter().filter_map(|v| attr(v).filter(|n| *n > 0).map(|n| (n, v.ty))).collect();
                fields.sort_unstable_by_key(|(attnum, _)| *attnum);
                fields.dedup_by_key(|(attnum, _)| *attnum);
                identity = self.input.iter().find(|v| attr(v) == Some(TABLEOID_ATTNUM)).cloned();
                if fields.is_empty() && identity.is_none() {
                    return None;
                }
                args = fields.iter().map(|(attnum, ty)| row_field(rt, *attnum, *ty, ty.oid == 0)).collect();
                names = (1..=args.len()).map(|i| format!("f{i}")).collect();
            }
        }
        let row = BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty);
        let Some(arg) = identity else { return Some(row) };
        let missing = NullTest { arg, is_null: true, row_semantics: false };
        let cond = BoundExpr::new(ExprKind::NullTest(Box::new(missing)), TypeId::BOOL);
        let arms = vec![CaseArm { cond, result: BoundExpr::null(ty) }];
        Some(BoundExpr::new(ExprKind::Case(Box::new(CaseExpr { arg: None, arms, default: Some(Box::new(row)) })), ty))
    }
}

fn row_field(rt: u32, attnum: i16, ty: TypeId, dropped: bool) -> BoundExpr {
    if dropped { BoundExpr::null(TypeId::TEXT) } else { BoundExpr::column(0, rt, attnum, ty) }
}

/// Lower a RETURNING list: simplify, plan sub-links, spell out `rows`, map columns with `map`. Returns the expressions and
/// the RowDescription-style output slots.
pub(crate) fn lower_returning(
    st: &mut PlannerState,
    entries: &[TargetEntry],
    rows: &WholeRows<'_>,
    map: &dyn Fn(&ColumnRef) -> Result<u32>,
) -> Result<(Vec<BoundExpr>, Vec<OutCol>)> {
    let mut exprs = Vec::with_capacity(entries.len());
    let mut out = Vec::with_capacity(entries.len());
    for t in entries {
        let e = simplify::simplify_expr(st, t.expr.clone())?;
        let e = subplan::process_sublinks(st, e)?;
        reject_default(&e)?;
        let e = remap_columns(rows.spell_out(e)?, map)?;
        out.push(OutCol { name: t.name.clone(), ty: e.ty });
        exprs.push(e);
    }
    Ok((exprs, out))
}

/// System columns that the `read` expressions of an UPDATE or DELETE take from its input, those of its
/// RETURNING list only for FROM items: of the target it returns the changed row.
/// Mark base tables in `from` (excluding views, virtual catalogs, and subqueries) with PG's
/// `ROW_MARK_REFERENCE` `ctid`, and mark inherited target / `from` base tables with `tableoid`
/// when `from` is non-empty (matching PG 18.7 `returning:679,710`).
fn note_from_identities(
    st: &PlannerState,
    entries: &[RangeEntry],
    target_rt: u32,
    from: &[FromItem],
    extras: &mut build::ScanExtras,
) {
    if from.is_empty() {
        return;
    }
    let snap = st.ctx.env.snapshot();
    let mut note_rt = |rt: u32, is_target: bool| {
        let Some(entry) = (rt as usize).checked_sub(1).and_then(|i| entries.get(i)) else {
            return;
        };
        let RangeKind::Relation { oid, only, pseudo: None, .. } = &entry.kind else {
            return;
        };
        if *oid < pgarbor_common::FIRST_NORMAL_OID {
            return;
        }
        let Some(rel) = snap.relation(*oid) else {
            return;
        };
        if !matches!(
            rel.kind,
            pgarbor_catalog::model::RelKind::Table | pgarbor_catalog::model::RelKind::PartitionedTable
        ) {
            return;
        }
        if !is_target && !extras.rowid.contains(&rt) {
            extras.rowid.push(rt);
        }
        let inherited = !only
            && (rel.kind == pgarbor_catalog::model::RelKind::PartitionedTable
                || rel.had_subclass
                || !snap.inheritance_children(*oid).is_empty());
        if inherited && !extras.identity.contains(&(rt, TABLEOID_ATTNUM)) {
            extras.identity.push((rt, TABLEOID_ATTNUM));
        }
    };
    note_rt(target_rt, true);
    fn walk(from: &[FromItem], f: &mut impl FnMut(u32)) {
        for item in from {
            match item {
                FromItem::Range(rt) => f(*rt),
                FromItem::Join(j) => {
                    walk(std::slice::from_ref(&j.left), f);
                    // Semi/Anti joins do not emit RHS rows or rowids.
                    if !matches!(j.kind, pgarbor_sql::ir::JoinKind::Semi | pgarbor_sql::ir::JoinKind::Anti) {
                        walk(std::slice::from_ref(&j.right), f);
                    }
                }
            }
        }
    }
    walk(from, &mut |rt| {
        if rt != target_rt {
            note_rt(rt, false);
        }
    });
}

fn input_extras(
    st: &PlannerState,
    entries: &[RangeEntry],
    target_rt: u32,
    from: &[FromItem],
    read: &[&BoundExpr],
    returning: &[TargetEntry],
) -> Result<build::ScanExtras> {
    let mut extras = build::dml_extras(entries, from, read)?;
    let returned: Vec<&BoundExpr> = returning.iter().map(|t| &t.expr).collect();
    let returned = build::dml_extras(&[], &[], &returned)?;
    extras.system.extend(returned.system.into_iter().filter(|(rt, _)| *rt != target_rt));
    extras.identity.extend(returned.identity.into_iter().filter(|(rt, _)| *rt != target_rt));
    // The target's row is always there: only its `tableoid` takes a slot.
    extras.identity.retain(|r| *r != (target_rt, 0));
    extras.rowid.push(target_rt);
    note_from_identities(st, entries, target_rt, from, &mut extras);
    Ok(extras)
}

/// Plan the input of UPDATE/DELETE: the target scan (with rowid) joined with the FROM/USING items, with the
/// WHERE conjuncts distributed by pushdown. The join output is `target row ++ rowid ++ system columns of
/// the target ++ FROM columns` (joins output `left ++ right`). Returns the physical input and the
/// bind-time vars of the slots after the rowid (used by [`dml_input_slot`]).
fn dml_input(
    st: &mut PlannerState,
    entries: &[RangeEntry],
    target_rt: u32,
    from: &[FromItem],
    policies: &[BoundExpr],
    where_: Option<&BoundExpr>,
    extras: &build::ScanExtras,
) -> Result<(PlanNode, Vec<BoundExpr>)> {
    let listed = crate::values_any::convert(st, where_)?;
    let where_ = listed.as_ref().or(where_);
    let joins = crate::semijoin_dml::pull_up(st, entries, target_rt, from, where_, extras)?;
    let (entries, extras) = (&joins.sel.range_table[..], &joins.extras);
    let where_ = joins.sel.where_.as_ref();
    let mut scan = build::build_range_scan(st, entries, target_rt, extras)?;
    // PostgreSQL 18.7 loses the conditions of `security_barrier` views over a view whose triggers do the work.
    if !is_triggered_view(entries, target_rt) {
        scan.policies = crate::qual_order::policies(st, policies.to_vec())?;
    }
    if let ScanSource::Table { table, .. } = &scan.source {
        st.stat_readers.iter_mut().filter(|r| r.table == table.oid).for_each(|r| r.secured |= !policies.is_empty());
    }
    // The rows of a system catalog have no rowid either: the executor finds them by OID.
    let catalog = matches!(scan.source, ScanSource::Table { is_virtual: true, .. });
    scan.with_rowid &= !catalog;
    let system = scan.system.len();
    let mut target_lp = build::scan_to_plan(st, entries, scan)?;
    let ncols = target_lp.vars.len().saturating_sub(system);
    build::add_table_identity(&mut target_lp, &extras.identity, false);
    // A view whose INSTEAD OF triggers do the work: its rows have no rowid, the slot is NULL.
    let no_rowid = catalog || is_triggered_view(entries, target_rt);
    let (rowid_var, rowid_col) = planner::rowid_slot(target_rt);
    let rowid = if no_rowid { BoundExpr::null(TypeId::TID) } else { rowid_var };
    let quals = match where_ {
        Some(w) => {
            // A DML target table is never null-extended in its own WHERE clause, so
            // `tableoid IS NULL` (emitted by `virtual_whole_row`) is always false.
            let w = if is_triggered_view(entries, target_rt) {
                w.clone()
            } else {
                w.clone().transform(&mut |e: BoundExpr| {
                    if let ExprKind::NullTest(nt) = &e.kind
                        && !nt.row_semantics
                        && matches!(&nt.arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == target_rt && c.attnum == TABLEOID_ATTNUM)
                    {
                        return Ok(BoundExpr::constant(Datum::Bool(!nt.is_null), TypeId::BOOL));
                    }
                    Ok(e)
                })?
            };
            simplify::simplify_quals(st, simplify::split_conjuncts(w))?
        }
        None => Vec::new(),
    };
    if from.is_empty() {
        let (mut expected, mut out) = (target_lp.vars.clone(), target_lp.out.clone());
        let lp = pushdown::push_down_quals(st, target_lp, quals)?;
        let lp = build::join_pulled(st, lp, &joins.sel, &joins.pulled, extras)?;
        let mut node = planner::plan_logical(st, &lp)?;
        if no_rowid {
            let mut extra_rowmarks: Vec<BoundExpr> = Vec::new();
            if is_triggered_view(entries, target_rt) {
                propagate_view_rowmarks(&mut node, &mut extra_rowmarks);
            }
            expected.push(rowid);
            out.push(rowid_col);
            for v in &extra_rowmarks {
                expected.push(v.clone());
                let name = match &v.kind {
                    ExprKind::Column(c) if c.attnum == TABLEOID_ATTNUM => "tableoid",
                    _ => "ctid",
                };
                out.push(OutCol { name: name.to_string(), ty: v.ty });
            }
            node = project_input(st, node, expected, out);
            return Ok((node, extra_rowmarks));
        }
        let after = expected.split_off(ncols);
        expected.push(rowid);
        expected.extend(after.iter().cloned());
        if node.vars != expected && expected.iter().all(|e| node.vars.contains(e)) {
            out.insert(ncols, rowid_col);
            node = project_input(st, node, expected, out);
        }
        return Ok((node, after));
    }
    let mut items = Vec::with_capacity(from.len());
    for item in from {
        items.push(build::build_from_item(st, entries, item, extras)?);
    }
    let (mut from_lp, join_quals) = join::order_join_tree(st, items, Vec::new())?;
    build::add_table_identity(&mut from_lp, &extras.identity, false);
    let mut from_vars = target_lp.vars[ncols..].to_vec();
    from_vars.extend(from_lp.vars.iter().cloned());
    let target_vars = target_lp.vars[..ncols].to_vec();
    let target_out = target_lp.out[..ncols].to_vec();
    let mut vars = target_lp.vars.clone();
    vars.extend(from_lp.vars.iter().cloned());
    let mut out = target_lp.out.clone();
    out.extend(from_lp.out.iter().cloned());
    let mut rels = target_lp.rels.clone();
    rels.extend(from_lp.rels.iter().copied());
    rels.sort_unstable();
    rels.dedup();
    let joined = LogicalPlan {
        node: LogicalNode::Join(Box::new(LogicalJoin {
            join_type: JoinType::Inner,
            left: target_lp,
            right: from_lp,
            quals: join_quals,
            lateral: false,
            above: None,
            from_list: None,
        })),
        vars,
        out,
        rels,
        level: st.cur_level,
    };
    let lp = pushdown::push_down_quals(st, joined, quals)?;
    let lp = build::join_pulled(st, lp, &joins.sel, &joins.pulled, extras)?;
    let node = planner::plan_logical(st, &lp)?;
    // Sync computed PlaceHolderVar slots emitted by the optimizer into `from_vars`.
    if !st.computed.is_empty() {
        for v in &node.vars {
            if matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(st.cur_level, c.rt_index))) && !from_vars.contains(v) {
                from_vars.push(v.clone());
            }
        }
    }
    // Keep non-target FROM base tables' rowid slots (`ROW_MARK_REFERENCE`) alive across `project_input`
    // so `narrow` does not drop them before EXPLAIN / EPQ.
    for &rt in &extras.rowid {
        if rt != target_rt {
            let (var, _) = planner::rowid_slot(rt);
            if node.vars.contains(&var) && !from_vars.contains(&var) {
                from_vars.push(var);
            }
        }
    }
    // Semi/Anti joins planned inside `plan_logical` drop RHS vars from `node.vars`; align
    // `from_vars` with what `node` actually emits so `project_input` still restores the
    // `target ++ rowid ++ from` slot layout expected by `ModifyTable`.
    from_vars.retain(|v| node.vars.contains(v));
    // The join planner may put the FROM side first: restore the layout.
    let mut expected = target_vars;
    expected.push(rowid);
    expected.extend(from_vars.iter().cloned());
    if no_rowid || (node.vars != expected && expected.iter().all(|e| node.vars.contains(e))) {
        let mut out = target_out;
        out.push(rowid_col);
        for v in &from_vars {
            let i = node.vars.iter().position(|x| x == v).unwrap_or(0);
            out.push(node.out.get(i).cloned().unwrap_or(OutCol { name: "?column?".to_string(), ty: v.ty }));
        }
        return Ok((project_input(st, node, expected, out), from_vars));
    }
    Ok((node, from_vars))
}

/// For an `UPDATE`/`DELETE` on an INSTEAD OF triggered view, find `ROW_MARK_REFERENCE` `ctid`
/// and inherited `tableoid` columns exposed by the inner join inside the view subquery and wire
/// them up through any wrapping `Project` nodes so `narrow::cut_plan` preserves them on the join
/// and base-table scans (matching PG 18.7 `returning:787`).
fn propagate_view_rowmarks(node: &mut PlanNode, out: &mut Vec<BoundExpr>) {
    fn collect_and_wire(n: &mut PlanNode, out: &mut Vec<BoundExpr>) {
        match &mut n.kind {
            NodeKind::Project(p) => {
                collect_and_wire(&mut p.input, out);
                for col in out.iter() {
                    if !n.vars.contains(col) {
                        if let Some(slot) = p.input.vars.iter().position(|v| v == col) {
                            let name = match &col.kind {
                                ExprKind::Column(c) if c.attnum == TABLEOID_ATTNUM => "tableoid",
                                _ => "ctid",
                            };
                            p.exprs.push(BoundExpr::input_ref(slot as u32, col.ty));
                            n.vars.push(col.clone());
                            n.out.push(OutCol { name: name.to_string(), ty: col.ty });
                        }
                    }
                }
            }
            NodeKind::BindCtes(b) => collect_and_wire(&mut b.input, out),
            NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
                let mut found: Vec<BoundExpr> = n
                    .vars
                    .iter()
                    .filter(|v| {
                        matches!(&v.kind, ExprKind::Column(c)
                            if c.levels_up == 0
                                && (c.attnum == planner::ROWID_ATTNUM || c.attnum == TABLEOID_ATTNUM))
                    })
                    .cloned()
                    .collect();
                found.sort_by_key(|v| match &v.kind {
                    ExprKind::Column(c) => (c.attnum == TABLEOID_ATTNUM, c.rt_index),
                    _ => (true, u32::MAX),
                });
                for col in found {
                    if !out.contains(&col) {
                        out.push(col);
                    }
                }
            }
            _ => {}
        }
    }
    collect_and_wire(node, out);
}

/// The system columns of the target among `vars`, the input slots from `first` on.
pub(crate) fn target_system(vars: &[BoundExpr], first: u32, target_rt: u32) -> Vec<(u32, i16)> {
    let of_target = (first..).zip(vars).filter_map(|(slot, v)| match &v.kind {
        ExprKind::Column(c) if c.rt_index == target_rt && build::is_stored_system_column(c.attnum) => Some((slot, c.attnum)),
        _ => None,
    });
    of_target.collect()
}

/// Put `exprs` over the input of an UPDATE / DELETE.
fn project_input(st: &mut PlannerState, input: PlanNode, exprs: Vec<BoundExpr>, out: Vec<OutCol>) -> PlanNode {
    let est = input.est;
    let ordering = input.ordering.clone();
    let mut projected = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(input, exprs.clone()))), out);
    projected.vars = exprs;
    projected.est = est;
    projected.ordering = ordering;
    projected
}

// ---------------------------------------------------------------------------------------------
// INSERT
// ---------------------------------------------------------------------------------------------

/// PG `CheckValidResultRel` for the members of the target that the plan reads: a foreign one is a result
/// relation whose handler cannot write. Pruned members are not opened.
fn refuse_foreign_members(st: &PlannerState, target: Oid, node: &PlanNode, verb: &str) -> Result<()> {
    if let NodeKind::ForeignScan(scan) = &node.kind {
        if st.ctx.env.inheritance_members(target).contains(&scan.table.oid) {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot {verb} foreign table \"{}\"", scan.table.name)));
        }
    }
    node.children().into_iter().try_for_each(|child| refuse_foreign_members(st, target, child, verb))
}

fn plan_insert_inner(st: &mut PlannerState, ins: &BoundInsert) -> Result<PlanNode> {
    let target = &ins.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;

    // Supplied columns that OVERRIDING USER VALUE discards: their defaults are used instead.
    let mut kept: Vec<usize> = Vec::with_capacity(ins.columns.len());
    for (pos, attnum) in ins.columns.iter().enumerate() {
        let col = column_of(target, *attnum)?;
        if ins.overriding == Some(Overriding::User) && col.identity.is_some() {
            continue;
        }
        kept.push(pos);
    }
    let kept_attnums: Vec<i16> = kept.iter().map(|&p| ins.columns[p]).collect();

    let mut input = match &ins.source {
        InsertSource::Values(rows) => values_input(st, ins, rows, &kept)?,
        InsertSource::Query(q) => {
            check_query_insert(target, &ins.columns, ins.overriding)?;
            query_input(st, q, ins, &kept)?
        }
        InsertSource::DefaultValues => {
            st.new_node(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), Vec::new())
        }
    };

    // Defaults for every live column the input does not supply (stored generated columns are computed below).
    let mut defaults = Vec::new();
    for col in target.columns.iter() {
        if col.dropped || kept_attnums.contains(&col.attnum) {
            continue;
        }
        if matches!(col.generated, Some((GeneratedKind::Stored, _))) {
            continue;
        }
        let e = default_expr(st, target, col.attnum)?;
        let e = simplify::simplify_expr(st, e)?;
        defaults.push((col.attnum, e));
    }
    let supplied_checks = defer_domain_checks(&mut input, &kept_attnums, &defaults);

    let generated = generated_exprs(st, target)?;

    let on_conflict = match &ins.on_conflict {
        None => None,
        Some(oc) => {
            let mut conflict_system = Vec::new();
            if let ConflictAction::DoUpdate { assignments, where_ } = &oc.action {
                let read: Vec<&BoundExpr> = where_.iter().chain(assignments.iter().map(|a| &a.value)).collect();
                conflict_system = build::dml_extras(&[], &[], &read)?.system_of(1);
            }
            let action = match &oc.action {
                ConflictAction::DoNothing => ConflictPlanAction::DoNothing,
                ConflictAction::DoUpdate { assignments, where_ } => {
                    check_update_targets(target, assignments)?;
                    let mut pairs = Vec::new();
                    for a in assignments {
                        pairs.extend(lower_assignment(st, target, a)?);
                    }
                    let excluded_rt = oc.excluded_rt;
                    st.dml_rows.entry(st.current_level()).or_default().excluded_rt = excluded_rt;
                    let map = |c: &ColumnRef| conflict_slot(c, excluded_rt, ncols, &conflict_system);
                    let rows = WholeRows { target, versions: &[(1, false), (excluded_rt, false)], input: &[] };
                    let mut mapped = Vec::with_capacity(pairs.len());
                    for (attnum, e) in pairs {
                        mapped.push((attnum, remap_columns(rows.spell_out(e)?, &map)?));
                    }
                    let where_ = match where_ {
                        Some(w) => {
                            let w = simplify::simplify_expr(st, w.clone())?;
                            let w = subplan::process_sublinks(st, w)?;
                            reject_default(&w)?;
                            Some(remap_columns(rows.spell_out(w)?, &map)?)
                        }
                        None => None,
                    };
                    ConflictPlanAction::DoUpdate { assignments: mapped, where_ }
                }
            };
            Some(ConflictSpec {
                arbiter_indexes: oc.arbiter.indexes.clone(),
                any_unique: oc.arbiter.any_unique,
                system: conflict_system,
                action,
            })
        }
    };

    // Target relation is range table entry 1 (`ncols`-slot table row for RETURNING).
    // `tableoid` reads the slot the executor appends after the RETURNING input (the relation
    // that stored the row, e.g. the leaf partition; amendment pgarbor-plan-05).
    let system = returning_system(&ins.returning, &[1, ins.old_rt, ins.new_rt])?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().returning(1, ins.old_rt, ins.new_rt, Vec::new(), &system);
    let ret_map = |c: &ColumnRef| {
        let base = ncols + 1 + system.len() as u32;
        if let Some(slot) = version_slot(c, ins.old_rt, ins.new_rt, base, ncols, &system) {
            return slot;
        }
        match returned_system_slot(c.attnum, &system).filter(|_| c.levels_up == 0 && c.rt_index == 1) {
            Some(k) => Ok(ncols + k),
            None => target_slot(c, 1, ncols),
        }
    };
    let rows = WholeRows { target, versions: &[(1, false), (ins.old_rt, true), (ins.new_rt, true)], input: &[] };
    let (returning, out) = lower_returning(st, &ins.returning, &rows, &ret_map)?;

    let table = table_ref(target, &target_alias(&ins.range_table, 1, &target.name));
    let members = Vec::new();
    let node = ModifyTableNode {
        op: ModifyOp::Insert,
        target: ModifyTarget { table, rt: 1, members, meta: target.clone(), checks: target_checks(target)?, wco: target_wco(st, target)? },
        input,
        rowid_slot: None,
        insert: Some(InsertSpec { columns: kept_attnums, defaults, supplied_checks, generated, on_conflict }),
        update: None,
        returning,
        returning_extra_from: None,
        target_system: Vec::new(),
        returning_system: system,
        returning_versions: ins.old_rt != 0 || ins.new_rt != 0,
        returning_routed_system: reads_routed_system(st, ins.target.oid, &ins.returning, &[1, ins.new_rt])?,
        returning_routed_old_system: false,
        merge: None,
    };
    Ok(st.new_node(NodeKind::ModifyTable(Box::new(node)), out))
}

/// `true` for a plain `Const` datum that needs no lowering, sub-plan handling, simplification,
/// volatility/SRF checks, or `regclass` dependency recording.
#[inline]
pub(crate) fn is_plain_const(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::Const(_)) && e.ty.oid != pgarbor_types::oids::REGCLASS
}

/// INSERT ... VALUES: a `ValuesScan` over the kept columns, DEFAULT cells replaced by the column default.
fn values_input(st: &mut PlannerState, ins: &BoundInsert, rows: &[Vec<BoundExpr>], kept: &[usize]) -> Result<PlanNode> {
    let target = &ins.target;
    let ncols = kept.len();
    let expected_len = ins.columns.len();
    let identity_kept = ncols == expected_len && kept.iter().enumerate().all(|(i, &p)| i == p);
    let mut out_rows = Vec::with_capacity(rows.len());
    let mut all_const = true;
    for row in rows {
        if row.len() != expected_len {
            return Err(PgError::internal("INSERT VALUES row does not match the column list"));
        }
        if identity_kept && all_const && row.iter().all(is_plain_const) {
            out_rows.push(row.clone());
            continue;
        }
        let mut cells = Vec::with_capacity(ncols);
        for &p in kept {
            let src = &row[p];
            if matches!(src.kind, ExprKind::Const(_)) {
                if all_const && src.ty.oid == pgarbor_types::oids::REGCLASS {
                    all_const = false;
                }
                cells.push(src.clone());
            } else {
                let attnum = ins.columns[p];
                let lowered = lower_value(st, src.clone(), target, attnum)?;
                if all_const && !is_plain_const(&lowered) {
                    all_const = false;
                }
                cells.push(lowered);
            }
        }
        out_rows.push(cells);
    }
    let mut out = Vec::with_capacity(ncols);
    for &p in kept {
        let col = column_of(target, ins.columns[p])?;
        out.push(OutCol { name: col.name.clone(), ty: col.ty });
    }
    // PG: a single-row INSERT ... VALUES has no VALUES range table entry; it plans as a Result over the
    // row's expressions (EXPLAIN shows `Result`, not `Values Scan`).
    if out_rows.len() == 1 {
        let exprs = out_rows.remove(0);
        return Ok(st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter: None, unscanned: Vec::new() }), out));
    }
    Ok(st.new_node(NodeKind::ValuesScan(ValuesScan::new_const_checked(out_rows, None, all_const)), out))
}

/// PostgreSQL computes the new row's columns in attnum order, so a supplied value's domain check runs
/// after the defaults (`nextval`) of earlier columns: a failing check still consumes their values.
/// Where that order is observable, take the `CoerceToDomain` off the input column and return it as a
/// check for the executor to run between the defaults.
fn defer_domain_checks(input: &mut PlanNode, columns: &[i16], defaults: &[(i16, BoundExpr)]) -> Vec<(i16, BoundExpr)> {
    let mut checks = Vec::new();
    for (k, &attnum) in columns.iter().enumerate() {
        if !defaults.iter().any(|(d, e)| *d < attnum && !matches!(e.kind, ExprKind::Const(_))) {
            continue;
        }
        let rows: Vec<&mut Vec<BoundExpr>> = match &mut input.kind {
            NodeKind::Result(n) => vec![&mut n.exprs],
            NodeKind::Project(n) => vec![&mut n.exprs],
            NodeKind::ValuesScan(n) if n.all_const => break,
            NodeKind::ValuesScan(n) => n.rows.iter_mut().collect(),
            _ => break,
        };
        let domain_of = |e: &BoundExpr| match &e.kind {
            ExprKind::CoerceToDomain(c) => Some(c.domain),
            _ => None,
        };
        let Some(first) = rows.first().and_then(|r| r.get(k)).cloned() else { continue };
        let Some(domain) = domain_of(&first) else { continue };
        if !rows.iter().all(|r| r.get(k).and_then(domain_of) == Some(domain)) {
            continue;
        }
        for row in rows {
            if let Some(ExprKind::CoerceToDomain(c)) = row.get(k).map(|e| &e.kind) {
                row[k] = c.arg.clone();
            }
        }
        if let ExprKind::CoerceToDomain(mut c) = first.kind {
            c.arg = BoundExpr::input_ref(attnum.max(1) as u32 - 1, c.arg.ty);
            checks.push((attnum, BoundExpr::new(ExprKind::CoerceToDomain(c), first.ty)));
        }
    }
    checks
}

/// INSERT ... SELECT: the planned query, projected down to the kept columns when some were overridden.
fn query_input(st: &mut PlannerState, q: &BoundQuery, ins: &BoundInsert, kept: &[usize]) -> Result<PlanNode> {
    let declared = |attnum: &i16| {
        let snap = st.ctx.env.snapshot();
        (*attnum, snap.relation(ins.target.oid).and_then(|r| r.column(*attnum)).and_then(|c| c.compression))
    };
    let targets: Vec<(i16, Option<u8>)> = ins.columns.iter().map(declared).collect();
    // A query with overridden columns is projected below, which drops what would be added.
    let carried = if kept.len() == targets.len() { carried::carried_query(st.ctx.env, q, &targets)? } else { None };
    let added = carried.as_ref().map_or(0, |c| c.output.len() - q.output.len());
    let root = planner::plan_query_node(st, carried.as_ref().unwrap_or(q))?;
    if root.width() != ins.columns.len() + added {
        return Err(PgError::internal("INSERT source width does not match the column list"));
    }
    if kept.len() == ins.columns.len() {
        return Ok(root);
    }
    let mut exprs = Vec::with_capacity(kept.len());
    let mut out = Vec::with_capacity(kept.len());
    for &p in kept {
        let c = root.out.get(p).ok_or_else(|| PgError::internal("INSERT source column is missing"))?;
        exprs.push(BoundExpr::input_ref(p as u32, c.ty));
        out.push(c.clone());
    }
    Ok(st.new_node(NodeKind::Project(Box::new(ProjectNode::new(root, exprs))), out))
}

// ---------------------------------------------------------------------------------------------
// UPDATE / DELETE
// ---------------------------------------------------------------------------------------------

/// Record columns that appear in a top-level join equality (`target.col = from.col`) in `where_`
/// so `explain.rs` keeps them in `Seq Scan` `Output:` even after equivalence-class simplification
/// replaces the join qual with constant filters (matching PG 18.7 `returning:682`).
pub(crate) const DML_EC_JOIN_LEVEL: &str = "dml_ec_join_level";
pub(crate) const DML_EC_JOIN_TARGET_COLS: &str = "dml_ec_join_target_cols";
pub(crate) const DML_EC_JOIN_FROM_COLS: &str = "dml_ec_join_from_cols";

fn note_dml_ec_join_cols(st: &mut PlannerState, where_: Option<&BoundExpr>, target_rt: u32) {
    let Some(w) = where_ else { return };
    let mut target_mask: u64 = 0;
    let mut from_mask: u64 = 0;
    for q in simplify::split_conjuncts(w.clone()) {
        let ExprKind::Op(o) = &q.kind else { continue };
        if o.args.len() != 2 || o.op.name != "=" {
            continue;
        }
        let (ExprKind::Column(l), ExprKind::Column(r)) = (&o.args[0].kind, &o.args[1].kind) else {
            continue;
        };
        if l.levels_up != 0 || r.levels_up != 0 || l.rt_index == r.rt_index || l.attnum <= 0 || r.attnum <= 0 {
            continue;
        }
        if l.rt_index == target_rt && l.attnum < 64 && r.attnum < 64 {
            target_mask |= 1u64 << l.attnum;
            from_mask |= 1u64 << r.attnum;
        } else if r.rt_index == target_rt && l.attnum < 64 && r.attnum < 64 {
            target_mask |= 1u64 << r.attnum;
            from_mask |= 1u64 << l.attnum;
        }
    }
    if target_mask != 0 || from_mask != 0 {
        st.scratch.insert(DML_EC_JOIN_LEVEL, i64::from(st.current_level()));
        st.scratch.insert(DML_EC_JOIN_TARGET_COLS, target_mask as i64);
        st.scratch.insert(DML_EC_JOIN_FROM_COLS, from_mask as i64);
    }
}

fn plan_update_inner(st: &mut PlannerState, upd: &BoundUpdate) -> Result<PlanNode> {
    let target = &upd.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;
    check_update_targets(target, &upd.assignments)?;

    let carried_reads: Vec<(i16, BoundExpr)> = upd.assignments.iter().filter_map(|a| carried_assignment(st, upd, a)).collect();
    let read: Vec<&BoundExpr> = upd.policies.iter().chain(&upd.where_).chain(upd.assignments.iter().map(|a| &a.value))
        .chain(carried_reads.iter().map(|(_, e)| e))
        .collect();
    let extras = input_extras(st, &upd.range_table, upd.target_rt, &upd.from, &read, &upd.returning)?;
    note_dml_ec_join_cols(st, upd.where_.as_ref(), upd.target_rt);
    st.changed_scan = Some((st.current_level(), upd.target_rt));
    let res = dml_input(st, &upd.range_table, upd.target_rt, &upd.from, &upd.policies, upd.where_.as_ref(), &extras);
    st.changed_scan = None;
    let (input, from_vars) = res?;
    // A constant false WHERE excludes every member, and none is opened.
    if !upd.where_.as_ref().is_some_and(BoundExpr::is_false_const) {
        refuse_foreign_members(st, target.oid, &input, "update")?;
    }

    let mut assignments = Vec::new();
    for a in &upd.assignments {
        assignments.extend(lower_assignment(st, target, a)?);
    }
    let input_map = |c: &ColumnRef| dml_input_slot(c, upd.target_rt, ncols, &from_vars);
    let versions = [(upd.target_rt, false), (upd.old_rt, true), (upd.new_rt, true)];
    let rows = WholeRows { target, versions: &versions, input: &from_vars };
    let mut assign_out = Vec::with_capacity(assignments.len());
    for (attnum, e) in assignments {
        assign_out.push((attnum, remap_columns(rows.spell_out(e)?, &input_map)?));
    }

    let mut carried = Vec::with_capacity(carried_reads.len());
    for (attnum, e) in carried_reads {
        carried.push((attnum, remap_columns(e, &input_map)?));
    }

    let generated = generated_exprs(st, target)?;

    let system = returning_system(&upd.returning, &[upd.target_rt, upd.old_rt, upd.new_rt])?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().returning(upd.target_rt, upd.old_rt, upd.new_rt, from_vars.clone(), &system);
    let ret_map = |c: &ColumnRef| {
        let base = ncols + from_vars.len() as u32 + 1 + system.len() as u32;
        version_slot(c, upd.old_rt, upd.new_rt, base, ncols, &system)
            .unwrap_or_else(|| dml_returning_slot(c, upd.target_rt, ncols, &from_vars, &system))
    };
    let (returning, out) = lower_returning(st, &upd.returning, &rows, &ret_map)?;

    let table = table_ref(target, &target_alias(&upd.range_table, upd.target_rt, &target.name));
    let mut members = Vec::new();
    crate::inherit::changed_members(st, &input, upd.target_rt, &mut members);
    let node = ModifyTableNode {
        op: ModifyOp::Update,
        target: ModifyTarget { table, rt: upd.target_rt, members, meta: target.clone(), checks: target_checks(target)?, wco: target_wco(st, target)? },
        input,
        rowid_slot: Some(ncols),
        insert: None,
        update: Some(UpdateSpec { assignments: assign_out, generated, carried }),
        returning,
        returning_extra_from: Some(ncols + 1),
        target_system: if is_triggered_view(&upd.range_table, upd.target_rt) {
            Vec::new()
        } else {
            target_system(&from_vars, ncols + 1, upd.target_rt)
        },
        returning_system: system,
        returning_versions: upd.old_rt != 0 || upd.new_rt != 0,
        returning_routed_system: reads_routed_system(st, upd.target.oid, &upd.returning, &[upd.target_rt, upd.new_rt])?,
        returning_routed_old_system: reads_routed_system(st, upd.target.oid, &upd.returning, &[upd.old_rt])?,
        merge: None,
    };
    let input_rows = node.input.est.rows;
    let mut root = st.new_node(NodeKind::ModifyTable(Box::new(node)), out);
    if input_rows == 0.0 {
        root.est.rows = 0.0;
    }
    Ok(root)
}

/// For `SET column = other_column`: the method the value has now, if the target declares another.
fn carried_assignment(st: &PlannerState, upd: &BoundUpdate, a: &Assignment) -> Option<(i16, BoundExpr)> {
    let ([to], ExprKind::Column(c)) = (a.targets.as_slice(), &a.value.kind) else { return None };
    if c.levels_up != 0 || c.attnum <= 0 {
        return None;
    }
    let declared = st.ctx.env.snapshot().relation(upd.target.oid).and_then(|r| r.column(to.attnum))?.compression;
    let entry = (c.rt_index as usize).checked_sub(1).and_then(|i| upd.range_table.get(i))?;
    carried::differs(st.ctx.env, &entry.kind, c.attnum, declared)
        .then(|| (to.attnum, carried::method_from_row(c.rt_index, c.attnum, a.value.clone())))
}

fn plan_delete_inner(st: &mut PlannerState, del: &BoundDelete) -> Result<PlanNode> {
    let target = &del.target;
    let ncols = target.columns.len() as u32;
    st.note_relation(target.oid)?;

    let read: Vec<&BoundExpr> = del.policies.iter().chain(&del.where_).collect();
    let extras = input_extras(st, &del.range_table, del.target_rt, &del.using, &read, &del.returning)?;
    st.changed_scan = Some((st.current_level(), del.target_rt));
    let res = dml_input(st, &del.range_table, del.target_rt, &del.using, &del.policies, del.where_.as_ref(), &extras);
    st.changed_scan = None;
    let (input, from_vars) = res?;
    // A constant false WHERE excludes every member, and none is opened.
    if !del.where_.as_ref().is_some_and(BoundExpr::is_false_const) {
        refuse_foreign_members(st, target.oid, &input, "delete from")?;
    }

    let system = returning_system(&del.returning, &[del.target_rt, del.old_rt, del.new_rt])?;
    let level = st.current_level();
    st.dml_rows.entry(level).or_default().returning(del.target_rt, del.old_rt, del.new_rt, from_vars.clone(), &system);
    let ret_map = |c: &ColumnRef| {
        let base = ncols + from_vars.len() as u32 + 1 + system.len() as u32;
        version_slot(c, del.old_rt, del.new_rt, base, ncols, &system)
            .unwrap_or_else(|| dml_returning_slot(c, del.target_rt, ncols, &from_vars, &system))
    };
    let versions = [(del.target_rt, false), (del.old_rt, true), (del.new_rt, true)];
    let rows = WholeRows { target, versions: &versions, input: &from_vars };
    let (returning, out) = lower_returning(st, &del.returning, &rows, &ret_map)?;

    let table = table_ref(target, &target_alias(&del.range_table, del.target_rt, &target.name));
    let mut members = Vec::new();
    crate::inherit::changed_members(st, &input, del.target_rt, &mut members);
    let node = ModifyTableNode {
        op: ModifyOp::Delete,
        target: ModifyTarget { table, rt: del.target_rt, members, meta: target.clone(), checks: target_checks(target)?, wco: target_wco(st, target)? },
        input,
        rowid_slot: Some(ncols),
        insert: None,
        update: None,
        returning,
        returning_extra_from: Some(ncols + 1),
        target_system: if is_triggered_view(&del.range_table, del.target_rt) {
            Vec::new()
        } else {
            target_system(&from_vars, ncols + 1, del.target_rt)
        },
        returning_system: system,
        returning_versions: del.old_rt != 0 || del.new_rt != 0,
        returning_routed_system: false,
        returning_routed_old_system: false,
        merge: None,
    };
    let input_rows = node.input.est.rows;
    let mut root = st.new_node(NodeKind::ModifyTable(Box::new(node)), out);
    if input_rows == 0.0 {
        root.est.rows = 0.0;
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_sql::ir::AssignTarget;

    fn int4() -> TypeId {
        TypeId::of(23)
    }

    fn col(attnum: i16, name: &str, identity: Option<IdentityKind>) -> TargetColumn {
        TargetColumn { attnum, name: name.to_string(), ty: int4(), dropped: false, not_null: false, collation: 0, default: None, identity, generated: None }
    }
    fn table(columns: Vec<TargetColumn>) -> TargetTable {
        TargetTable { oid: 16400, namespace: 2200, schema: "public".to_string(), name: "t".to_string(), kind: RelKind::Table, columns, checks: Vec::new(), wco: Vec::new(), check_as: None, requires: Vec::new() }
    }
    fn colref(rt: u32, attnum: i16) -> ColumnRef { ColumnRef { levels_up: 0, rt_index: rt, attnum, pos: 0 } }

    #[test]
    fn remap_maps_target_columns_to_row_slots() {
        let e = BoundExpr::column(0, 1, 2, int4());
        let mapped = remap_columns(e, &|c: &ColumnRef| target_slot(c, 1, 3)).unwrap();
        assert_eq!(mapped, BoundExpr::input_ref(1, int4()));
    }

    #[test]
    fn update_input_places_from_columns_after_rowid() {
        // Target t(a, b) (ncols = 2); FROM u(d, e) contributes Column(rt 2, attnum 1) and (rt 2, attnum 2).
        let from_vars = vec![BoundExpr::column(0, 2, 1, int4()), BoundExpr::column(0, 2, 2, int4())];
        assert_eq!(dml_input_slot(&colref(1, 2), 1, 2, &from_vars).unwrap(), 1);
        assert_eq!(dml_input_slot(&colref(2, 2), 1, 2, &from_vars).unwrap(), 4);
        // RETURNING drops the rowid slot: the same FROM column is extra column 1 -> slot ncols + 1.
        assert_eq!(dml_returning_slot(&colref(2, 2), 1, 2, &from_vars, &[]).unwrap(), 3);
    }

    #[test]
    fn update_of_identity_always_requires_default() {
        let t = table(vec![col(1, "id", Some(IdentityKind::Always)), col(2, "b", None)]);
        let a = Assignment {
            targets: vec![AssignTarget { attnum: 1, name: "id".to_string(), ty: int4() }],
            value: BoundExpr::constant(Datum::Int4(5), int4()),
        };
        let err = check_update_targets(&t, &[a]).unwrap_err();
        assert_eq!(err.sqlstate.0, *b"428C9");
        assert_eq!(err.message, "column \"id\" can only be updated to DEFAULT");
    }

    #[test]
    fn update_to_default_of_identity_column_is_allowed() {
        let t = table(vec![col(1, "id", Some(IdentityKind::Always))]);
        let a = Assignment {
            targets: vec![AssignTarget { attnum: 1, name: "id".to_string(), ty: int4() }],
            value: BoundExpr::new(ExprKind::SetToDefault { attnum: 1 }, int4()),
        };
        assert!(check_update_targets(&t, &[a]).is_ok());
    }

    #[test]
    fn insert_select_rejects_identity_always_without_override() {
        let t = table(vec![col(1, "id", Some(IdentityKind::Always))]);
        let err = check_query_insert(&t, &[1], None).unwrap_err();
        assert_eq!(err.sqlstate.0, *b"428C9");
        assert!(check_query_insert(&t, &[1], Some(Overriding::System)).is_ok());
    }

    #[test]
    fn conflict_layout_is_existing_then_excluded() {
        assert_eq!(conflict_slot(&colref(1, 2), 2, 3, &[]).unwrap(), 1);
        assert_eq!(conflict_slot(&colref(2, 2), 2, 3, &[]).unwrap(), 4);
        assert!(conflict_slot(&colref(3, 1), 2, 3, &[]).is_err());
    }

    #[test]
    fn level_names_keeps_values_alias_as_star_values() {
        let entry = RangeEntry {
            kind: RangeKind::Values {
                values: pgarbor_sql::ir::BoundValues {
                    rows: vec![vec![BoundExpr::null(TypeId::TEXT)]],
                    types: vec![TypeId::TEXT],
                },
            },
            alias: "v".to_string(),
            columns: vec![pgarbor_sql::ir::RangeColumn {
                name: "person".to_string(),
                ty: TypeId::TEXT,
                dropped: false,
                mark: Default::default(),
            }],
            lateral: false,
            visible: true,
            written_alias: true,
            access: pgarbor_sql::ir::AccessNeeded::default(),
        };
        assert_eq!(level_names(&[entry]), vec![("*VALUES*".to_string(), vec!["column1".to_string()])]);
    }

    #[test]
    fn from_base_tables_carry_rowid_and_inherited_tableoid() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::Persistence;

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mk_table = |name: &str, inherits: Vec<Oid>| CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", int4())],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits,
            extra: Default::default(),
        };
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            t.create_table(&mk_table("parent_t", vec![])).map(|_| ())
        })?;
        let parent_oid = env
            .snapshot()
            .user_relations()
            .find(|r| r.name == "parent_t")
            .map(|r| r.oid)
            .ok_or_else(|| PgError::internal("missing parent_t"))?;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&mk_table("child_t", vec![parent_oid])).map(|_| ()))?;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&mk_table("plain_t", vec![])).map(|_| ()))?;
        let oid_of = |name: &str| {
            env.snapshot()
                .user_relations()
                .find(|r| r.name == name)
                .map(|r| r.oid)
                .ok_or_else(|| PgError::internal(format!("missing {name}")))
        };
        let parent_oid = oid_of("parent_t")?;
        let plain_oid = oid_of("plain_t")?;
        let rel_entry = |oid: Oid, name: &str, alias: &str| RangeEntry {
            kind: RangeKind::Relation {
                oid,
                schema: "public".to_string(),
                name: name.to_string(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: alias.to_string(),
            columns: Vec::new(),
            lateral: false,
            visible: true,
            written_alias: false,
            access: pgarbor_sql::ir::AccessNeeded::default(),
        };
        let entries = vec![
            rel_entry(parent_oid, "parent_t", "p1"),
            rel_entry(parent_oid, "parent_t", "p2"),
            rel_entry(plain_oid, "plain_t", "j1"),
        ];
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let extras = input_extras(&st, &entries, 1, &[FromItem::Range(2), FromItem::Range(3)], &[], &[])?;
        assert!(extras.rowid.contains(&1));
        assert!(extras.rowid.contains(&2));
        assert!(extras.rowid.contains(&3));
        assert!(extras.identity.contains(&(1, TABLEOID_ATTNUM)));
        assert!(extras.identity.contains(&(2, TABLEOID_ATTNUM)));
        assert!(!extras.identity.contains(&(3, TABLEOID_ATTNUM)));
        Ok(())
    }

    #[test]
    fn propagate_view_rowmarks_wires_join_ctid_and_tableoid_through_project() {
        let f1 = BoundExpr::column(0, 1, 1, int4());
        let foo_oid = BoundExpr::column(0, 1, TABLEOID_ATTNUM, TypeId::OID);
        let foo_ctid = BoundExpr::column(0, 1, planner::ROWID_ATTNUM, TypeId::TID);
        let j_other = BoundExpr::column(0, 2, 2, int4());
        let j_ctid = BoundExpr::column(0, 2, planner::ROWID_ATTNUM, TypeId::TID);
        let mut hj = PlanNode::new(
            NodeKind::HashJoin(Box::new(crate::plan::HashJoinNode {
                join_type: JoinType::Inner,
                inner_unique: false,
                outer: PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), Vec::new()),
                inner: PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), Vec::new()),
                outer_keys: Vec::new(),
                inner_keys: Vec::new(),
                eq_ops: Vec::new(),
                qual: None,
                parallel: false,
            })),
            Vec::new(),
        );
        hj.vars = vec![j_other.clone(), j_ctid.clone(), f1.clone(), foo_ctid.clone(), foo_oid.clone()];
        let mut proj = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(
                hj,
                vec![BoundExpr::input_ref(2, int4()), BoundExpr::input_ref(0, int4())],
            ))),
            vec![OutCol { name: "f1".into(), ty: int4() }, OutCol { name: "other".into(), ty: int4() }],
        );
        proj.vars = vec![f1, j_other];
        let mut rowmarks = Vec::new();
        propagate_view_rowmarks(&mut proj, &mut rowmarks);
        assert_eq!(rowmarks, vec![foo_ctid, j_ctid, foo_oid]);
        assert_eq!(proj.vars.len(), 5);
        assert_eq!(proj.out.len(), 5);
    }

    #[test]
    fn wave14_14b_swap_update_rts_swaps_target_and_old() {
        let e1 = pgarbor_sql::ir::RangeEntry {
            kind: RangeKind::Relation { oid: 42, schema: "pg_temp".into(), name: "foo".into(), rel_kind: RelKind::Table, pseudo: None, sample: None, only: false },
            alias: "foo_target".into(), columns: Vec::new(), lateral: false, visible: true, written_alias: false, access: Default::default(),
        };
        let mut e2 = e1.clone();
        e2.alias = "foo_old".into();
        let mut upd = BoundUpdate {
            target: table(vec![col(1, "f1", None)]), target_rt: 1, range_table: vec![e1, e2], ctes: Vec::new(),
            from: vec![FromItem::Range(2)], assignments: Vec::new(), policies: Vec::new(),
            where_: Some(BoundExpr::column(0, 1, 1, int4())),
            returning: vec![TargetEntry { expr: BoundExpr::column(0, 2, 1, int4()), name: "old_f1".into(), junk: false, origin: None }],
            old_rt: 2, new_rt: 1,
        };
        swap_update_rts(&mut upd, 1, 2).unwrap();
        assert_eq!((upd.target_rt, upd.old_rt, upd.new_rt), (2, 1, 2));
        assert_eq!(upd.from, vec![FromItem::Range(1)]);
        assert_eq!((upd.range_table[0].alias.as_str(), upd.range_table[1].alias.as_str()), ("foo_old", "foo_target"));
        assert_eq!(upd.where_, Some(BoundExpr::column(0, 2, 1, int4())));
        assert_eq!(upd.returning[0].expr, BoundExpr::column(0, 1, 1, int4()));
    }
    #[test]
    fn dml_phv_update_from_and_delete_using() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::Persistence;
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mk = |name: &str| CreateTableSpec { namespace: 2200, name: name.into(), owner: 10, kind: RelKind::Table, persistence: Persistence::Permanent, columns: vec![ColumnSpec::new("k", int4()), ColumnSpec::new("v", int4())], constraints: Vec::new(), options: Vec::new(), if_not_exists: false, inherits: Vec::new(), extra: Default::default() };
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| { t.create_table(&mk("t"))?; t.create_table(&mk("a"))?; t.create_table(&mk("b"))?; Ok(()) })?;
        let plan_sql = |sql: &str| -> Result<crate::plan::Plan> {
            let stmts = pgarbor_sql::parse(sql)?;
            let bctx = pgarbor_sql::BindContext { env: &env, session: pgarbor_sql::BindSession { database: "postgres".into() }, io_config: pgarbor_types::IoConfig::default(), statement_timestamp: 0, declared_params: Vec::new(), transform_null_equals: false };
            let bound = pgarbor_sql::bind(&stmts[0], &bctx)?;
            let pctx = crate::context::PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: crate::context::PlanOptions::default(), rows_written: None, notices: Default::default(), functions: Default::default() };
            crate::plan(&bound.statement, &pctx)
        };
        let u = plan_sql("UPDATE t SET v = s.c FROM a LEFT JOIN (SELECT k, 1 AS c FROM b) s ON a.k = s.k WHERE t.k = a.k RETURNING s.c")?;
        assert!(u.kind == PlanKind::Update && u.output.len() == 1);
        let d = plan_sql("DELETE FROM t USING a LEFT JOIN (SELECT k, coalesce(v, 0) AS c FROM b) s ON a.k = s.k WHERE t.k = a.k AND s.c IS NULL RETURNING s.c")?;
        assert!(d.kind == PlanKind::Delete && d.output.len() == 1);
        let (eo, es) = (pgarbor_sql::ir::ExplainOptions::default(), crate::explain_fmt::ExplainSession::default());
        let (u_exp, d_exp) = (crate::explain::explain_plan(&u, &eo, &es)?.join("\n"), crate::explain::explain_plan(&d, &eo, &es)?.join("\n"));
        assert!((u_exp.contains("Left Join") || u_exp.contains("Right Join")) && (d_exp.contains("Left Join") || d_exp.contains("Right Join")), "{u_exp}\n---\n{d_exp}");
        Ok(())
    }
}
