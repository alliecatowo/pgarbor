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
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{
    BoundCreateTableAs, BoundCte, BoundDelete, BoundExpr, BoundInsert, BoundSelect, BoundStatement,
    BoundUpdate, ExprKind, FromItem, RangeEntry, RangeKind, TargetEntry,
};
use pgarbor_types::TypeId;

use crate::build;
use crate::carried;
use crate::context::PlannerState;
use crate::cte;
use crate::join;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, ScanSource};
use crate::plan::{JoinType, NodeKind, OutCol, PlanKind, PlanNode, ProjectNode};
use crate::{planner, pushdown, simplify};

#[path = "build_dml_exprs.rs"]
mod build_dml_exprs;
#[path = "build_dml_write.rs"]
mod build_dml_write;
#[cfg(test)]
#[path = "build_dml_tests.rs"]
mod tests;

/// `tableoid` system column attnum.
pub(crate) use pgarbor_sql::TABLEOID_ATTNUM;

pub(crate) use build_dml_exprs::{
    assign_fields, check_update_targets, column_of, default_expr, generated_exprs,
    is_triggered_view, lower_assignment, lower_returning, lower_value, plan_row_source,
    reads_routed_system, reject_default, remap_columns, returning_system, row_source, table_ref,
    target_alias, target_checks, target_system, target_wco, WholeRows,
};
use build_dml_exprs::{
    check_query_insert, conflict_slot, dml_input_slot, dml_returning_slot, returned_system_slot,
    target_slot, version_slot,
};

pub(crate) use build_dml_write::{
    is_plain_const, DML_EC_JOIN_FROM_COLS, DML_EC_JOIN_LEVEL, DML_EC_JOIN_TARGET_COLS,
};
use build_dml_write::{plan_delete_inner, plan_insert_inner, plan_update_inner};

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

/// Range-table names of a DML statement, registered as one query level (EXPLAIN names).
fn level_names(entries: &[RangeEntry]) -> Vec<(String, Vec<String>)> {
    // Reuse `build::range_names` so `(VALUES ...) AS v(...)` keeps `"*VALUES*"(column1, ...)`.
    build::range_names(entries)
}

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

/// Run `f` inside a fresh query level built from the statement's range table.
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
    let (entries, extras) = (joins.sel.range_table.as_slice(), &joins.extras);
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
                        return Ok(BoundExpr::constant(pgarbor_types::Datum::Bool(!nt.is_null), TypeId::BOOL));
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
                    if !n.vars.contains(col)
                        && let Some(slot) = p.input.vars.iter().position(|v| v == col) {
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
