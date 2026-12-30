//! `BoundQuery` -> `LogicalPlan` for queries (PLN-01). PG references: `planner.c`
//! (`subquery_planner`, `grouping_planner`), `prepjointree.c` (`pull_up_subqueries`,
//! `deconstruct_jointree` concepts), `initsplan.c` (`distribute_qual_to_rels`), `planmain.c`
//! (`query_planner`).
//!
//! `build_query(st, q)` converts a bound query into a logical plan. Statement-level entry points
//! (`planner::plan_statement`) call it for SELECT, for the source of INSERT, for CTAS and for
//! sub-queries.
//!
//! ## Steps for a SELECT block (`QueryBody::Select`)
//! 1. **Range table**: for every range entry create the leaf [`LogicalScan`] (`build_range_scan`):
//!    `RangeKind::Relation` -> `ScanSource::Table` (TableRef from the catalog `Relation`, `is_virtual`
//!    if oid < 16384; note the dependency with `st.note_relation`); `Subquery` ->
//!    `ScanSource::Subquery(build_query(sub))` (a trivial sub-select - no aggregates/limit/DISTINCT, one
//!    FROM item - MAY be pulled up by substituting its target expressions for the outer `Column`s; skip in
//!    v1: keep the sub-plan); `Function` -> `ScanSource::Function`; `Values` -> `ScanSource::Values`
//!    (rows after `simplify`); `Cte` -> `cte::plan_cte_reference` (inline or `ScanSource::Cte`).
//!    `vars` = `Column{levels_up: 0, rt_index, attnum}` for every column (dropped columns too), `out` =
//!    names/types from the `RangeEntry`.
//! 2. **FROM tree**: `build_from_item` converts `FromItem::Join` recursively into [`LogicalJoin`]
//!    (JoinKind Inner/Left/Right/Full -> `JoinType`), keeping ON quals in `quals`; top-level comma items
//!    are combined with `join::order_join_tree` (inner joins may be reordered freely by it; outer
//!    joins keep their syntactic structure). LATERAL: a scan/subquery whose expressions reference
//!    earlier items gets `lateral = true` on the join that combines it.
//!    `FROM`-less select: `ScanSource::OneRow`.
//! 3. **WHERE**: `simplify::simplify_quals(split_conjuncts(where))`, then
//!    `pushdown::push_down_quals(plan, quals)` distributes them (including outer-join reductions).
//! 4. **Aggregation**: if `sel.has_aggs` or GROUP BY / HAVING exist: `agg::build_aggregate`.
//! 5. **Windows**: `window::build_windows` (one `LogicalWindow` per distinct `WindowDef`).
//! 6. **Target list**: `LogicalProject` over all target entries including junk ones (sublinks in
//!    expressions are handled by `subplan::process_sublinks` when the physical plan is made, not here);
//!    `has_srf` from `sel.has_target_srfs`.
//! 7. **DISTINCT / ORDER BY / LIMIT / locking**: `sort_limit::build_sort_limit_distinct` appends
//!    `Distinct`/`Sort`/`Limit` and a final projection dropping junk entries (`n_visible`), `LockRows`
//!    for `q.locking` (applied above step 3, see `wrap_lock_rows`; LIMIT without ORDER BY then locks
//!    only the rows pulled; with ORDER BY the rows are sorted below `LockRows`, so the same holds).
//!
//! `QueryBody::Values` -> a `Values` scan wrapped by sort/limit; `QueryBody::SetOp` ->
//! `setop::build_setop` then sort/limit. CTEs of the query are registered first with
//! `cte::register_ctes` (they must be available to every reference, including from sub-queries).
//!
//! ## Output
//! The returned plan's `vars` are the query's visible output expressions; `out` carries the final
//! names/types (`BoundQuery::output`).
//!
//! ## Levels
//! `build_query` enters one query level per block (`PlannerState::enter_level`) and leaves it when the
//! block is built; every node created for the block carries that level id in `LogicalPlan::level`.
//! `build_select`, `build_range_scan`, `build_from_item` and `scan_to_plan` do not enter levels: they
//! run inside the level opened by `build_query`.
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range};
use crate::planner::{CTID_ATTNUM, STORED_FORMS_ATTNUM};
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, ExprKind, FromItem, QueryBody, RangeEntry, RangeKind,
};
use pgarbor_types::TypeId;

use crate::agg;
use crate::context::PlannerState;
use crate::cte;
use crate::logical::LogicalPlan;
use crate::plan::OutCol;
use crate::pull_up;
use crate::pushdown;
use crate::row_marks;
use crate::semijoin;
use crate::simplify;
use crate::sort_limit;
use crate::window;

#[path = "build_scan.rs"]
mod build_scan;
#[path = "build_join.rs"]
mod build_join;
#[path = "build_query.rs"]
mod build_query;

pub use build_join::build_from_item;
pub(crate) use build_join::join_pulled;
pub(crate) use build_query::{append_columns, PG_CLASS};
pub use build_scan::{build_range_scan, scan_to_plan};
pub(crate) use build_scan::{add_table_identity, marked_scan};

use build_join::{
    bind_stored_forms, build_from_clause, inline_simple_range_funcs, note_columns_only_tested,
    reads_stored_forms, select_extras,
};
use build_query::{
    build_select_block, build_setop_block, build_values_block, compute_group_keys,
    locked_class_indexes, project_targets, rowid_range_indexes, simplify_select_exprs,
    wrap_lock_rows,
};

#[cfg(test)]
use build_join::shift_levels_up;
#[cfg(test)]
use build_query::push_order_by_into_union_all;
#[cfg(test)]
use build_scan::{collapse_whole_row_field, without_unread_outputs};
#[cfg(test)]
use crate::logical::{LogicalNode, LogicalScan, ScanSource};
#[cfg(test)]
use crate::plan::JoinType;
#[cfg(test)]
use pgarbor_sql::ir::{DistinctSpec, JoinKind};

/// Relations with an OID below this bound are virtual catalog relations (PG `FirstNormalObjectId`).
const FIRST_NORMAL_OID: u32 = 16384;

/// Scratch key set while expanding a DML target triggered view so its base tables carry
/// `ROW_MARK_REFERENCE` `ctid` (and `tableoid` when inherited), matching PG 18.7 (`returning:787`).
const DML_VIEW_ROWMARKS: &str = "dml_view_rowmarks";

/// Internal planner error (a state that the binder should have prevented).
fn internal(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INTERNAL_ERROR, message)
}

/// Build the logical plan of a complete query (module docs).
pub fn build_query(st: &mut PlannerState, q: &BoundQuery) -> Result<LogicalPlan> {
    pgarbor_common::stack::check()?;
    let locked;
    let q = if q.locking.is_empty() {
        q
    } else {
        locked = row_marks::spread(st, q)?;
        if let QueryBody::Select(sel) = &locked.body {
            // `build_select_block` enters the next query level right after this.
            let level = st.range_names.len() as u32;
            let marked = |rt: &u32| locked.locking.iter().any(|clause| clause.of.contains(rt));
            st.copied_scans.extend(row_marks::ranges(&sel.from).into_iter().filter(|rt| !marked(rt)).map(|rt| (level, rt)));
        }
        &locked
    };
    // The binder opens a CTE frame only for query levels that have a WITH clause, so
    // `levels_up` of a CTE reference counts WITH levels only: mirror that here.
    // PG `subquery_planner` runs `SS_process_ctes` before `pull_up_subqueries` so inlined
    // CTEs can be pulled up and participate in join removal / PHV placement.
    let has_with = !q.ctes.is_empty();
    if has_with {
        cte::register_ctes(st, &q.ctes)?;
    }
    let result = (|| -> Result<LogicalPlan> {
        let pulled;
        let q = match &q.body {
            // Row locks and row identities go by the entries of the range table as they were written,
            // except table-less subqueries (PG pulls them up and evaluates their outputs as constants).
            QueryBody::Select(sel) if q.locking.is_empty() => {
                let inlined = cte::inline_simple_ctes(st, sel);
                let sel = inlined.as_ref().unwrap_or(sel);
                let listed = crate::values_any::convert_select(st, sel)?;
                let sel = listed.as_ref().unwrap_or(sel);
                let sublinked = semijoin::pull_up_subquery_sublinks(st, sel)?;
                let sel = sublinked.as_ref().unwrap_or(sel);
                let lifted = semijoin::pull_up_into_from(st, sel)?;
                let sel = lifted.as_ref().unwrap_or(sel);
                let inlined_after = if lifted.is_some() { cte::inline_simple_ctes(st, sel) } else { None };
                let sel = inlined_after.as_ref().unwrap_or(sel);
                match pull_up::pull_up_subqueries(st, sel)? {
                    Some(sel) => {
                        pulled = BoundQuery { body: QueryBody::Select(Box::new(sel)), ..q.clone() };
                        &pulled
                    }
                    None => match inlined_after.or(lifted).or(sublinked).or(listed).or(inlined) {
                        Some(sel) => {
                            pulled = BoundQuery { body: QueryBody::Select(Box::new(sel)), ..q.clone() };
                            &pulled
                        }
                        None => q,
                    },
                }
            }
            QueryBody::Select(sel) => {
                let locked_rts: Vec<u32> = q.locking.iter().flat_map(|c| c.of.iter().copied()).collect();
                match pull_up::pull_up_tableless_subqueries(st, sel, &locked_rts)? {
                    Some(sel) => {
                        pulled = BoundQuery { body: QueryBody::Select(Box::new(sel)), ..q.clone() };
                        &pulled
                    }
                    None => q,
                }
            }
            _ => q,
        };
        match &q.body {
            QueryBody::Select(sel) => build_select_block(st, sel, q),
            QueryBody::Values(bv) => build_values_block(st, bv, q),
            QueryBody::SetOp(body) => {
                st.scratch.insert(crate::explain::SET_OPERATION, 1);
                build_setop_block(st, body, q)
            }
        }
    })();
    if has_with {
        let binds = cte::unregister_ctes(st);
        if !binds.is_empty() {
            return Ok(crate::sort_limit::wrap_bind_ctes(result?, binds));
        }
    }
    result
}

/// Build the part of a SELECT block below ORDER BY/LIMIT (steps 1-6). Runs inside the query level
/// opened by [`build_query`] (it does not enter a level itself).
pub fn build_select(st: &mut PlannerState, sel: &BoundSelect, q: &BoundQuery) -> Result<LogicalPlan> {
    // PG `is_degenerate_grouping`: HAVING with neither aggregates nor GROUP BY yields one row or none
    // whatever the input holds, so FROM and WHERE are never evaluated.
    let one_group;
    let sel = if sel.having.is_some() && !sel.has_aggs && sel.group_by.exprs.is_empty() && sel.group_by.sets.is_none() {
        // A HAVING or WHERE that can never be true leaves PostgreSQL a dummy input, not a discarded one.
        let quals = sel.where_.iter().chain(&sel.having).cloned().collect();
        let never_true = crate::planner::is_const_false(&simplify::simplify_quals(st, quals)?);
        crate::unscanned::require_from_and_where(st, sel, never_true)?;
        one_group = BoundSelect { from: Vec::new(), where_: None, ..sel.clone() };
        &one_group
    } else {
        sel
    };
    let with_forms = if reads_stored_forms(sel)? { bind_stored_forms(st, sel)? } else { None };
    let sel = with_forms.as_ref().unwrap_or(sel);
    let listed = crate::values_any::convert_select(st, sel)?;
    let sel = listed.as_ref().unwrap_or(sel);
    let inlined_funcs = inline_simple_range_funcs(st, sel, q)?;
    let sel = inlined_funcs.as_ref().unwrap_or(sel);
    let (without, pulled) = match semijoin::pull_up(st, sel)? {
        Some((sel, pulled)) => (Some(sel), pulled),
        None => (None, Vec::new()),
    };
    let joined_more = without.is_some();
    let sel = without.as_ref().unwrap_or(sel);
    if joined_more {
        let level = st.current_level() as usize;
        if let Some(names) = st.range_names.get_mut(level) {
            *names = range_names(&sel.range_table);
        }
        note_tables(st, &sel.range_table);
    }
    let mut pulled = pulled;
    let single = crate::self_join::remove_self_joins(st, sel, &mut pulled, &q.locking)?;
    let sel = single.as_ref().unwrap_or(sel);
    let rewritten_q;
    let q = if single.is_some() && !q.locking.is_empty() {
        let live = row_marks::ranges(&sel.from);
        let locking = q
            .locking
            .iter()
            .filter_map(|c| {
                let of: Vec<u32> = c.of.iter().copied().filter(|rt| live.contains(rt)).collect();
                (!of.is_empty()).then(|| pgarbor_sql::ir::LockingClause { of, ..c.clone() })
            })
            .collect();
        rewritten_q = BoundQuery { locking, ..q.clone() };
        &rewritten_q
    } else {
        q
    };
    crate::placeholder::register(st, &sel.range_table)?;
    let dml_view_rowmarks = st.scratch.remove(DML_VIEW_ROWMARKS).is_some();
    let mut extras = if pulled.is_empty() {
        select_extras(sel)?
    } else {
        let (mut from, mut quals) = (sel.from.clone(), sel.where_.iter().cloned().collect());
        pulled.iter().for_each(|p| p.collect(&mut from, &mut quals));
        select_extras(&BoundSelect { from, where_: semijoin::conjunction(quals), ..sel.clone() })?
    };
    let mut rowid = rowid_range_indexes(sel, q);
    if dml_view_rowmarks {
        let snap = st.ctx.env.snapshot();
        for rt in row_marks::ranges(&sel.from) {
            let Ok(entry) = entry_at(&sel.range_table, rt) else { continue };
            let RangeKind::Relation { oid, only, pseudo: None, .. } = &entry.kind else { continue };
            if *oid < FIRST_NORMAL_OID {
                continue;
            }
            let Some(rel) = snap.relation(*oid) else { continue };
            if !matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable) {
                continue;
            }
            if !rowid.contains(&rt) {
                rowid.push(rt);
            }
            let inherited = !only
                && (rel.kind == RelKind::PartitionedTable
                    || rel.had_subclass
                    || !snap.inheritance_children(*oid).is_empty());
            if inherited && !extras.identity.contains(&(rt, -6)) {
                extras.identity.push((rt, -6));
            }
        }
    }
    let extras = ScanExtras { rowid, columns_known: true, class_locks: locked_class_indexes(sel, q), ..extras };
    let mut gates = Vec::new();
    let mut plan = build_from_clause(st, sel, &extras)?;
    add_table_identity(&mut plan, &extras.identity, false);
    if let Some(where_expr) = &sel.where_ {
        let quals = simplify::simplify_quals(st, simplify::split_conjuncts(where_expr.clone()))?;
        let (once, quals): (Vec<_>, Vec<_>) = quals.into_iter().partition(crate::gating::is_gate);
        gates = once;
        if !quals.is_empty() {
            plan = pushdown::push_down_quals(st, plan, quals)?;
        }
        if pulled.is_empty() {
            note_columns_only_tested(st, &mut plan, sel)?;
        }
    } else {
        pushdown::reduce_outer_joins(st, &mut plan, &mut Vec::new());
        plan = crate::one_row::drop_one_rows(st, plan)?;
    }
    row_marks::check_outer_joins(&plan, &q.locking)?;
    plan = join_pulled(st, plan, sel, &pulled, &extras)?;
    let outside = extras.columns.get(..extras.outside_conditions).unwrap_or_default();
    crate::join_removal::remove_useless_joins(st, &mut plan, outside)?;
    plan = crate::gating::gated(plan, gates);
    // ORDER BY sorts below LockRows, so SKIP LOCKED skips held rows before LIMIT counts them.
    // Locking clauses sit above the FROM/WHERE tree. The binder rejects them together with
    // aggregation, windows, DISTINCT and set operations, so the target list is the only thing above.
    if sort_limit::sorts_below_lock(sel, q) {
        plan = sort_limit::sort_below_lock(plan, sel, q)?;
    }
    plan = wrap_lock_rows(plan, sel, q)?;
    let grouped = sel.has_aggs || sel.having.is_some() || !sel.group_by.exprs.is_empty() || sel.group_by.sets.is_some();
    if grouped || !sel.windows.is_empty() {
        // Aggregate and window calls are collected from the target list and matched structurally
        // against the final projection, so both must see the same (simplified) expressions.
        let with_keys = agg::read_fixed_keys(st, sel)?;
        let sel = with_keys.as_ref().unwrap_or(sel);
        let mut simplified = simplify_select_exprs(st, sel)?;
        let lifted = if sel.has_aggs { agg::lift_outer_aggregates(st, &mut simplified)? } else { Vec::new() };
        if grouped {
            plan = compute_group_keys(st, plan, &simplified);
            agg::name_fixed_keys(st, &mut simplified)?;
        }
        let sel = &simplified;
        if grouped {
            plan = agg::build_aggregate(st, plan, sel, lifted)?;
        }
        if !sel.windows.is_empty() {
            plan = window::build_windows(st, plan, sel, &q.order_by)?;
        }
        return project_targets(st, plan, sel);
    }
    let mut replaced_sel;
    let sel = if !grouped && sel.windows.is_empty() {
        let mut target_list = sel.target_list.clone();
        pushdown::substitute_targets_if_gated(&plan, &mut target_list)?;
        if target_list != sel.target_list {
            replaced_sel = sel.clone();
            replaced_sel.target_list = target_list;
            &replaced_sel
        } else {
            sel
        }
    } else {
        sel
    };
    project_targets(st, plan, sel)
}

/// What the scans of a statement produce besides the columns of their tables, by range entry.
#[derive(Clone, Debug, Default)]
pub struct ScanExtras {
    /// Entries whose scans have the row identity slot.
    pub rowid: Vec<u32>,
    /// Entries of `pg_class` whose rows are locked. They are known by their `oid`, which the scan has to
    /// return whether the query reads it or not.
    pub class_locks: Vec<u32>,
    /// System columns the statement reads.
    pub system: Vec<(u32, i16)>,
    /// Whole rows (attnum 0) and `tableoid` it reads, for [`add_table_identity`].
    pub identity: Vec<(u32, i16)>,
    /// All columns the statement reads. Complete if `columns_known`.
    pub columns: Vec<(u32, i16)>,
    pub columns_known: bool,
    /// How many of `columns`, from the first, were found outside of WHERE and ON.
    pub outside_conditions: usize,
}

impl ScanExtras {
    /// System columns of range entry `rt`, in the order its scan produces them.
    pub fn system_of(&self, rt: u32) -> Vec<i16> {
        attrs_of(&self.system, rt)
    }

    /// Columns of range entry `rt`, ascending.
    fn columns_of(&self, rt: u32) -> Vec<i16> {
        attrs_of(&self.columns, rt)
    }

    /// Note the columns `e` reads, `depth` levels below the statement. The operand of `CURRENT OF`
    /// (int8) is the row identity, not a `ctid`.
    fn note(&mut self, e: &BoundExpr, depth: u32) {
        if let ExprKind::Column(c) = &e.kind
            && c.levels_up == depth
        {
            self.columns.push((c.rt_index, c.attnum));
            if matches!(c.attnum, 0 | -6) {
                self.identity.push((c.rt_index, c.attnum));
            }
        }
        if let ExprKind::Column(c) = &e.kind
            && c.levels_up == depth
            && is_stored_system_column(c.attnum)
            && e.ty != TypeId::INT8
        {
            self.system.push((c.rt_index, c.attnum));
        }
    }
}

/// The attributes `refs` names of range entry `rt`, ascending.
fn attrs_of(refs: &[(u32, i16)], rt: u32) -> Vec<i16> {
    let mut attrs: Vec<i16> = refs.iter().filter(|r| r.0 == rt).map(|r| r.1).collect();
    attrs.sort_unstable();
    attrs.dedup();
    attrs
}

/// `ctid`, `xmin`, `cmin`, `xmax` or `cmax`: read from the row's version, unlike `tableoid`.
pub(crate) fn is_stored_system_column(attnum: i16) -> bool {
    (-5..=CTID_ATTNUM).contains(&attnum) || attnum == STORED_FORMS_ATTNUM
}

/// System columns an UPDATE, DELETE or MERGE reads in `exprs`, its FROM items and its sub-queries.
pub(crate) fn dml_extras(entries: &[RangeEntry], from: &[FromItem], exprs: &[&BoundExpr]) -> Result<ScanExtras> {
    let mut extras = ScanExtras::default();
    let mut note = |e: &mut BoundExpr, depth: u32| {
        extras.note(e, depth);
        Ok(false)
    };
    for e in exprs {
        walk_expr(&mut (*e).clone(), 0, &mut note)?;
    }
    for item in from {
        walk_from(&mut item.clone(), 0, &mut note)?;
    }
    walk_range(&mut entries.to_vec(), 0, &mut note)?;
    Ok(extras)
}

/// Run `f` inside a fresh query level registered with `names`; the level is always left again.
fn in_level<'a, T, F>(st: &mut PlannerState<'a>, names: Vec<(String, Vec<String>)>, f: F) -> Result<T>
where
    F: FnOnce(&mut PlannerState<'a>) -> Result<T>,
{
    st.enter_level(names);
    let result = f(st);
    st.leave_level();
    result
}

/// EXPLAIN shows no scan of a sub-select that PostgreSQL makes part of the query around it.
fn note_merged(st: &mut PlannerState, q: &BoundQuery) -> Result<()> {
    if st.ctx.options.for_explain && row_marks::is_merged(q)? {
        let level = st.current_level();
        st.merged_levels.insert(level);
    }
    Ok(())
}

/// The range entry for a 1-based range-table index.
fn entry_at(entries: &[RangeEntry], rt_index: u32) -> Result<&RangeEntry> {
    rt_index
        .checked_sub(1)
        .and_then(|i| entries.get(i as usize))
        .ok_or_else(|| internal(format!("range table entry {} does not exist", rt_index)))
}

fn note_tables(st: &mut PlannerState, entries: &[RangeEntry]) {
    let level = st.current_level();
    for (rt, e) in (1u32..).zip(entries) {
        if let RangeKind::Relation { oid, .. } = e.kind {
            st.range_tables.insert((level, rt), oid);
        }
    }
}

/// `(alias, column names by attnum-1)` of every entry, for `PlannerState::enter_level`.
pub(crate) fn range_names(entries: &[RangeEntry]) -> Vec<(String, Vec<String>)> {
    entries
        .iter()
        .map(|e| {
            // PostgreSQL reads `(VALUES ...) v(x)` through a subquery whose own range entry is
            // `"*VALUES*"(column1, ...)`, and EXPLAIN shows the columns of that inner entry.
            if matches!(e.kind, RangeKind::Values { .. }) && e.alias != "*MERGE ACTION*" {
                let columns: Vec<String> = (1..=e.columns.len()).map(|n| format!("column{n}")).collect();
                return ("*VALUES*".to_string(), columns);
            }
            let columns: Vec<String> = e.columns.iter().map(|c| c.name.clone()).collect();
            (e.alias.clone(), columns)
        })
        .collect()
}

/// Output slots of a scan over a range entry: `Column{0, rt_index, i + 1}` for every column (the
/// binder caps tables at 1600 columns, so `i + 1` fits in an attnum).
fn column_vars(rt_index: u32, entry: &RangeEntry) -> (Vec<BoundExpr>, Vec<OutCol>) {
    let mut vars: Vec<BoundExpr> = Vec::with_capacity(entry.columns.len());
    let mut out: Vec<OutCol> = Vec::with_capacity(entry.columns.len());
    for (i, column) in entry.columns.iter().enumerate() {
        vars.push(BoundExpr::column(0, rt_index, (i + 1) as i16, column.ty));
        out.push(OutCol {
            name: column.name.clone(),
            ty: column.ty,
        });
    }
    (vars, out)
}

/// Output names and types of the query (`BoundQuery::output`).
fn output_cols(q: &BoundQuery) -> Vec<OutCol> {
    q.output
        .iter()
        .map(|c| OutCol {
            name: c.name.clone(),
            ty: c.ty,
        })
        .collect()
}

/// Simplify every cell of a VALUES list (rows after `simplify`).
fn simplify_rows(st: &mut PlannerState, rows: &[Vec<BoundExpr>]) -> Result<Vec<Vec<BoundExpr>>> {
    let mut out: Vec<Vec<BoundExpr>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells: Vec<BoundExpr> = Vec::with_capacity(row.len());
        for cell in row {
            cells.push(simplify::simplify_expr(st, cell.clone())?);
        }
        out.push(cells);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;
