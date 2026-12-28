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
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::rls::security_levels;
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range, walk_select};
use crate::planner::{
    system_column, CTID_ATTNUM, PG_COLUMN_COMPRESSION, PG_COLUMN_SIZE, PG_COLUMN_TOAST_CHUNK_ID, STORED_FORMS_ATTNUM,
};
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundValues, DistinctSpec, ExprKind, FromItem, JoinKind, QueryBody, RangeEntry, RangeKind,
    SetOpBody,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

use crate::agg;
use crate::context::PlannerState;
use crate::cte;
use crate::join;
use crate::logical::{LockedTable, LogicalJoin, LogicalLockRows, LogicalNode, LogicalPlan, LogicalProject, LogicalScan, Policy, ScanReads, ScanSource};
use crate::row_marks;
use crate::plan::{FunctionItem, JoinType, OutCol, TableRef};
use crate::pushdown;
use crate::qual_order;
use crate::setop;
use crate::pull_up;
use crate::semijoin;
use crate::simplify;
use crate::sort_limit;
use crate::window;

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

/// `plan` joined with what became of `EXISTS` and `IN` conditions on its rows.
pub(crate) fn join_pulled(
    st: &mut PlannerState,
    mut plan: LogicalPlan,
    sel: &BoundSelect,
    pulled: &[semijoin::PulledUp],
    extras: &ScanExtras,
) -> Result<LogicalPlan> {
    for p in pulled {
        pgarbor_common::stack::check()?;
        let mut right = build_from_clause(st, &BoundSelect { from: p.from.clone(), ..sel.clone() }, extras)?;
        add_table_identity(&mut right, &extras.identity, false);
        let quals = simplify::simplify_quals(st, p.quals.clone())?;
        let joining;
        (right, joining) = with_own_quals(st, right, quals)?;
        right = join_pulled(st, right, sel, &p.below, extras)?;
        let join_type = if p.anti { JoinType::Anti } else { JoinType::Semi };
        let lateral = p.from.iter().any(|item| item_is_lateral(&sel.range_table, item));
        plan = make_join(st, plan, right, join_type, joining, lateral);
    }
    Ok(plan)
}

/// `right`, the input of a semijoin with the conditions `quals`, with those that are about its rows alone, and the others.
fn with_own_quals(st: &mut PlannerState, right: LogicalPlan, quals: Vec<BoundExpr>) -> Result<(LogicalPlan, Vec<BoundExpr>)> {
    let (own, joining): (Vec<BoundExpr>, Vec<BoundExpr>) = quals.into_iter().partition(|q| {
        let rels = pushdown::expr_relids(q);
        !rels.is_empty() && rels.iter().all(|r| right.rels.contains(r))
    });
    let right = if own.is_empty() { right } else { pushdown::push_down_quals(st, right, own)? };
    Ok((right, joining))
}

/// What `sel` reads of its range entries. Sublinks and LATERAL items see the same rows as the level itself, so their
/// outer references count too.
fn select_extras(sel: &BoundSelect) -> Result<ScanExtras> {
    let mut extras = ScanExtras::default();
    if sel.from.is_empty() {
        return Ok(extras);
    }
    let mut sel = sel.clone();
    let mut conditions: Vec<BoundExpr> = sel.where_.take().into_iter().collect();
    // What the columns of merged sub-queries stand for is read where these are computed.
    for entry in &mut sel.range_table {
        if let RangeKind::Computed { exprs, .. } = &mut entry.kind {
            conditions.extend(std::mem::take(exprs).into_iter().map(|(_, e)| e));
        }
    }
    for item in &mut sel.from {
        take_join_conditions(item, &mut conditions);
    }
    walk_select(&mut sel, 0, &mut |e, depth| {
        extras.note(e, depth);
        Ok(false)
    })?;
    extras.outside_conditions = extras.columns.len();
    for e in &mut conditions {
        walk_expr(e, 0, &mut |e, depth| {
            extras.note(e, depth);
            Ok(false)
        })?;
    }
    Ok(extras)
}

/// Move the `ON` conditions below `item` to `out`.
fn take_join_conditions(item: &mut FromItem, out: &mut Vec<BoundExpr>) {
    if let FromItem::Join(j) = item {
        take_join_conditions(&mut j.left, out);
        take_join_conditions(&mut j.right, out);
        out.extend(j.quals.take());
    }
}

/// For a query of one table, all of whose conditions its scan `plan` tests: note which columns nothing
/// else in `sel` reads ([`ScanReads::only_tested`]). Only a partial index can make use of that.
fn note_columns_only_tested(st: &PlannerState, plan: &mut LogicalPlan, sel: &BoundSelect) -> Result<()> {
    let LogicalNode::Scan(scan) = &mut plan.node else { return Ok(()) };
    let ScanSource::Table { table, is_virtual: false } = &scan.source else { return Ok(()) };
    let Some(reads) = &mut scan.reads else { return Ok(()) };
    if !st.ctx.env.snapshot().indexes_of(table.oid).iter().any(|i| i.predicate.is_some()) {
        return Ok(());
    }
    let elsewhere = select_extras(&BoundSelect { where_: None, ..sel.clone() })?;
    let elsewhere = elsewhere.columns_of(scan.rt_index);
    reads.only_tested = reads.columns.iter().copied().filter(|c| !elsewhere.contains(c)).collect();
    reads.tested_by = scan.quals.clone();
    Ok(())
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

/// Whether `func` tells how a column is stored (`FuncCallExpr::packed_arg`).
fn is_storage_function(func: pgarbor_common::Oid) -> bool {
    matches!(func, PG_COLUMN_SIZE | PG_COLUMN_COMPRESSION | PG_COLUMN_TOAST_CHUNK_ID)
}

/// Give the functions that tell how a column is stored two more arguments: how its row keeps the values,
/// from the scan of the table, and the number of the column. Only for a column of a table in FROM, and
/// not for one that GROUP BY reduces to a single value. `None` if `sel` has no such call.
fn bind_stored_forms(st: &PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    let mut changed = false;
    let mut out = sel.clone();
    let groups = sel.has_aggs || !sel.group_by.exprs.is_empty() || sel.group_by.sets.is_some();
    walk_select(&mut out, 0, &mut |e, depth| {
        let ExprKind::FuncCall(call) = &mut e.kind else { return Ok(false) };
        if !(call.packed_arg && is_storage_function(call.func)) {
            return Ok(false);
        }
        let [BoundExpr { kind: ExprKind::Column(c), .. }] = call.args.as_slice() else {
            // A flattened view or sub-query computes the value: nothing stores it.
            call.packed_arg = call.args.len() != 1;
            changed |= !call.packed_arg;
            return Ok(false);
        };
        let is_column = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(k) if (k.levels_up, k.rt_index, k.attnum) == (0, c.rt_index, c.attnum));
        let grouped = sel.group_by.exprs.iter().filter_map(|i| sel.target_list.get(*i)).any(|t| is_column(&t.expr));
        if c.levels_up != depth || c.attnum <= 0 || grouped {
            return Ok(false);
        }
        let entry = entry_at(&sel.range_table, c.rt_index)?;
        let RangeKind::Relation { oid, .. } = &entry.kind else { return Ok(false) };
        if !same_column_everywhere(st, *oid, c.attnum) || depth > 0 && groups {
            return Ok(false);
        }
        let (rt_index, attnum) = (c.rt_index, c.attnum);
        call.args.push(BoundExpr::column(depth, rt_index, STORED_FORMS_ATTNUM, system_column(STORED_FORMS_ATTNUM).1));
        call.args.push(BoundExpr::constant(pgarbor_types::Datum::Int2(attnum), TypeId::of(pgarbor_types::oids::INT2)));
        changed = true;
        Ok(false)
    })?;
    Ok(changed.then_some(out))
}

/// Whether column `attnum` has that number in every table a scan of `oid` reads: the slot has the values
/// in the order of the table the row is in.
fn same_column_everywhere(st: &PlannerState, oid: Oid, attnum: i16) -> bool {
    let snap = st.ctx.env.snapshot();
    let Some(name) = snap.relation(oid).and_then(|r| r.column(attnum)).map(|c| &c.name) else { return false };
    snap.inheritance_tree(oid).into_iter().all(|member| {
        snap.relation(member).is_some_and(|r| {
            matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable)
                && r.column(attnum).is_some_and(|c| c.name == *name && !c.dropped)
        })
    })
}

/// Whether an expression of `sel` calls one of these functions.
fn reads_stored_forms(sel: &BoundSelect) -> Result<bool> {
    let mut found = false;
    walk_select(&mut sel.clone(), 0, &mut |e, _| {
        found |= matches!(&e.kind, ExprKind::FuncCall(call) if call.packed_arg && call.args.len() == 1);
        Ok(found)
    })?;
    Ok(found)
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

/// Copy of `sel` whose target list, HAVING and window expressions are constant-folded.
fn simplify_select_exprs(st: &mut PlannerState, sel: &BoundSelect) -> Result<BoundSelect> {
    let mut out = sel.clone();
    // What is read above the grouping, as written and as folded.
    let mut grouped: Vec<(BoundExpr, BoundExpr)> = Vec::new();
    for t in sel.group_by.exprs.iter().filter_map(|&i| sel.target_list.get(i)) {
        let constant = !t.expr.any(&mut |x| matches!(x.kind, ExprKind::Column(_)));
        // A constant is never absent but in a grouping set, and only one that was not written as such keeps its value.
        let pulled = sel.group_by.sets.is_some() && st.pulled_grouping_keys.contains(&t.expr);
        if matches!(t.expr.kind, ExprKind::Column(_) | ExprKind::Const(_)) || (constant && !pulled) {
            continue;
        }
        let folded = simplify::simplify_expr(st, t.expr.clone())?;
        if !matches!(folded.kind, ExprKind::Column(_) | ExprKind::Const(_)) {
            st.grouped_values.push(folded.clone());
        }
        grouped.push((t.expr.clone(), folded));
    }
    // A written form that folds to something else is replaced first, or folding what is over it would reach into it.
    let changed: Vec<(BoundExpr, BoundExpr)> = grouped.into_iter().filter(|(written, folded)| written != folded).collect();
    let marker = |i: usize, ty| BoundExpr::column(1, 0, crate::index::unread_attnum(i16::try_from(i + 2).unwrap_or(i16::MAX)), ty);
    let fold = |st: &mut PlannerState, mut e: BoundExpr| -> Result<BoundExpr> {
        expand_values_whole_row_null_tests(&out.range_table, &mut e);
        if !changed.iter().any(|(written, _)| e != *written && e.any(&mut |x| x == written)) {
            return simplify::simplify_expr(st, e);
        }
        walk_expr(&mut e, 0, &mut |x, depth| {
            let found = changed.iter().position(|(written, _)| depth == 0 && x == written);
            if let Some(i) = found {
                *x = marker(i, x.ty);
            }
            Ok(found.is_some())
        })?;
        let mut e = simplify::simplify_expr(st, e)?;
        walk_expr(&mut e, 0, &mut |x, _| {
            let found = changed.iter().enumerate().find(|(i, _)| *x == marker(*i, x.ty));
            if let Some((_, (_, folded))) = found {
                *x = folded.clone();
            }
            Ok(found.is_some())
        })?;
        Ok(e)
    };
    for t in out.target_list.iter_mut() {
        t.expr = fold(st, t.expr.clone())?;
    }
    if let Some(h) = out.having.take() {
        out.having = Some(fold(st, h)?);
    }
    for w in out.windows.iter_mut() {
        for e in w.partition_by.iter_mut() {
            *e = simplify::simplify_expr(st, e.clone())?;
        }
        for k in w.order_by.iter_mut() {
            k.expr = simplify::simplify_expr(st, k.expr.clone())?;
        }
    }
    Ok(out)
}

/// Expand whole-row references to `FROM (VALUES ...)` inside `IS [NOT] NULL` into `ROW(...)`
/// so `simplify::split_row_test` breaks them into per-field tests matching PG 18.7 (bug #14235).
fn expand_values_whole_row_null_tests(range_table: &[RangeEntry], e: &mut BoundExpr) {
    if let ExprKind::NullTest(nt) = &mut e.kind {
        if nt.row_semantics
            && let ExprKind::Column(c) = &nt.arg.kind
            && c.levels_up == 0
            && c.attnum == 0
            && let Some(entry) = c.rt_index.checked_sub(1).and_then(|i| range_table.get(i as usize))
            && matches!(entry.kind, RangeKind::Values { .. })
            && !entry.columns.is_empty()
        {
            let args: Vec<BoundExpr> = (1i16..)
                .zip(&entry.columns)
                .map(|(attnum, col)| BoundExpr::column(0, c.rt_index, attnum, col.ty))
                .collect();
            let names: Vec<String> = entry.columns.iter().map(|col| col.name.clone()).collect();
            let row = pgarbor_sql::ir::RowExpr { args, names, explicit_cast: false, join_alias: None, version: None };
            nt.arg = BoundExpr::new(ExprKind::Row(Box::new(row)), nt.arg.ty);
        }
    }
    e.for_each_child_mut(&mut |child| expand_values_whole_row_null_tests(range_table, child));
}

/// Simplify `FieldSelect(Column(0, rt, 0), field)` directly to `Column(0, rt, field)` when `field`
/// is a live attribute of the composite type (matching PG's handling of inlined SQL functions).
fn collapse_whole_row_field(env: &pgarbor_catalog::CatalogEnv, expr: BoundExpr) -> BoundExpr {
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

/// Pull up comma-joined SQL SRFs in FROM whose inlined body is a plain FROM-less single-row SELECT
/// without OFFSET/LIMIT/WHERE/SRFs/sublinks/volatile calls (e.g. `extractq2_2_opt(int8_tbl)` ->
/// `int8_tbl.q2` directly on `Seq Scan on public.int8_tbl`).
fn inline_simple_range_funcs(st: &mut PlannerState, sel: &BoundSelect, q: &BoundQuery) -> Result<Option<BoundSelect>> {
    if sel.from.len() < 2 || !q.locking.is_empty() || sel.group_by.sets.is_some() {
        return Ok(None);
    }
    let mut out: Option<BoundSelect> = None;
    let mut idx = 0usize;
    while idx < out.as_ref().unwrap_or(sel).from.len() {
        let cur = out.as_ref().unwrap_or(sel);
        if cur.from.len() < 2 {
            break;
        }
        let FromItem::Range(rt) = cur.from[idx] else {
            idx += 1;
            continue;
        };
        let Some(entry) = (rt as usize).checked_sub(1).and_then(|i| cur.range_table.get(i)) else {
            idx += 1;
            continue;
        };
        let RangeKind::Function { funcs, with_ordinality: false } = &entry.kind else {
            idx += 1;
            continue;
        };
        if funcs.len() != 1 || entry.access.view.is_some() {
            idx += 1;
            continue;
        }
        let saved_notices = st.ctx.notices.borrow().len();
        let saved_used = st.ctx.functions.used.borrow().len();
        let saved_dep_funcs = st.dep_functions.len();
        let saved_dep_rels = st.dep_relations.len();
        let saved_unscanned = st.unscanned.len();
        let saved_view_access = st.view_access.len();
        let saved_stat_readers = st.stat_readers.len();
        let saved_depends_on_role = st.depends_on_role;
        let inlined = crate::inline::plan_range_function(st, funcs)?;
        let Some(plan) = inlined else {
            idx += 1;
            continue;
        };
        let rollback = |st: &mut PlannerState| {
            st.ctx.notices.borrow_mut().truncate(saved_notices);
            st.ctx.functions.used.borrow_mut().truncate(saved_used);
            st.dep_functions.truncate(saved_dep_funcs);
            st.dep_relations.truncate(saved_dep_rels);
            st.unscanned.truncate(saved_unscanned);
            st.view_access.truncate(saved_view_access);
            st.stat_readers.truncate(saved_stat_readers);
            st.depends_on_role = saved_depends_on_role;
        };
        let Some(mut exprs) = simple_inlined_outputs(st.ctx.env, &plan, &entry.columns) else {
            rollback(st);
            idx += 1;
            continue;
        };
        // Ensure every referenced level-0 range entry still exists in `cur.from` (and is not `rt`).
        let mut live_rts = Vec::new();
        for (pos, item) in cur.from.iter().enumerate() {
            if pos != idx {
                semijoin::ranges_of(item, &mut live_rts);
            }
        }
        let mut valid_refs = true;
        for e in &mut exprs {
            walk_expr(e, 0, &mut |x, depth| {
                if let ExprKind::Column(c) = &x.kind {
                    if c.levels_up == depth && (c.rt_index == rt || !live_rts.contains(&c.rt_index)) {
                        valid_refs = false;
                        return Ok(true);
                    }
                }
                Ok(false)
            })?;
        }
        // Refuse pull-up if any whole-row/system column or out-of-range attribute of `rt` is referenced.
        let mut bad_use = false;
        let mut probe = cur.clone();
        walk_select(&mut probe, 0, &mut |x, depth| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == depth
                && c.rt_index == rt
                && (c.attnum <= 0 || c.attnum as usize > exprs.len())
            {
                bad_use = true;
                return Ok(true);
            }
            Ok(false)
        })?;
        if !valid_refs || bad_use {
            rollback(st);
            idx += 1;
            continue;
        }
        let next = out.get_or_insert_with(|| sel.clone());
        next.from.remove(idx);
        walk_select(next, 0, &mut |x, depth| {
            let ExprKind::Column(c) = &x.kind else { return Ok(false) };
            if c.levels_up != depth || c.rt_index != rt {
                return Ok(false);
            }
            let Some(rep) = usize::try_from(c.attnum - 1).ok().and_then(|i| exprs.get(i)) else {
                return Ok(false);
            };
            *x = shift_levels_up(rep.clone(), depth)?;
            Ok(true)
        })?;
    }
    Ok(out)
}

/// Shift level-relative column references in `expr` outward by `by` query levels.
fn shift_levels_up(mut expr: BoundExpr, by: u32) -> Result<BoundExpr> {
    if by == 0 {
        return Ok(expr);
    }
    walk_expr(&mut expr, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind && c.levels_up >= depth {
            c.levels_up += by;
        }
        Ok(false)
    })?;
    Ok(expr)
}

/// Extract simplified outer-level expressions from an inlined range-function plan when it is a
/// plain FROM-less single-row `LogicalProject` over `ScanSource::OneRow`.
fn simple_inlined_outputs(
    env: &pgarbor_catalog::CatalogEnv,
    plan: &LogicalPlan,
    columns: &[pgarbor_sql::ir::RangeColumn],
) -> Option<Vec<BoundExpr>> {
    let LogicalNode::Project(p) = &plan.node else { return None };
    if p.has_srf || p.n_visible != columns.len() || p.exprs.len() != columns.len() || !p.input.rels.is_empty() {
        return None;
    }
    let LogicalNode::Scan(s) = &p.input.node else { return None };
    if !matches!(s.source, ScanSource::OneRow) || !s.quals.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(columns.len());
    for (raw, col) in p.exprs.iter().zip(columns) {
        if raw.volatility() == Volatility::Volatile
            || raw.contains_srf()
            || raw.any(&mut |e| {
                matches!(
                    e.kind,
                    ExprKind::SubLink(_)
                        | ExprKind::SubPlan(_)
                        | ExprKind::Aggref(_)
                        | ExprKind::WindowFunc(_)
                        | ExprKind::Grouping(_)
                        | ExprKind::OuterRef(_)
                )
            })
        {
            return None;
        }
        let mut shifted = raw.clone();
        let mut ok = true;
        walk_expr(&mut shifted, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == depth {
                    ok = false;
                    return Ok(true);
                }
                if c.levels_up > depth {
                    c.levels_up -= 1;
                }
            }
            Ok(false)
        })
        .ok()?;
        if !ok {
            return None;
        }
        let collapsed = collapse_whole_row_field(env, shifted);
        if collapsed.ty.oid != col.ty.oid || (col.ty.typmod >= 0 && collapsed.ty.typmod != col.ty.typmod) {
            return None;
        }
        out.push(collapsed);
    }
    Some(out)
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
        RangeKind::Relation { oid, schema, name, .. } => {
            let env = st.ctx.env;
            // A sequence (`SELECT * FROM seq`) is a one-row virtual relation: last_value, log_cnt, is_called.
            if env.snapshot().relation(*oid).is_none() && env.snapshot().sequence(*oid).is_some() {
                if entry.access.select || !entry.access.select_cols.is_empty() {
                    st.unscanned.push(pgarbor_sql::ir::RulePrivilege {
                        table: *oid,
                        mode: pgarbor_catalog::model::acl_mode::SELECT,
                        columns: entry.access.select_cols.clone(),
                        check_as: entry.access.check_as,
                    });
                }
                return Ok(LogicalScan {
                    rt_index,
                    source: ScanSource::Table {
                        table: TableRef {
                            check_as: entry.access.check_as,
                            select_cols: entry.access.select_cols.clone(),
                            select_acl: (entry.access.select || !entry.access.select_cols.is_empty()).then_some(*oid),
                            oid: *oid,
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
                });
            }
            let rel = env
                .snapshot()
                .relation(*oid)
                .ok_or_else(|| internal(format!("could not open relation with OID {}", *oid)))?;
            let is_virtual = *oid < FIRST_NORMAL_OID || rel.kind == RelKind::Toast;
            if *oid >= FIRST_NORMAL_OID {
                st.note_relation(*oid)?;
            }
            if !is_virtual {
                let only = matches!(&entry.kind, RangeKind::Relation { only: true, .. });
                // A partitioned table stores nothing itself, so without a partition nothing is scanned.
                let partitioned = rel.kind == RelKind::PartitionedTable;
                // PG `has_subclass`: `rte->inh` follows `relhassubclass`, which outlives the last child until
                // ANALYZE; `expand_inherited_rtentry` then makes the table a child of itself.
                if !only && (partitioned || rel.had_subclass || env.inheritance_members(*oid).len() > 1) {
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
            let reader = crate::relstats::StatReader { table: *oid, check_as: entry.access.check_as, secured: has_policies, root: None };
            if !st.stat_readers.contains(&reader) {
                st.stat_readers.push(reader);
            }
            if entry.access.select || !entry.access.select_cols.is_empty() {
                st.unscanned.push(pgarbor_sql::ir::RulePrivilege {
                    table: *oid,
                    mode: pgarbor_catalog::model::acl_mode::SELECT,
                    columns: entry.access.select_cols.clone(),
                    check_as: entry.access.check_as,
                });
            }
            ScanSource::Table {
                table: TableRef {
                    check_as: entry.access.check_as,
                            select_cols: entry.access.select_cols.clone(),
                            select_acl: (entry.access.select || !entry.access.select_cols.is_empty()).then_some(*oid),
                    oid: *oid,
                    schema: schema.clone(),
                    name: name.clone(),
                    alias: entry.alias.clone(),
                    ncols: rel.columns.len() as u32,
                    col_types,
                },
                is_virtual,
            }
            .sampled(match &entry.kind {
                RangeKind::Relation { sample, .. } => sample.clone(),
                _ => None,
            })
        }
        RangeKind::Subquery { query } => {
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
                let mut qcopy = (**query).clone();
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
            ScanSource::Subquery(plan)
        }
        RangeKind::Function { funcs, with_ordinality } => {
            let body = if *with_ordinality { None } else { crate::inline::plan_range_function(st, funcs)? };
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
            match body {
                Some(query) => ScanSource::Subquery(query),
                None => ScanSource::Function { funcs: items, with_ordinality: *with_ordinality },
            }
        }
        RangeKind::Values { values } => ScanSource::Values {
            rows: simplify_rows(st, &values.rows)?,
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
fn without_unread_outputs(query: &BoundQuery, read: &[i16], defer_lateral: bool) -> Option<BoundQuery> {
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
fn secured_table(entry: &RangeEntry, rt_index: u32) -> Result<Option<(RangeEntry, Vec<BoundExpr>)>> {
    let RangeKind::Subquery { query } = &entry.kind else { return Ok(None) };
    let QueryBody::Select(sel) = &query.body else { return Ok(None) };
    let [table] = sel.range_table.as_slice() else { return Ok(None) };
    if !entry.access.rls_wrapper {
        return Ok(None);
    }
    let mut table = RangeEntry { alias: entry.alias.clone(), columns: entry.columns.clone(), ..table.clone() };
    // The statement reads these; the columns that only the conditions read need no privilege.
    table.access.select_cols = entry.access.select_cols.clone();
    let mut levels = sel.where_.clone().map(security_levels).unwrap_or_default();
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

/// Convert one FROM tree item (leaf or explicit join) to a logical plan.
pub fn build_from_item(st: &mut PlannerState, entries: &[RangeEntry], item: &FromItem, extras: &ScanExtras) -> Result<LogicalPlan> {
    match item {
        FromItem::Range(rt_index) => {
            let scan = build_range_scan(st, entries, *rt_index, extras)?;
            let mut plan = scan_to_plan(st, entries, scan)?;
            crate::placeholder::add_to(entries, &mut plan);
            add_computed_spanning_semi_anti(entries, &mut plan);
            Ok(plan)
        }
        FromItem::Join(join_item) => {
            let left = build_from_item(st, entries, &join_item.left, extras)?;
            let right = build_from_item(st, entries, &join_item.right, extras)?;
            let lateral = item_is_lateral(entries, &join_item.right);
            let join_type = match join_item.kind {
                JoinKind::Inner => JoinType::Inner,
                JoinKind::Left => JoinType::Left,
                JoinKind::Right => JoinType::Right,
                JoinKind::Full => JoinType::Full,
                JoinKind::Semi => JoinType::Semi,
                JoinKind::Anti => JoinType::Anti,
            };
            let quals = match &join_item.quals {
                Some(on) if matches!(join_type, JoinType::Left | JoinType::Right | JoinType::Full | JoinType::Anti) => {
                    simplify::simplify_join_quals(st, simplify::split_conjuncts(on.clone()))?
                }
                Some(on) => simplify::simplify_quals(st, simplify::split_conjuncts(on.clone()))?,
                None => Vec::new(),
            };
            let (right, quals) = if matches!(join_type, JoinType::Semi | JoinType::Anti) { with_own_quals(st, right, quals)? } else { (right, quals) };
            let mut plan = make_join(st, left, right, join_type, quals, lateral);
            if join_type == JoinType::Inner
                && join_item.quals.is_none()
                && entries.iter().any(|e| match &e.kind {
                    RangeKind::Computed { members, .. } if members.len() >= 2 => {
                        members.len() == plan.rels.len() && members.iter().all(|m| plan.rels.contains(m))
                    }
                    _ => false,
                })
                && let LogicalNode::Join(j) = &mut plan.node
            {
                st.from_lists += 1;
                j.from_list = Some((st.from_lists, 0));
            }
            crate::placeholder::add_to(entries, &mut plan);
            add_computed_spanning_semi_anti(entries, &mut plan);
            Ok(plan)
        }
    }
}

fn add_computed_spanning_semi_anti(entries: &[RangeEntry], plan: &mut LogicalPlan) {
    fn collect(lp: &LogicalPlan, out: &mut Vec<u32>) {
        for &r in &lp.rels {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        match &lp.node {
            LogicalNode::Join(j) => {
                collect(&j.left, out);
                collect(&j.right, out);
            }
            LogicalNode::Filter(f) => collect(&f.input, out),
            _ => {}
        }
    }
    let mut all_rels = Vec::new();
    collect(plan, &mut all_rels);
    for (rt, entry) in (1u32..).zip(entries) {
        if let RangeKind::Computed { exprs, members } = &entry.kind
            && !exprs.is_empty()
            && !plan.rels.contains(&rt)
            && !members.is_empty()
            && members.iter().all(|m| all_rels.contains(m))
        {
            plan.rels.push(rt);
            plan.rels.sort_unstable();
        }
    }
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

// ---------------------------------------------------------------------------------------------
// Query blocks
// ---------------------------------------------------------------------------------------------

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

fn build_select_block(st: &mut PlannerState, sel: &BoundSelect, q: &BoundQuery) -> Result<LogicalPlan> {
    let pushed = push_order_by_into_union_all(sel, q);
    let (sel, q) = match &pushed {
        Some((s, qq)) => (s, qq),
        None => (sel, q),
    };
    let names = range_names(&sel.range_table);
    in_level(st, names, |st| {
        note_tables(st, &sel.range_table);
        note_merged(st, q)?;
        let projected = build_select(st, sel, q)?;
        let plan = sort_limit::build_sort_limit_distinct(st, projected, Some(sel), q)?;
        finish_output(st, plan, q)
    })
}

/// Push computed `ORDER BY` expressions over a simple `UNION ALL` subquery down into each leaf
/// branch as a resjunk column so `setop`/`append` can plan `Merge Append` (e.g. `inherit:1793`:
/// `SELECT 1 - id AS c FROM (SELECT id FROM matest3 t1 UNION ALL SELECT id * 2 FROM matest3 t2) ss ORDER BY c`).
fn push_order_by_into_union_all(sel: &BoundSelect, q: &BoundQuery) -> Option<(BoundSelect, BoundQuery)> {
    if q.order_by.is_empty()
        || !q.locking.is_empty()
        || sel.where_.is_some()
        || sel.having.is_some()
        || !sel.group_by.exprs.is_empty()
        || sel.group_by.sets.is_some()
        || sel.has_aggs
        || sel.has_windows
        || sel.has_target_srfs
        || sel.distinct != DistinctSpec::None
        || sel.from.len() != 1
        || !matches!(sel.from.first(), Some(FromItem::Range(1)))
    {
        return None;
    }
    let entry = sel.range_table.first()?;
    let RangeKind::Subquery { query: sub_q } = &entry.kind else {
        return None;
    };
    if !sub_q.ctes.is_empty()
        || !sub_q.order_by.is_empty()
        || sub_q.limit.is_some()
        || sub_q.offset.is_some()
        || !sub_q.locking.is_empty()
        || !matches!(&sub_q.body, QueryBody::SetOp(b) if b.op == pgarbor_sql::ir::SetOpKind::Union && b.all)
    {
        return None;
    }
    fn pure_expr(e: &BoundExpr) -> bool {
        !e.contains_sublink()
            && !crate::cte::expr_volatile(e)
            && !e.contains_srf()
            && !e.any(&mut |x| matches!(&x.kind, ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::SubPlan(_)))
    }
    fn check_union_branches(q: &BoundQuery, width: usize) -> bool {
        if !q.ctes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() || !q.locking.is_empty() {
            return false;
        }
        match &q.body {
            QueryBody::SetOp(b) if b.op == pgarbor_sql::ir::SetOpKind::Union && b.all => {
                check_union_branches(&b.left, width) && check_union_branches(&b.right, width)
            }
            QueryBody::Select(s) => {
                s.distinct == DistinctSpec::None
                    && s.group_by.exprs.is_empty()
                    && s.group_by.sets.is_none()
                    && s.having.is_none()
                    && !s.has_aggs
                    && !s.has_windows
                    && !s.has_target_srfs
                    && !s.has_sublinks
                    && s.target_list.iter().filter(|t| !t.junk).count() == width
                    && s.target_list.iter().filter(|t| !t.junk).all(|t| pure_expr(&t.expr))
            }
            _ => false,
        }
    }
    let width = sub_q.output.len();
    if width == 0 || !check_union_branches(sub_q, width) {
        return None;
    }
    let mut to_push: Vec<(usize, BoundExpr)> = Vec::new();
    for key in &q.order_by {
        if key.using_op.is_some() {
            return None;
        }
        let target = sel.target_list.get(key.target_idx)?;
        let bare = strip_relabel(&target.expr);
        if matches!(&bare.kind, ExprKind::Column(_) | ExprKind::Const(_)) {
            continue;
        }
        if !pure_expr(&target.expr) {
            continue;
        }
        let only_sub = !target.expr.any(&mut |x| match &x.kind {
            ExprKind::Column(c) => {
                c.levels_up != 0
                    || c.rt_index != 1
                    || usize::try_from(c.attnum).ok().is_none_or(|n| n == 0 || n > width)
            }
            _ => false,
        });
        if only_sub && !to_push.iter().any(|(_, e)| e == &target.expr) {
            to_push.push((key.target_idx, target.expr.clone()));
        }
    }
    if to_push.is_empty() {
        return None;
    }
    fn append_to_union(q: &mut BoundQuery, pushed: &[BoundExpr]) -> bool {
        match &mut q.body {
            QueryBody::SetOp(b) => {
                if !append_to_union(&mut b.left, pushed) || !append_to_union(&mut b.right, pushed) {
                    return false;
                }
                for e in pushed {
                    b.types.push(e.ty);
                    if !b.collations.is_empty() {
                        b.collations.push(e.collation);
                    }
                    q.output.push(pgarbor_sql::ir::OutputColumn {
                        name: "?column?".to_string(),
                        ty: e.ty,
                        origin: None,
                    });
                }
                true
            }
            QueryBody::Select(s) => {
                let visible: Vec<BoundExpr> = s.target_list.iter().filter(|t| !t.junk).map(|t| t.expr.clone()).collect();
                let mut extra = Vec::with_capacity(pushed.len());
                for e in pushed {
                    let mapped = e.clone().transform(&mut |x: BoundExpr| match &x.kind {
                        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 => {
                            let idx = usize::try_from(c.attnum - 1).map_err(|_| internal("union push col"))?;
                            let rep = visible.get(idx).cloned().ok_or_else(|| internal("union push oob"))?;
                            Ok(if x.collation != 0 { rep.collated(x.collation) } else { rep })
                        }
                        _ => Ok(x),
                    });
                    let Ok(mapped) = mapped else { return false };
                    extra.push(pgarbor_sql::ir::TargetEntry {
                        expr: mapped,
                        name: "?column?".to_string(),
                        junk: false,
                        origin: None,
                    });
                }
                // Insert before any trailing junk entries so visible count matches SetOp width.
                let first_junk = s.target_list.iter().position(|t| t.junk).unwrap_or(s.target_list.len());
                s.target_list.splice(first_junk..first_junk, extra);
                for e in pushed {
                    q.output.push(pgarbor_sql::ir::OutputColumn {
                        name: "?column?".to_string(),
                        ty: e.ty,
                        origin: None,
                    });
                }
                true
            }
            _ => false,
        }
    }
    let pushed_exprs: Vec<BoundExpr> = to_push.iter().map(|(_, e)| e.clone()).collect();
    let mut new_sub = (**sub_q).clone();
    if !append_to_union(&mut new_sub, &pushed_exprs) {
        return None;
    }
    let mut new_sel = sel.clone();
    let mut new_q = q.clone();
    let RangeKind::Subquery { query } = &mut new_sel.range_table[0].kind else {
        return None;
    };
    *query = Box::new(new_sub);
    let mut next_attnum = width as i16 + 1;
    let mut remap_idx: Vec<(usize, usize)> = Vec::with_capacity(to_push.len());
    for (orig_idx, expr) in to_push {
        new_sel.range_table[0].columns.push(pgarbor_sql::ir::RangeColumn {
            name: "?column?".to_string(),
            ty: expr.ty,
            dropped: false,
            mark: Default::default(),
        });
        let junk_idx = new_sel.target_list.len();
        new_sel.target_list.push(pgarbor_sql::ir::TargetEntry {
            expr: BoundExpr::column(0, 1, next_attnum, expr.ty).collated(expr.collation),
            name: "?column?".to_string(),
            junk: true,
            origin: None,
        });
        remap_idx.push((orig_idx, junk_idx));
        next_attnum += 1;
    }
    for key in &mut new_q.order_by {
        if let Some((_, junk_idx)) = remap_idx.iter().find(|(orig, _)| *orig == key.target_idx) {
            key.target_idx = *junk_idx;
        }
    }
    Some((new_sel, new_q))
}

fn build_values_block(st: &mut PlannerState, bv: &BoundValues, q: &BoundQuery) -> Result<LogicalPlan> {
    // As the body of a view or sub-query the list is a range table entry of its own to EXPLAIN, beside the sub-query's.
    let names = match st.range_names.is_empty() {
        true => Vec::new(),
        false => vec![("*VALUES*".to_string(), (1..=bv.types.len()).map(|n| format!("column{n}")).collect())],
    };
    in_level(st, names, |st| {
        note_merged(st, q)?;
        let rows = simplify_rows(st, &bv.rows)?;
        let vars: Vec<BoundExpr> = bv
            .types
            .iter()
            .enumerate()
            .map(|(i, ty)| BoundExpr::column(0, 0, (i + 1) as i16, *ty))
            .collect();
        let out: Vec<OutCol> = bv
            .types
            .iter()
            .enumerate()
            .map(|(i, ty)| OutCol {
                name: format!("column{}", i + 1),
                ty: *ty,
            })
            .collect();
        let level = st.current_level();
        let scan = LogicalScan {
            rt_index: 0,
            source: ScanSource::Values { rows },
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        };
        let plan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(scan)),
            vars,
            out,
            rels: Vec::new(),
            level,
        };
        let plan = sort_limit::build_sort_limit_distinct(st, plan, None, q)?;
        finish_output(st, plan, q)
    })
}

fn build_setop_block(st: &mut PlannerState, body: &SetOpBody, q: &BoundQuery) -> Result<LogicalPlan> {
    in_level(st, Vec::new(), |st| {
        let level = st.current_level();
        st.setop_levels.push(level);
        note_merged(st, q)?;
        let mut plan = setop::build_setop(st, body)?;
        // The set-operation node itself belongs to this block (its children carry their own levels).
        plan.level = st.current_level();
        let plan = sort_limit::build_sort_limit_distinct(st, plan, None, q)?;
        finish_output(st, plan, q)
    })
}

/// Make the top plan of a query block expose exactly the query's visible output and carry its final
/// names/types. Sort/limit/distinct already dropped junk entries; a wider plan gets a defensive
/// projection over its first `output.len()` slots.
fn finish_output(st: &PlannerState, mut plan: LogicalPlan, q: &BoundQuery) -> Result<LogicalPlan> {
    let width = q.output.len();
    if plan.vars.len() < width {
        return Err(internal("query plan produces fewer columns than its output"));
    }
    if plan.vars.len() > width {
        let exprs: Vec<BoundExpr> = plan.vars[..width].to_vec();
        let rels = plan.rels.clone();
        let level = st.current_level();
        let project = LogicalProject {
            input: plan,
            exprs: exprs.clone(),
            n_visible: width,
            has_srf: false,
        };
        plan = LogicalPlan {
            node: LogicalNode::Project(Box::new(project)),
            vars: exprs,
            out: Vec::new(),
            rels,
            level,
        };
    }
    plan.out = output_cols(q);
    Ok(plan)
}

/// FROM, then the target list (steps 2 and 6 of the module docs, plus WHERE/aggregation/windows).
fn build_from_clause(st: &mut PlannerState, sel: &BoundSelect, extras: &ScanExtras) -> Result<LogicalPlan> {
    match sel.from.len() {
        0 => {
            let scan = LogicalScan {
                rt_index: 0,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            };
            let mut plan = scan_to_plan(st, &sel.range_table, scan)?;
            crate::placeholder::add_to(&sel.range_table, &mut plan);
            Ok(plan)
        }
        1 => build_from_item(st, &sel.range_table, &sel.from[0], extras),
        _ => {
            let mut items: Vec<LogicalPlan> = Vec::with_capacity(sel.from.len());
            for item in &sel.from {
                items.push(build_from_item(st, &sel.range_table, item, extras)?);
            }
            let items = merged_lists(st, &sel.range_table, items)?;
            let (mut plan, leftover) = join::order_join_tree(st, items, Vec::new())?;
            crate::placeholder::add_to(&sel.range_table, &mut plan);
            if leftover.is_empty() {
                Ok(plan)
            } else {
                pushdown::push_down_quals(st, plan, leftover)
            }
        }
    }
}

/// The items that came from the FROM list of one merged sub-query stay a list of their own, as its `FromExpr` does in
/// PostgreSQL, so that `from_collapse_limit` can keep them together.
fn merged_lists(st: &mut PlannerState, entries: &[RangeEntry], mut items: Vec<LogicalPlan>) -> Result<Vec<LogicalPlan>> {
    let mut lists: Vec<&Vec<u32>> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            RangeKind::Computed { members, .. } => Some(members),
            _ => None,
        })
        .collect();
    // Inner lists first.
    lists.sort_by_key(|members| members.len());
    for members in lists {
        let inside = |p: &LogicalPlan| !p.rels.is_empty() && p.rels.iter().all(|r| members.contains(r));
        let Some(start) = items.iter().position(inside) else { continue };
        let count = items.iter().skip(start).take_while(|p| inside(p)).count();
        if count < 2 || count == items.len() {
            continue;
        }
        let part: Vec<LogicalPlan> = items.drain(start..start + count).collect();
        let (plan, _) = join::order_join_tree(st, part, Vec::new())?;
        items.insert(start, plan);
    }
    Ok(items)
}

/// The rows the aggregate takes (PG `make_group_input_target`): where a grouping key has to be computed, a projection below
/// it returns the keys first, in the order of the target list, and then the columns the other expressions read. The
/// aggregate finds each key there by structural equality. A set-returning function or a sub-select in a key runs there,
/// once per row.
fn compute_group_keys(st: &PlannerState, input: LogicalPlan, sel: &BoundSelect) -> LogicalPlan {
    let mut order = sel.group_by.exprs.clone();
    order.sort_unstable();
    let keys: Vec<BoundExpr> = order.iter().filter_map(|&idx| sel.target_list.get(idx)).map(|entry| entry.expr.clone()).collect();
    let level = st.current_level();
    let computed = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) => c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index)),
        ExprKind::Const(_) => false,
        _ => true,
    };
    // An expression over values of merged sub-queries is computed where those are ([`crate::placeholder`]).
    let over_values = |e: &BoundExpr| {
        !matches!(e.kind, ExprKind::Column(_))
            && e.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index))))
    };
    if keys.iter().any(over_values) {
        let added = keys.into_iter().filter(|e| e.contains_srf() || e.contains_sublink());
        return append_columns(input, added.collect());
    }
    if !keys.iter().any(computed) {
        return input;
    }
    let mut exprs: Vec<BoundExpr> = Vec::with_capacity(keys.len() + input.vars.len());
    for e in keys.into_iter().chain(input.vars.iter().cloned()) {
        if !matches!(e.kind, ExprKind::Const(_)) && !exprs.contains(&e) {
            exprs.push(e);
        }
    }
    projection(input, exprs)
}

/// `input` with the expressions `added` that it does not compute already as further columns.
pub(crate) fn append_columns(input: LogicalPlan, added: Vec<BoundExpr>) -> LogicalPlan {
    let mut exprs = input.vars.clone();
    for e in added {
        if !exprs.contains(&e) {
            exprs.push(e);
        }
    }
    if exprs.len() == input.vars.len() {
        return input;
    }
    projection(input, exprs)
}

/// `input` returning `exprs`.
fn projection(input: LogicalPlan, exprs: Vec<BoundExpr>) -> LogicalPlan {
    let has_srf = exprs.iter().any(|e| crate::srf_cost::makes_set(e, &input.vars));
    let out = exprs
        .iter()
        .map(|e| match input.vars.iter().position(|v| v == e).and_then(|i| input.out.get(i)) {
            Some(col) => col.clone(),
            None => OutCol { name: "?column?".into(), ty: e.ty },
        })
        .collect();
    let (rels, level, n_visible) = (input.rels.clone(), input.level, exprs.len());
    LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject { input, exprs: exprs.clone(), n_visible, has_srf })),
        vars: exprs,
        out,
        rels,
        level,
    }
}

/// Step 6: `LogicalProject` over every target entry (junk entries last).
fn project_targets(st: &mut PlannerState, input: LogicalPlan, sel: &BoundSelect) -> Result<LogicalPlan> {
    let mut exprs: Vec<BoundExpr> = Vec::with_capacity(sel.target_list.len());
    let mut out: Vec<OutCol> = Vec::with_capacity(sel.target_list.len());
    for target in &sel.target_list {
        let mut raw = target.expr.clone();
        expand_values_whole_row_null_tests(&sel.range_table, &mut raw);
        let expr = simplify::simplify_expr(st, raw)?;
        out.push(OutCol {
            name: target.name.clone(),
            ty: expr.type_id(),
        });
        exprs.push(expr);
    }
    // PG keeps the keys of every window as resjunk entries, ORDER BY before PARTITION BY
    // (`transformWindowDefinitions`). Nothing reads them, so only a plan that lists its outputs has them.
    if st.ctx.options.verbose {
        for w in &sel.windows {
            for key in w.order_by.iter().map(|k| &k.expr).chain(&w.partition_by) {
                let key = simplify::simplify_expr(st, key.clone())?;
                // Evaluating a volatile key once more would change what EXPLAIN ANALYZE measures.
                if !exprs.contains(&key) && key.volatility() != Volatility::Volatile {
                    out.push(OutCol { name: "?column?".into(), ty: key.type_id() });
                    exprs.push(key);
                }
            }
        }
    }
    let n_visible = sel.visible_targets().count();
    let rels = input.rels.clone();
    let level = st.current_level();
    // Sets that are grouping or window values are columns of the input by now.
    let has_srf = sel.has_target_srfs && exprs.iter().any(|e| crate::srf_cost::makes_set(e, &input.vars));
    Ok(LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject {
            input,
            exprs: exprs.clone(),
            n_visible,
            has_srf,
        })),
        vars: exprs,
        out,
        rels,
        level,
    })
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// OID of `pg_class`, whose rows are known by their `oid` column, not by a row id.
pub(crate) const PG_CLASS: u32 = 1259;

/// Range-table indexes that must carry a row-id slot: the tables among the entries that the locking clauses name
/// ([`row_marks::spread`]), plus non-locked base tables referenced in the same query (`ROW_MARK_REFERENCE` for EPQ).
fn rowid_range_indexes(sel: &BoundSelect, q: &BoundQuery) -> Vec<u32> {
    let is_table = |rt: &u32| {
        entry_at(&sel.range_table, *rt).is_ok_and(|e| {
            matches!(e.kind, RangeKind::Relation { oid, .. } if oid != PG_CLASS) || e.access.rls_wrapper
        })
    };
    let mut out: Vec<u32> = q.locking.iter().flat_map(|clause| clause.of.iter().copied()).filter(is_table).collect();
    if !q.locking.is_empty() {
        for rt in row_marks::ranges(&sel.from) {
            if !out.contains(&rt) && is_table(&rt) {
                out.push(rt);
            }
        }
    }
    out
}

/// Range-table indexes of the `pg_class` entries that the locking clauses name.
fn locked_class_indexes(sel: &BoundSelect, q: &BoundQuery) -> Vec<u32> {
    let is_class = |rt: &u32| entry_at(&sel.range_table, *rt).is_ok_and(|e| matches!(e.kind, RangeKind::Relation { oid, .. } if oid == PG_CLASS));
    q.locking.iter().flat_map(|clause| clause.of.iter().copied()).filter(is_class).collect()
}

/// Lock the tables that the locking clauses name; a sub-select has clauses of its own.
fn wrap_lock_rows(plan: LogicalPlan, sel: &BoundSelect, q: &BoundQuery) -> Result<LogicalPlan> {
    let mut tables: Vec<LockedTable> = Vec::new();
    for clause in &q.locking {
        for &rt_index in &clause.of {
            let entry = entry_at(&sel.range_table, rt_index)?;
            let secured = secured_table(entry, rt_index)?.map(|(table, _)| table);
            let entry = secured.as_ref().unwrap_or(entry);
            if let RangeKind::Relation { oid, .. } = &entry.kind {
                // Of the system catalogs only the rows of `pg_class` can be locked: they have a key to lock.
                if *oid < FIRST_NORMAL_OID && *oid != PG_CLASS {
                    return Err(PgError::unimplemented("PLN-01", "FOR UPDATE/SHARE on a system catalog"));
                }
                let (strength, wait, check_as) = (clause.strength, clause.wait, entry.access.check_as);
                tables.push(LockedTable { table: *oid, rt_index, strength, wait, check_as });
            }
        }
    }
    if tables.is_empty() {
        return Ok(plan);
    }
    let (vars, out, rels, level) = (plan.vars.clone(), plan.out.clone(), plan.rels.clone(), plan.level);
    let node = LogicalNode::LockRows(Box::new(LogicalLockRows { input: plan, tables, barrier: false }));
    Ok(LogicalPlan { node, vars, out, rels, level })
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

/// Sorted union of two range-table index lists.
fn merge_rels(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut v: Vec<u32> = a.iter().chain(b.iter()).copied().collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// True when some range entry under `item` is LATERAL (it may reference earlier FROM items).
fn item_is_lateral(entries: &[RangeEntry], item: &FromItem) -> bool {
    match item {
        FromItem::Range(rt_index) => match entry_at(entries, *rt_index) {
            Ok(entry) => entry.lateral,
            Err(_) => false,
        },
        FromItem::Join(join_item) => item_is_lateral(entries, &join_item.left) || item_is_lateral(entries, &join_item.right),
    }
}

/// Join node over two planned inputs: `vars` and `out` are `left ++ right`, `rels` the union.
fn make_join(
    st: &PlannerState,
    left: LogicalPlan,
    right: LogicalPlan,
    join_type: JoinType,
    mut quals: Vec<BoundExpr>,
    lateral: bool,
) -> LogicalPlan {
    crate::planner::drop_join_null_tests(st, &left, &right, &mut quals);
    let (mut rels, mut vars, mut out) = (left.rels.clone(), left.vars.clone(), left.out.clone());
    // Semijoins and antijoins return the rows of their left side.
    if !matches!(join_type, JoinType::Semi | JoinType::Anti) {
        rels = merge_rels(&left.rels, &right.rels);
        vars.extend(right.vars.iter().cloned());
        out.extend(right.out.iter().cloned());
    }
    let level = st.current_level();
    LogicalPlan {
        node: LogicalNode::Join(Box::new(LogicalJoin {
            join_type,
            left,
            right,
            quals,
            lateral,
            above: None,
            from_list: None,
        })),
        vars,
        out,
        rels,
        level,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{AccessNeeded, BoundValues, JoinItem, OutputColumn, RangeColumn, RangeFunction, TargetEntry};

    fn int4_column(name: &str) -> RangeColumn {
        RangeColumn {
            name: name.to_string(),
            ty: TypeId::INT4,
            dropped: false,
            mark: Default::default(),
        }
    }

    /// `alias` = a function scan `f() AS alias(col int4)`.
    fn function_entry(alias: &str, col: &str) -> RangeEntry {
        RangeEntry {
            kind: RangeKind::Function {
                funcs: vec![RangeFunction {
                    expr: BoundExpr::null(TypeId::INT4),
                    columns: vec![int4_column(col)],
                }],
                with_ordinality: false,
            },
            alias: alias.to_string(),
            columns: vec![int4_column(col)],
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        }
    }

    #[test]
    fn one_row_scan_has_no_columns() -> Result<()> {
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
        let scan = LogicalScan {
            rt_index: 0,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        };
        let plan = scan_to_plan(&mut st, &[], scan)?;
        assert!(plan.vars.is_empty());
        assert!(plan.out.is_empty());
        assert!(plan.rels.is_empty());
        assert!(matches!(plan.node, LogicalNode::Scan(_)));
        Ok(())
    }

    #[test]
    fn function_scan_exposes_entry_columns() -> Result<()> {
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
        let entries = vec![function_entry("g", "n")];
        let scan = build_range_scan(&mut st, &entries, 1, &ScanExtras::default())?;
        match &scan.source {
            ScanSource::Function { funcs, with_ordinality } => {
                assert_eq!(funcs.len(), 1);
                assert!(funcs[0].columns == vec![TypeId::INT4]);
                assert!(!*with_ordinality);
            }
            other => panic!("unexpected scan source: {other:?}"),
        }
        let plan = scan_to_plan(&mut st, &entries, scan)?;
        assert!(plan.vars == vec![BoundExpr::column(0, 1, 1, TypeId::INT4)]);
        assert_eq!(plan.rels, vec![1]);
        assert_eq!(plan.out.len(), 1);
        assert_eq!(plan.out[0].name, "n");
        Ok(())
    }

    #[test]
    fn explicit_inner_join_without_quals_keeps_both_sides() -> Result<()> {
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
        let entries = vec![function_entry("a", "x"), function_entry("b", "y")];
        let item = FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Inner,
            left: FromItem::Range(1),
            right: FromItem::Range(2),
            quals: None,
            using: Vec::new(),
            using_alias: None,
            alias: None,
        }));
        let plan = build_from_item(&mut st, &entries, &item, &ScanExtras::default())?;
        assert_eq!(plan.rels, vec![1, 2]);
        assert_eq!(plan.vars.len(), 2);
        assert_eq!(plan.level, st.current_level());
        match &plan.node {
            LogicalNode::Join(join) => {
                assert_eq!(join.join_type, JoinType::Inner);
                assert!(join.quals.is_empty());
                assert!(!join.lateral);
            }
            other => panic!("unexpected node: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn virtual_relation_is_not_a_dependency() -> Result<()> {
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
        let entries = vec![RangeEntry {
            kind: RangeKind::Relation {
                oid: 1259,
                schema: "pg_catalog".to_string(),
                name: "pg_class".to_string(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: "c".to_string(),
            columns: Vec::new(),
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        }];
        let scan = build_range_scan(&mut st, &entries, 1, &ScanExtras::default())?;
        match &scan.source {
            ScanSource::Table { table, is_virtual } => {
                assert!(*is_virtual);
                assert_eq!(table.oid, 1259);
                assert_eq!(table.alias, "c");
            }
            other => panic!("unexpected scan source: {other:?}"),
        }
        assert!(st.dep_relations.is_empty());
        Ok(())
    }

    #[test]
    fn unknown_relation_is_an_error() -> Result<()> {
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
        let entries = vec![RangeEntry {
            kind: RangeKind::Relation {
                oid: 99_999,
                schema: "public".to_string(),
                name: "missing".to_string(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: "missing".to_string(),
            columns: Vec::new(),
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        }];
        assert!(build_range_scan(&mut st, &entries, 1, &ScanExtras::default()).is_err());
        Ok(())
    }

    /// `(VALUES (0), (100)) v(pct)`: PostgreSQL pulls the subquery up, so EXPLAIN names the
    /// scan `"*VALUES*"` with the default column names, not the alias `v(pct)`.
    #[test]
    fn values_entry_is_named_by_its_pulled_up_values_range() {
        let values = RangeEntry {
            kind: RangeKind::Values {
                values: BoundValues {
                    rows: vec![vec![BoundExpr::null(TypeId::INT4)]],
                    types: vec![TypeId::INT4],
                },
            },
            alias: "v".to_string(),
            columns: vec![int4_column("pct")],
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        };
        let names = range_names(&[values]);
        assert_eq!(names, vec![("*VALUES*".to_string(), vec!["column1".to_string()])]);
    }

    #[test]
    fn select_without_from_is_project_over_one_row() -> Result<()> {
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
        let sel = BoundSelect {
            target_list: vec![TargetEntry {
                expr: BoundExpr::bool_const(true),
                name: "bool".to_string(),
                junk: false,
                origin: None,
            }],
            ..BoundSelect::empty()
        };
        let q = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(sel)),
            output: vec![OutputColumn {
                name: "bool".to_string(),
                ty: TypeId::BOOL,
                origin: None,
            }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let plan = build_query(&mut st, &q)?;
        assert_eq!(plan.vars.len(), 1);
        match &plan.node {
            LogicalNode::Project(project) => match &project.input.node {
                LogicalNode::Scan(scan) => assert!(matches!(scan.source, ScanSource::OneRow)),
                other => panic!("unexpected input: {other:?}"),
            },
            other => panic!("unexpected node: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn shift_levels_up_adjusts_only_outer_refs() -> Result<()> {
        let expr = BoundExpr::column(0, 1, 2, TypeId::INT8);
        assert_eq!(shift_levels_up(expr.clone(), 0)?, expr);
        assert_eq!(shift_levels_up(expr.clone(), 2)?, BoundExpr::column(2, 1, 2, TypeId::INT8));
        Ok(())
    }

    #[test]
    fn collapse_whole_row_field_reads_live_composite_attribute() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        // Resolve pg_type (relation OID 1247) rowtype so we test a real composite type.
        let rowtype = env.snapshot().relation(1247).expect("pg_type exists").rowtype;
        let whole = BoundExpr::column(0, 1, 0, TypeId::of(rowtype));
        let sel = BoundExpr::new(
            ExprKind::FieldSelect(Box::new(pgarbor_sql::ir::FieldSelect {
                arg: whole,
                field: 1,
                field_name: "oid".to_string(),
            })),
            TypeId::OID,
        );
        let collapsed = collapse_whole_row_field(&env, sel);
        assert_eq!(collapsed, BoundExpr::column(0, 1, 1, TypeId::OID));
        Ok(())
    }

    #[test]
    fn push_order_by_into_union_all_appends_resjunk_sort_key() -> Result<()> {
        let (mut kv, mut env) = testing::bootstrapped()?;
        for ddl in ["create table u1 (id int)", "create table u2 (id int)"] {
            let raw = pgarbor_sql::parse_one(ddl)?;
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx)?;
            let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                _ => Ok(()),
            })?;
            env = next;
        }
        let sql = "select 1 - id as c from (select id from u1 t1 union all select id * 2 from u2 t2) ss order by c";
        let raw = pgarbor_sql::parse_one(sql)?;
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx)?;
        let pgarbor_sql::ir::BoundStatement::Query(q) = bound.statement else {
            panic!("expected query");
        };
        let QueryBody::Select(sel) = &q.body else {
            panic!("expected select");
        };
        let (pushed_sel, pushed_q) = push_order_by_into_union_all(sel, &q).expect("should push order by");
        assert_eq!(pushed_sel.target_list.len(), 2);
        assert!(pushed_sel.target_list[1].junk);
        assert_eq!(pushed_q.order_by[0].target_idx, 1);
        let RangeKind::Subquery { query: sub_q } = &pushed_sel.range_table[0].kind else {
            panic!("expected subquery");
        };
        assert_eq!(sub_q.output.len(), 2);
        Ok(())
    }

    #[test]
    fn without_unread_outputs_replaces_consts_and_defers_lateral_outer_refs() {
        let make_sel = |exprs: Vec<BoundExpr>| BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(BoundSelect {
                range_table: Vec::new(),
                from: Vec::new(),
                where_: None,
                group_by: pgarbor_sql::ir::GroupBy::default(),
                having: None,
                windows: Vec::new(),
                distinct: DistinctSpec::None,
                target_list: exprs
                    .into_iter()
                    .enumerate()
                    .map(|(i, expr)| pgarbor_sql::ir::TargetEntry {
                        expr,
                        name: format!("c{}", i + 1),
                        junk: false,
                        origin: None,
                    })
                    .collect(),
                has_aggs: false,
                has_windows: false,
                has_target_srfs: false,
                has_sublinks: false,
            })),
            output: Vec::new(),
            order_by: Vec::new(),
            limit: Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };

        // Constant non-NULL output is replaced with NULL (join:4843).
        let q_const = make_sel(vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]);
        let rewritten = without_unread_outputs(&q_const, &[], true).expect("const replaced");
        let QueryBody::Select(sel) = &rewritten.body else { unreachable!() };
        assert_eq!(sel.target_list[0].expr, BoundExpr::null(TypeId::INT4));

        // Already-NULL output is a no-op.
        let q_null = make_sel(vec![BoundExpr::null(TypeId::INT4)]);
        assert!(without_unread_outputs(&q_null, &[], true).is_none());

        // Outer-column output in a simple table-less lateral subquery is deferred (join:4800).
        let q_outer = make_sel(vec![
            BoundExpr::column(1, 1, 1, TypeId::INT4),
            BoundExpr::constant(Datum::Int4(7), TypeId::INT4),
        ]);
        let deferred = without_unread_outputs(&q_outer, &[], true).expect("const replaced, outer deferred");
        let QueryBody::Select(sel) = &deferred.body else { unreachable!() };
        assert_eq!(sel.target_list[0].expr, BoundExpr::column(1, 1, 1, TypeId::INT4));
        assert_eq!(sel.target_list[1].expr, BoundExpr::null(TypeId::INT4));

        // When defer_lateral is false, the outer column is replaced immediately.
        let eager = without_unread_outputs(&q_outer, &[], false).expect("both replaced");
        let QueryBody::Select(sel) = &eager.body else { unreachable!() };
        assert_eq!(sel.target_list[0].expr, BoundExpr::null(TypeId::INT4));
        assert_eq!(sel.target_list[1].expr, BoundExpr::null(TypeId::INT4));
    }
}

/// `ONLY` on a partitioned table, which stores nothing itself, reads no row: a condition that says so.
fn without_rows(st: &PlannerState, entry: &RangeEntry) -> Vec<BoundExpr> {
    let RangeKind::Relation { oid, only: true, .. } = &entry.kind else { return Vec::new() };
    if st.ctx.env.snapshot().is_partitioned(*oid) { vec![BoundExpr::bool_const(false)] } else { Vec::new() }
}
