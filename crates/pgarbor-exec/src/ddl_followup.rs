//! Data-level consequences of DDL (lease EXE-34, sonnet): `FollowUp` execution and table rewrites.
//! PG: `commands/tablecmds.c` (`ATRewriteTable`, `ATRewriteTables`), `commands/indexcmds.c`,
//! `catalog/index.c` (`index_build`). Called by the `ddl_*` handlers right after `run_ddl`, with the
//! statement's `DdlOutcome::follow_ups` in order. `cx.se.env` already shows the NEW catalog.
//!
//! | `FollowUp` | action |
//! |---|---|
//! | `BuildIndex{index, table}` | `index_maint::build_index(td, idx)` (unique duplicates -> 23505 `could not create unique index "i"` / `Key (a)=(1) is duplicated.`) |
//! | `ValidateNotNull{table, attnum}` | scan the table; first row with NULL in `attnum` -> `error::column_contains_nulls` (23502) |
//! | `ValidateCheck{table, constraint}` | scan; evaluate the CHECK; FALSE -> `error::check_violated_by_existing` (23514); the catalog marks the constraint validated already |
//! | `ValidateForeignKey{table, constraint}` | `fk::validate_foreign_key` |
//! | `RewriteTable{table}` | [`rewrite_table`] with the `ColumnRewrite`s collected by the handler |
//! | `DropRelationData{relation}` | `rowstore::delete_relation_data(relation)` |
//! | `CreateSequenceState{sequence}` | `ExecTxn::seq_create(oid, params)` with `SequenceParams` from the new catalog row (`snapshot.sequence(oid)`; `start` value is the initial `last_value`, `is_called = false`) |
//! | `DropSequenceState{sequence}` | `seq_drop` |
//! | `RestartSequence{sequence, value}` | `seq_restart(oid, value)` |
//! | `PopulateMatView{relation}` | `ctas::populate_matview(cx, relation)` |
//! | `RebuildIndexes{table}` | `index_maint::rebuild_unchecked` |
//! | `ConformComposite{..}` | rewrite the stored values of a composite type to its new attribute list |
//! | `Refuse(error)` | fail with `error` |
//! Validation scans run under the DDL's relation lock; they read the transaction view and take no row
//! locks. Every loop polls `check_interrupts` per 1024 rows.
//!
//! ## `rewrite_table`
//! ALTER COLUMN TYPE / ADD COLUMN with a volatile default / STORED generated column changes: rewrite
//! EVERY heap row of `table` once. For each row (old image decoded with the OLD column layout = the
//! stored tuple; the tuple is self-describing and positional): start from the old values; for each
//! [`ColumnRewrite`] set slot `attnum - 1`: `Using{expr}` -> `eval_standalone(expr, old_row)` (the USING
//! expression is bound over the OLD columns and already cast to the new type; assignment-cast errors
//! such as 22P02 / 22003 / `column "a" cannot be cast automatically` surface here), `FromDefault` -> the
//! column's default expression of the NEW catalog evaluated per row (`nextval`, `random()` get a value
//! per row), `Generated` -> the generation expression over the row; then write the full new row at the
//! same rowid (`rowstore::write_row`) after validating NOT NULL and CHECK; constraint failures abort the
//! statement. Finally rebuild ALL indexes of the table: `delete_relation_data(index)` for each, then
//! `index_maint::build_index`. Dropped columns stay NULL slots.
use std::collections::HashMap;
use std::ops::Bound;
use std::rc::Rc;

use pgarbor_core::later::StorageChange;
use pgarbor_catalog::model::common::StoredExpr;
use pgarbor_catalog::FollowUp;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::sequence::SequenceParams;
use pgarbor_sql::binder::target_table::type_default_of;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::record_version;
use pgarbor_types::range::{range_subtype_of, Range};
use pgarbor_types::registry::base_type;
use pgarbor_types::{Datum, TypeEnv};

use crate::analyze::sizes::{self, BuiltIndex, HeapCount, Origin};
use crate::constraints;
use crate::context::{ExecContext, SessionEnv};
use crate::ctas;
use crate::error;
use crate::eval;
use crate::fk;
use crate::index_build;
use crate::index_key;
use crate::index_maint;
use crate::index_method;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};
use crate::txn::kv_scan_vec;

/// PG `AT_REWRITE_ACCESS_METHOD`.
const REWRITE_ACCESS_METHOD: i32 = 8;

/// How a column of a rewritten table obtains its new value (module docs).
// CONTRACT
#[derive(Clone, Debug)]
pub enum ColumnRewrite {
    /// `ALTER COLUMN TYPE ... USING expr` (expr over the OLD row, result already of the new type).
    Using { attnum: i16, expr: BoundExpr },
    /// The table before the statement. USING expressions read rows in this layout: columns the statement
    /// drops still have values, and a short row yields the missing value of the old type.
    OldRows(Rc<TableDesc>),
    /// ADD COLUMN with a volatile DEFAULT: evaluate the column default for every existing row.
    FromDefault { attnum: i16 },
    /// STORED generated column added/changed: evaluate its generation expression.
    Generated { attnum: i16 },
}

/// PG `tab->rewrite`: AT_REWRITE_DEFAULT_VAL (2) for an added volatile default or a generated column,
/// with AT_REWRITE_COLUMN_REWRITE (4) for a changed type: one statement may give both. A rewrite that
/// changes no column is AT_REWRITE_ALTER_PERSISTENCE (1).
fn rewrite_reason(rewrites: &[ColumnRewrite]) -> i32 {
    if rewrites.is_empty() {
        return 1;
    }
    let reason = rewrites.iter().fold(0, |reason, r| {
        reason
            | match r {
                ColumnRewrite::FromDefault { .. } | ColumnRewrite::Generated { .. } => 2,
                ColumnRewrite::Using { .. } => 4,
                ColumnRewrite::OldRows(_) => 0,
            }
    });
    if reason == 0 { 4 } else { reason }
}

/// Execute `follow_ups` in order (module docs). `rewrites` applies to every `RewriteTable` among them
/// whose table matches `rewrite_table_oid`; any other `RewriteTable` rebuilds its rows and indexes
/// without column rewrites.
pub fn run_followups(
    cx: &mut ExecContext,
    follow_ups: &[FollowUp],
    rewrite_table_oid: Option<Oid>,
    rewrites: &[ColumnRewrite],
) -> Result<()> {
    let rewrites: Vec<(Oid, ColumnRewrite)> =
        rewrite_table_oid.iter().flat_map(|t| rewrites.iter().map(move |r| (*t, r.clone()))).collect();
    run_followups_by_table(cx, follow_ups, &rewrites)
}

/// [`run_followups`] for a statement that changes columns of several relations (ALTER TABLE
/// recursion): each rewritten table gets the rewrites listed under its OID.
pub(crate) fn run_followups_by_table(
    cx: &mut ExecContext,
    follow_ups: &[FollowUp],
    rewrites: &[(Oid, ColumnRewrite)],
) -> Result<()> {
    // A transaction snapshot may lack rows committed since it was taken. Work that reads the whole
    // table must not miss them.
    let mut scanned: Vec<Oid> = follow_ups.iter().filter_map(scanned_table).collect();
    scanned.sort_unstable();
    scanned.dedup();
    // Composite values are changed in place: the latest rows would then show as this transaction's own.
    let changed_in_place: Vec<Oid> = (follow_ups.iter())
        .filter_map(|f| match f {
            FollowUp::ConformComposite { table, .. } => Some(*table),
            _ => None,
        })
        .collect();
    if !changed_in_place.is_empty() {
        cx.txn.ensure_rewrite_snapshot(&changed_in_place)?;
    }
    with_table_rows(cx, &scanned, |cx| run_followups_on_rows(cx, follow_ups, rewrites))
}

/// Run `work`, which reads all rows of `tables` and of their partitions and children.
pub(crate) fn with_table_rows<T>(
    cx: &mut ExecContext,
    tables: &[Oid],
    work: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let snap = cx.se.env.snapshot();
    let mut all: Vec<Oid> = tables.iter().flat_map(|t| snap.inheritance_tree(*t)).chain(tables.iter().copied()).collect();
    all.sort_unstable();
    all.dedup();
    let prior = match all.is_empty() {
        true => None,
        false => cx.txn.begin_table_read(&all)?,
    };
    let result = work(cx);
    if let Some(prior) = prior {
        cx.txn.end_latest_read(prior);
    }
    result
}

fn run_followups_on_rows(
    cx: &mut ExecContext,
    follow_ups: &[FollowUp],
    rewrites: &[(Oid, ColumnRewrite)],
) -> Result<()> {
    // Several sub-commands of one ALTER TABLE each queue a rewrite, but `rewrites` already holds
    // every column change: rewrite each table once (tablecmds.c phase 3), or the USING expressions
    // would be applied again to already converted rows.
    let mut rewritten: Vec<Oid> = Vec::new();
    // Every new sequence starts before the first rewrite: the one rewrite of a table draws from the
    // sequences of all sub-commands (`ADD k serial, ADD l serial`).
    let creates = |f: &&FollowUp| matches!(f, FollowUp::CreateSequenceState { .. });
    for fu in follow_ups.iter().filter(creates) {
        with_executor(&mut *cx, |ex| run_one(ex, fu))?;
    }
    // PG `ATRewriteTables` passes over a relation without storage: a foreign child or partition is neither
    // rewritten nor scanned.
    let foreign = |f: &&FollowUp| {
        scanned_table(f).is_some_and(|t| cx.se.env.snapshot().relation(t).is_some_and(|r| r.kind == pgarbor_catalog::RelKind::ForeignTable))
    };
    let mut todo: Vec<&FollowUp> = follow_ups.iter().filter(|f| !creates(f) && !foreign(f)).collect();
    // PG builds the indexes of ALTER TABLE in phase 2 and reads a table it does not rewrite in phase 3, so a
    // duplicate is reported before a NULL or a failing CHECK; foreign keys come last.
    let rewrites_table = |table: &Oid| follow_ups.iter().any(|f| matches!(f, FollowUp::RewriteTable { table: t } if t == table));
    todo.sort_by_key(|f| match f {
        FollowUp::ValidateNotNull { table, .. } | FollowUp::ValidateCheck { table, .. } if !rewrites_table(table) => 1,
        FollowUp::ValidateForeignKey { .. } => 2,
        _ => 0,
    });
    // Track ValidateNotNull columns for non-rewritten tables so a non-partial BuildIndex pass can
    // fuse NULL detection while preserving phase-2 duplicate (23505) priority over phase-3 NULL (23502).
    let mut pending_not_null: HashMap<Oid, Vec<i16>> = HashMap::new();
    for fu in &todo {
        if let FollowUp::ValidateNotNull { table, attnum } = fu
            && !rewrites_table(table)
        {
            let cols = pending_not_null.entry(*table).or_default();
            if !cols.contains(attnum) {
                cols.push(*attnum);
            }
        }
    }
    let mut validated_not_null: HashMap<(Oid, i16), bool> = HashMap::new();
    for fu in todo {
        match fu {
            // These two take the `ExecContext` itself, so they run outside an `Executor`.
            FollowUp::PopulateMatView { relation } => {
                ctas::populate_matview(&mut *cx, *relation)?;
            }
            // PG `AT_REWRITE_ACCESS_METHOD`: the event fires, the rows stay where they are. A table that is
            // rewritten as well gets one event, with the reasons together.
            FollowUp::RewriteAccessMethod { table } => {
                if !follow_ups.iter().any(|f| matches!(f, FollowUp::RewriteTable { table: t } if t == table)) {
                    crate::event_trigger::table_rewrite(&mut *cx, *table, REWRITE_ACCESS_METHOD)?;
                }
            }
            FollowUp::RewriteTable { table } => {
                if rewritten.contains(table) {
                    continue;
                }
                rewritten.push(*table);
                let rw: Vec<ColumnRewrite> =
                    rewrites.iter().filter(|(t, _)| t == table).map(|(_, r)| r.clone()).collect();
                let mut reason = rewrite_reason(&rw);
                if follow_ups.iter().any(|f| matches!(f, FollowUp::RewriteAccessMethod { table: t } if t == table)) {
                    reason |= REWRITE_ACCESS_METHOD;
                }
                crate::event_trigger::table_rewrite(&mut *cx, *table, reason)?;
                let built = rewrite_table(&mut *cx, *table, &rw)?;
                forget_missing_values(&mut *cx, *table)?;
                crate::utility::rewritten(&mut *cx, *table)?;
                sizes::record_rewrite(&mut *cx, *table, &built)?;
            }
            FollowUp::BuildIndex { index, table } => {
                let wanted_nn: Vec<i16> = pending_not_null
                    .get(table)
                    .map(|cols| {
                        cols.iter()
                            .copied()
                            .filter(|a| !validated_not_null.contains_key(&(*table, *a)))
                            .collect()
                    })
                    .unwrap_or_default();
                let (built, fused_nulls, precomputed_heap) =
                    with_executor(&mut *cx, |ex| build_one_detailed(ex, *table, *index, &wanted_nn))?;
                for (attnum, saw_null) in fused_nulls {
                    validated_not_null.insert((*table, attnum), !saw_null);
                }
                // A rewrite gives the indexes this statement adds new storage as well.
                // So does ALTER COLUMN TYPE to an index whose order it changes.
                let rewrite = |f: &FollowUp| match f {
                    FollowUp::RewriteTable { table: t } => t == table,
                    FollowUp::DropRelationData { relation } => relation == index,
                    _ => false,
                };
                let origin = if follow_ups.iter().any(rewrite) { Origin::Rebuilt } else { Origin::Created };
                sizes::record_builds_counted(&mut *cx, *table, &[built], origin, precomputed_heap)?;
            }
            FollowUp::ValidateNotNull { table, attnum } => {
                let known = if !rewrites_table(table) {
                    validated_not_null.get(&(*table, *attnum)).copied()
                } else {
                    None
                };
                with_executor(&mut *cx, |ex| validate_not_null(ex, *table, *attnum, known))?;
            }
            other => with_executor(&mut *cx, |ex| run_one(ex, other))?,
        }
    }
    Ok(())
}

/// Every row of the rewritten `table` has a value of its own in each column (PG `RelationClearMissing`).
/// Also drops the TOAST table when no live column still requires one (PG `make_new_heap`).
fn forget_missing_values(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let rel = cx.se.env.snapshot().relation(table).ok_or_else(|| error::relation_vanished(table))?;
    let clear_missing = rel.columns.iter().any(|c| c.missing_value.is_some());
    let has_toast = rel.toast.is_some();
    if !clear_missing && !has_toast {
        return Ok(());
    }
    crate::ddl_driver::run_ddl(cx, |ddl| {
        if clear_missing {
            ddl.update_relation(table, |r| {
                r.columns.iter_mut().for_each(|c| c.missing_value = None);
                Ok(())
            })?;
        }
        if has_toast {
            ddl.drop_unneeded_toast(table)?;
        }
        Ok(())
    })
    .map(|_| ())
}

/// The table whose rows the follow-up reads.
fn scanned_table(follow_up: &FollowUp) -> Option<Oid> {
    match follow_up {
        FollowUp::RewriteTable { table }
        | FollowUp::BuildIndex { table, .. }
        | FollowUp::ValidateNotNull { table, .. }
        | FollowUp::ValidateCheck { table, .. }
        | FollowUp::ValidateForeignKey { table, .. }
        | FollowUp::CheckPartitionRemoval { table, .. }
        | FollowUp::ValidatePartitionRows { table, .. }
        | FollowUp::ConformComposite { table, .. }
        | FollowUp::RebuildIndexes { table } => Some(*table),
        _ => None,
    }
}

/// Rewrite all rows of `table` (module docs, "rewrite_table") and rebuild its indexes.
fn rewrite_table(cx: &mut ExecContext, table: Oid, rewrites: &[ColumnRewrite]) -> Result<Vec<BuiltIndex>> {
    with_executor(cx, |ex| rewrite_table_in(ex, table, rewrites))
}

/// Run `f` inside an `Executor` over a throw-away `Runtime`.
fn with_executor<T>(cx: &mut ExecContext, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    f(&mut ex)
}

type BuildOneResult = (BuiltIndex, Vec<(i16, bool)>, Option<Option<HeapCount>>);

fn build_one_detailed(
    ex: &mut Executor,
    table: Oid,
    index: Oid,
    track_null_attnums: &[i16],
) -> Result<BuildOneResult> {
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    let idx = td
        .index(index)
        .ok_or_else(|| PgError::internal(format!("index {index} of relation {table} is not a maintained index")))?;
    let wants_hc = sizes::heap_count_wanted(ex.cx, table);
    let prefix = index_key::index_prefix(idx.oid);
    let upper = prefix_upper_bound(&prefix);
    let upper_bound = match &upper {
        Some(u) => Bound::Excluded(u.as_slice()),
        None => Bound::Unbounded,
    };
    let can_detail = !index_method::handles(idx)
        && kv_scan_vec(&*ex.txn(), Bound::Included(&prefix[..]), upper_bound, 1)?.is_empty();
    if !can_detail {
        let built = index_maint::build_index(ex, &td, idx)?;
        let precomputed = if wants_hc { None } else { Some(None) };
        return Ok((built, Vec::new(), precomputed));
    }
    let heap_spec = if wants_hc { sizes::heap_count_raw_spec(ex.cx, table, &td)? } else { None };
    let env = &ex.cx.se.env;
    let owner = env.snapshot().relation(td.oid).map_or_else(|| env.current_user(), |r| r.owner);
    let rt = &mut *ex.rt;
    let cx = &mut *ex.cx;
    ctas::with_restricted_search_path(cx, owner, true, |cx| {
        let mut ex = Executor::new(rt, cx);
        if !idx.exclusion.is_empty() {
            crate::exclusion::check_all(&mut ex, &td, idx)?;
        }
        let detailed = index_build::build_sorted_btree_index_detailed(
            &mut ex,
            &td,
            idx,
            true,
            true,
            heap_spec,
            track_null_attnums,
        )?;
        let dedup_pages = crate::relsize::dedup_build_pages(&mut ex, idx, detailed.stats.avg_key_width)?;
        let built = BuiltIndex {
            index: idx.oid,
            method: idx.method,
            entries: detailed.stats.entries,
            key_size: detailed.stats.avg_key_width,
            dedup_pages,
        };
        let precomputed_heap = if !wants_hc {
            Some(None)
        } else if let Some((pages, tuples)) = detailed.heap_count {
            Some(sizes::heap_count_finish(ex.cx, table, pages, tuples, 0)?)
        } else {
            None
        };
        Ok((built, detailed.fused_nulls, precomputed_heap))
    })
}

fn validate_not_null(ex: &mut Executor, table: Oid, attnum: i16, known_ok: Option<bool>) -> Result<()> {
    if known_ok == Some(true) {
        return Ok(());
    }
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    let col = td.col(attnum).ok_or_else(|| {
        PgError::internal(format!("attnum {attnum} of relation {table} does not exist"))
    })?;
    if known_ok == Some(false) {
        return Err(error::column_contains_nulls(&td.schema, &td.name, &col.name));
    }
    let slot = slot_index(attnum)?;
    // A VIRTUAL generated column stores no value: its NULL-ness is that of its expression.
    let virtual_expr = if col.generated == Some(pgarbor_catalog::model::GeneratedKind::Virtual) {
        let expr = td.virtual_not_null.iter().find(|(s, _)| *s == slot).map(|(_, e)| e);
        Some(expr.ok_or_else(|| {
            PgError::internal(format!("virtual column {attnum} of relation {table} has no generation expression"))
        })?)
    } else {
        None
    };
    if virtual_expr.is_none()
        && td.renamed_labels.is_none()
        && let Some(saw_null) = index_build::validate_not_null_raw(ex, &td, attnum)?
    {
        return if saw_null {
            Err(error::column_contains_nulls(&td.schema, &td.name, &col.name))
        } else {
            Ok(())
        };
    }
    let needed = if virtual_expr.is_none() {
        let mut mask = vec![false; td.ncols()];
        if let Some(flag) = mask.get_mut(slot) {
            *flag = true;
        }
        Some(mask)
    } else {
        None
    };
    let mut cursor = HeapCursor::new(table);
    let mut counter: u32 = 0;
    while let Some((_rowid, row)) = cursor.next(ex, &td, needed.as_deref())? {
        ex.tick(&mut counter)?;
        let is_null = match virtual_expr {
            Some(expr) => eval::eval(ex, expr, &row)?.is_null(),
            None => match row.get(slot) {
                Some(d) => d.is_null(),
                None => true,
            },
        };
        if is_null {
            return Err(error::column_contains_nulls(&td.schema, &td.name, &col.name));
        }
    }
    Ok(())
}

/// Execute one follow-up that needs only the executor and records nothing in the catalog.
fn run_one(ex: &mut Executor, fu: &FollowUp) -> Result<()> {
    match fu {
        FollowUp::ValidateNotNull { table, attnum } => {
            validate_not_null(ex, *table, *attnum, None)?;
        }
        FollowUp::ValidateCheck { table, constraint } => {
            let td = tabledesc::build_table_desc(ex.se(), *table)?;
            let check = td.checks.iter().find(|c| c.oid == *constraint).ok_or_else(|| {
                PgError::internal(format!("check constraint {constraint} of relation {table} is not enforced"))
            })?;
            let mut cursor = HeapCursor::new(*table);
            let mut counter: u32 = 0;
            while let Some((_rowid, row)) = cursor.next(ex, &td, None)? {
                ex.tick(&mut counter)?;
                if eval::eval_bool3(ex, &check.expr, &row)? == Some(false) {
                    return Err(error::check_violated_by_existing(&td.schema, &td.name, &check.name));
                }
            }
        }
        FollowUp::ValidateForeignKey { table, constraint } => {
            fk::validate_foreign_key(ex, *table, *constraint)?;
        }
        FollowUp::CheckPartitionRemoval { table, constraint, departed, partition, name, referencing } => {
            fk::check_partition_removal(ex, *table, *constraint, *departed)
                .map_err(|e| fk::partition_removal_error(e, partition, name, referencing))?;
        }
        FollowUp::DropRelationData { relation } => {
            rowstore::delete_relation_data(ex, *relation)?;
            crate::vector_index::invalidate_node_cache(*relation);
        }
        FollowUp::DropStats { function, oid } => {
            let (_, subxact) = ex.txn().writer_id();
            if let Some(stats) = ex.txn().stats() {
                stats.dropped(subxact, *function, *oid);
                // Its counts in this transaction read zero until the drop is rolled back (PG `pgstat_drop_relation`).
                if !*function {
                    stats.truncated(subxact, *oid);
                }
            }
        }
        FollowUp::CreateSequenceState { sequence } => {
            let params = sequence_params(ex.se(), *sequence)?;
            ex.txn().seq_create(*sequence, &params)?;
        }
        FollowUp::DropSequenceState { sequence } => {
            ex.txn().seq_drop(*sequence)?;
        }
        FollowUp::RestartSequence { sequence, value } => {
            ex.txn().seq_restart(*sequence, *value)?;
        }
        FollowUp::Refuse(error) => return Err(error.as_ref().clone()),
        FollowUp::ValidatePartitionRows { table, default_update, attaching } => {
            validate_partition_rows(ex, *table, *default_update, *attaching)?;
        }
        FollowUp::RebuildIndexes { table } => {
            let td = crate::tabledesc::table_desc(&*ex.cx, *table)?;
            index_maint::rebuild_unchecked(ex, &td)?;
            for idx in &td.indexes {
                crate::vector_index::invalidate_node_cache(idx.oid);
            }
        }
        FollowUp::ConformComposite { table, attnum, type_oid, old_dropped, new_dropped } => {
            conform_composite(ex, *table, *attnum, &CompositeShape { type_oid: *type_oid, old_dropped, new_dropped })?;
        }
        FollowUp::PopulateMatView { .. }
        | FollowUp::RewriteTable { .. }
        | FollowUp::RewriteAccessMethod { .. }
        | FollowUp::BuildIndex { .. } => {
            return Err(PgError::internal("follow-up must run outside an executor"));
        }
    }
    Ok(())
}

/// One rewrite action with its expression already bound.
enum RewriteStep {
    Using { attnum: i16, expr: BoundExpr },
    /// `None` = the column has no default in the new catalog: NULL.
    Default { attnum: i16, expr: Option<BoundExpr> },
    Generated { attnum: i16, expr: BoundExpr },
}

fn rewrite_table_in(ex: &mut Executor, table: Oid, rewrites: &[ColumnRewrite]) -> Result<Vec<BuiltIndex>> {
    // Bind every default / generation expression of the NEW catalog once.
    let mut steps: Vec<RewriteStep> = Vec::with_capacity(rewrites.len());
    let mut old_rows: Option<&TableDesc> = None;
    for rw in rewrites {
        match rw {
            ColumnRewrite::OldRows(td) => old_rows = Some(td),
            ColumnRewrite::Using { attnum, expr } => {
                // The USING expression is bound over the table (rt_index 1): make it executable over the old row.
                let expr = tabledesc::columns_to_input_refs(expr.clone())?;
                steps.push(RewriteStep::Using { attnum: *attnum, expr });
            }
            ColumnRewrite::FromDefault { attnum } => {
                let expr = column_expr(ex.se(), table, *attnum)?;
                steps.push(RewriteStep::Default { attnum: *attnum, expr });
            }
            ColumnRewrite::Generated { attnum } => {
                let expr = column_expr(ex.se(), table, *attnum)?.ok_or_else(|| {
                    PgError::internal(format!("generated column {attnum} of relation {table} has no expression"))
                })?;
                steps.push(RewriteStep::Generated { attnum: *attnum, expr });
            }
        }
    }

    // The new indexes are complete, also in place of one that a concurrent build left invalid (PG
    // `reindex_index`).
    let invalid: Vec<Oid> = ex.se().env.snapshot().indexes_of(table).iter().filter(|i| !i.valid).map(|i| i.oid).collect();
    if !invalid.is_empty() {
        crate::ddl_driver::run_ddl(ex.cx, |ddl| invalid.iter().try_for_each(|index| ddl.set_index_valid(*index, true)))?;
    }
    let mut td = tabledesc::build_table_desc(ex.se(), table)?;
    // A rewrite does not validate a NOT VALID not-null constraint: old NULLs stay (PG `ATRewriteTable`).
    let unvalidated: Vec<i16> = ex
        .se()
        .env
        .snapshot()
        .constraints_of(table)
        .iter()
        .filter(|c| c.kind == pgarbor_catalog::ConstraintKind::NotNull && !c.validated)
        .filter_map(|c| c.columns.first().copied())
        .collect();
    for attnum in unvalidated {
        if let Some(c) = td.cols.get_mut(slot_index(attnum)?) {
            c.not_null = false;
        }
    }
    // Preserve the constraint evaluation order used by the executor.
    td.checks.sort_by(|a, b| a.name.cmp(&b.name));
    rowstore::renumber_rows(ex, table, Some(old_rows.unwrap_or(&td)))?;
    let mut cursor = HeapCursor::new(table);
    let mut counter: u32 = 0;
    while let Some((rowid, version, old)) = cursor.next_version(ex, old_rows.unwrap_or(&td), None)? {
        ex.tick(&mut counter)?;
        let mut new_row: Vec<Datum> = td.complete_row(old.clone());
        for step in &steps {
            match step {
                RewriteStep::Using { attnum, expr } => {
                    let v = eval::eval(ex, expr, &old)?;
                    set_slot(&mut new_row, *attnum, v)?;
                }
                RewriteStep::Default { attnum, expr } => {
                    let v = match expr {
                        Some(e) => eval::eval(ex, e, &old)?,
                        None => Datum::Null,
                    };
                    set_slot(&mut new_row, *attnum, v)?;
                }
                RewriteStep::Generated { .. } => {}
            }
        }
        // Generated columns see the rewritten row (computed after all other slots).
        for step in &steps {
            if let RewriteStep::Generated { attnum, expr } = step {
                let v = eval::eval(ex, expr, &new_row)?;
                set_slot(&mut new_row, *attnum, v)?;
            }
        }
        constraints::check_not_null_on_rewrite(ex, &td, &new_row)?;
        // PostgreSQL tablecmds.c (ATRewriteTable) reports CHECK failures on existing rows.
        for check in &td.checks {
            if eval::eval_bool3(ex, &check.expr, &new_row)? == Some(false) {
                return Err(error::check_violated_by_existing(&td.schema, &td.name, &check.name));
            }
        }
        rowstore::rewrite_row(ex, &td, rowid, &version, &new_row)?;
    }
    // The new rows have other sizes: lay them out again.
    rowstore::renumber_rows(ex, table, None)?;

    for relid in std::iter::once(table).chain(td.indexes.iter().chain(&td.unfinished).map(|i| i.oid)) {
        ex.txn().note_storage_change(relid, StorageChange::Emptied);
    }
    index_maint::rebuild_all(ex, &td)
}

/// The change of one composite type's attribute list.
struct CompositeShape<'a> {
    type_oid: Oid,
    old_dropped: &'a [bool],
    new_dropped: &'a [bool],
}

impl CompositeShape<'_> {
    /// Move `fields` to the new attribute positions, NULL in dropped and added ones.
    fn apply(&self, mut fields: Vec<Datum>) -> Vec<Datum> {
        let live = self.old_dropped.iter().filter(|d| !**d).count();
        // A value built at run time may carry the live attributes only.
        if fields.len() == live && live < self.old_dropped.len() {
            let mut values = fields.into_iter();
            fields = self
                .old_dropped
                .iter()
                .map(|dropped| if *dropped { Datum::Null } else { values.next().unwrap_or(Datum::Null) })
                .collect();
        }
        fields.resize(self.new_dropped.len(), Datum::Null);
        for (value, dropped) in fields.iter_mut().zip(self.new_dropped) {
            if *dropped {
                *value = Datum::Null;
            }
        }
        fields
    }

    /// Reshape every value of the composite inside `value`, which has type `ty`, that has no stamp to tell
    /// which attributes it holds (it was written before attribute versions). Whether there was one.
    fn walk(&self, env: &dyn TypeEnv, value: &mut Datum, ty: Oid) -> Result<bool> {
        let mut changed = false;
        let ty = base_type(env, ty);
        match value {
            Datum::Record(fields) => {
                if ty == self.type_oid && fields.stamp().is_none() {
                    *fields = record_version::stamped(env, ty, self.apply(std::mem::take(fields).into_fields()));
                    changed = true;
                }
                if let Some(defs) = env.composite_fields(ty) {
                    for (field, def) in fields.fields_mut().iter_mut().zip(defs.iter()) {
                        if !def.dropped {
                            changed |= self.walk(env, field, def.type_id.oid)?;
                        }
                    }
                }
            }
            Datum::Array(array) => {
                let elem = array.elem;
                for item in &mut array.items {
                    changed |= self.walk(env, item, elem)?;
                }
            }
            Datum::Range(range) => changed = self.walk_range(env, range)?,
            Datum::Multirange(multirange) => {
                for range in &mut multirange.ranges {
                    changed |= self.walk_range(env, range)?;
                }
            }
            _ => {}
        }
        Ok(changed)
    }

    fn walk_range(&self, env: &dyn TypeEnv, range: &mut Range) -> Result<bool> {
        let mut changed = false;
        let Some(subtype) = range_subtype_of(env, range.type_oid) else {
            return Err(PgError::internal(format!("cache lookup failed for range type {}", range.type_oid)));
        };
        if let Some((lower, upper)) = &mut range.bounds {
            for bound in [lower, upper] {
                if let Some(value) = &mut bound.value {
                    changed |= self.walk(env, value, subtype)?;
                }
            }
        }
        Ok(changed)
    }
}

/// Write the rows of `table` again whose column `attnum` holds values without a stamp, reshaped and with
/// one, then rebuild its indexes.
fn conform_composite(ex: &mut Executor, table: Oid, attnum: i16, shape: &CompositeShape) -> Result<()> {
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    let slot = slot_index(attnum)?;
    let Some(column) = td.col(attnum) else {
        return Err(PgError::internal(format!("attnum {attnum} of relation {table} does not exist")));
    };
    let column_type = column.ty.oid;
    let mut cursor = HeapCursor::new(table);
    let mut counter: u32 = 0;
    let dropped = shape.new_dropped.contains(&true);
    while let Some((rowid, version, mut row)) = if dropped { cursor.next_version(ex, &td, None)? } else { None } {
        ex.tick(&mut counter)?;
        let Some(value) = row.get_mut(slot) else {
            return Err(PgError::internal("row is shorter than its table"));
        };
        if shape.walk(&ex.se().env, value, column_type)? {
            rowstore::store_version(ex, &td, rowid, &version, &row)?;
        }
    }
    index_maint::rebuild_unchecked(ex, &td)?;
    for idx in &td.indexes {
        crate::vector_index::invalidate_node_cache(idx.oid);
    }
    Ok(())
}

/// Parameters of a sequence from the snapshot of the session environment.
fn sequence_params(se: &SessionEnv, oid: Oid) -> Result<SequenceParams> {
    let seq = se.env.snapshot().sequence(oid).ok_or_else(|| error::relation_vanished(oid))?;
    Ok(SequenceParams {
        name: seq.name.clone(),
        increment: seq.increment,
        min_value: seq.min,
        max_value: seq.max,
        start: seq.start,
        cache: seq.cache,
        cycle: seq.cycle,
    })
}

/// Bound expression of the default (or generation expression) of column `attnum` of `rel` in the
/// session's catalog, executable over a table row. `None` when the column has no default.
fn type_default(se: &SessionEnv, ty: Oid) -> Option<StoredExpr> {
    let null = || StoredExpr { sql: "NULL".to_string(), ..StoredExpr::default() };
    let is_domain = se.env.type_info(ty).is_some_and(|t| t.is_domain());
    type_default_of(se.env.snapshot(), ty).or_else(|| is_domain.then(null))
}

fn column_expr(se: &SessionEnv, rel: Oid, attnum: i16) -> Result<Option<BoundExpr>> {
    let snap = se.env.snapshot();
    let relation = snap.relation(rel).ok_or_else(|| error::relation_vanished(rel))?;
    let column = relation.columns.iter().find(|c| c.attnum == attnum);
    let stored = match column.and_then(|c| c.default.as_ref()) {
        Some(d) => d.expr.clone(),
        None => match column.and_then(|c| c.identity) {
            // PG `build_column_default`: an identity column's per-row value is `nextval` of its sequence,
            // which pg_attrdef never stores. Written as schema-qualified regclass text, like the catalog does.
            Some(identity) => {
                let seq = snap.sequence(identity.sequence).ok_or_else(|| error::relation_vanished(identity.sequence))?;
                let schema = snap.namespace(seq.namespace).ok_or_else(|| error::relation_vanished(seq.namespace))?;
                let qualified = format!("{}.{}", pgarbor_types::text::format::quote_identifier(&schema.name)?, pgarbor_types::text::format::quote_identifier(&seq.name)?);
                StoredExpr { sql: format!("nextval('{}'::regclass)", qualified.replace('\'', "''")), ..StoredExpr::default() }
            }
            // The type's own default, or NULL, which a domain may refuse.
            None => match column.and_then(|c| type_default(se, c.type_id.oid)) {
                Some(default) => default,
                None => return Ok(None),
            },
        },
    };
    let (name, ty) = relation
        .columns
        .iter()
        .find(|c| c.attnum == attnum)
        .map(|c| (c.name.clone(), c.type_id))
        .ok_or_else(|| PgError::internal(format!("attnum {attnum} of relation {rel} does not exist")))?;
    let bound = tabledesc::bind_column_default_text(se, &stored, rel, &name, ty)?;
    Ok(Some(tabledesc::columns_to_input_refs(bound)?))
}

/// 0-based slot of a 1-based attnum.
fn slot_index(attnum: i16) -> Result<usize> {
    if attnum < 1 {
        return Err(PgError::internal(format!("invalid attribute number {attnum}")));
    }
    Ok(attnum as usize - 1)
}

/// Store `value` into the slot of `attnum` (1-based).
fn set_slot(row: &mut [Datum], attnum: i16, value: Datum) -> Result<()> {
    let slot = slot_index(attnum)?;
    match row.get_mut(slot) {
        Some(target) => {
            *target = value;
            Ok(())
        }
        None => Err(PgError::internal(format!("rewrite target attnum {attnum} out of range"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices};
    use crate::ddl_table::{exec_alter_table, exec_create_table};
    use crate::memtxn::MemTxn;
    use crate::txn::ExecTxn;
    use pgarbor_catalog::ddl::spec::{
        ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, GeneratedSpec, SELF_REL,
    };
    use pgarbor_catalog::model::relation::{GeneratedKind, Persistence};
    use pgarbor_catalog::model::ObjectAddress;
    use pgarbor_catalog::{RelKind, StoredExpr};
    use pgarbor_types::TypeId;
    use pgarbor_common::SqlState;
    use pgarbor_sql::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable};
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    fn seq_params(name: &str) -> SequenceParams {
        SequenceParams { name: name.to_string(), increment: 1, min_value: 1, max_value: i64::MAX, start: 1, cache: 1, cycle: false }
    }

    #[test]
    fn restart_then_drop_sequence_state() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(7u128);
        let mut txn = MemTxn::new();
        txn.seq_create(20000, &seq_params("s"))?;
        {
            let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
            let mut cx = ExecContext::new(&mut txn, se);
            run_followups(&mut cx, &[FollowUp::RestartSequence { sequence: 20000, value: 5 }], None, &[])?;
        }
        assert_eq!(txn.seq_state(20000)?.last_value, 5);
        {
            let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
            let mut cx = ExecContext::new(&mut txn, se);
            run_followups(&mut cx, &[FollowUp::DropSequenceState { sequence: 20000 }], None, &[])?;
        }
        assert!(txn.seq_state(20000).is_err());
        Ok(())
    }

    #[test]
    fn create_sequence_state_for_unknown_sequence_is_vanished() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(7u128);
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let err = match run_followups(&mut cx, &[FollowUp::CreateSequenceState { sequence: 999_999 }], None, &[]) {
            Ok(()) => return Err(PgError::internal("expected a cache lookup failure")),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate.code(), "XX000");
        assert!(err.message.contains("cache lookup failed for relation 999999"));
        Ok(())
    }

    #[test]
    fn generated_rewrite_reports_check_violation_on_existing_row() -> Result<()> {
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let namespace = env.creation_namespace()?;
        let owner = env.current_user();
        let rng = Cell::new(7u128);
        let mut txn = MemTxn::new();
        txn.kv = kv;
        let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let mut generated = ColumnSpec::new("b", TypeId::INT4);
        generated.generated = Some(GeneratedSpec {
            kind: GeneratedKind::Stored,
            expr: StoredExpr::new("a * 2").with_deps(vec![ObjectAddress::column(SELF_REL, 1)]),
        });
        let mut check = ConstraintSpec::new(ConstraintSpecKind::Check {
            expr: StoredExpr::new("b < 50").with_deps(vec![ObjectAddress::column(SELF_REL, 2)]),
            columns: vec!["b".into()],
            no_inherit: false,
        });
        check.name = Some("b_range".into());
        exec_create_table(&mut cx, &CreateTableSpec {
            namespace,
            name: "generated_test".into(),
            owner,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4), generated],
            constraints: vec![check],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        let table = cx.se.env.snapshot().class_in_namespace(namespace, "generated_test")
            .ok_or_else(|| PgError::internal("test table missing"))?.oid();
        let old_row = [Datum::Int4(10), Datum::Int4(20)];
        with_executor(&mut cx, |ex| {
            let td = tabledesc::build_table_desc(ex.se(), table)?;
            rowstore::write_row(ex, &td, 1, &old_row)
        })?;

        let alter = |sql: &str| BoundAlterTable {
            relation: table,
            keyword: AlterRelKeyword::Table,
            only: false,
            commands: vec![AlterTableCmd::SetExpression {
                column: "b".into(),
                expr: StoredExpr::new(sql).with_deps(vec![ObjectAddress::column(table, 1)]),
            }],
        };
        let err = exec_alter_table(&mut cx, &alter("a * 100")).expect_err("rewrite must reject the new value");
        assert_eq!(err.sqlstate, SqlState::CHECK_VIOLATION);
        assert_eq!(err.message, "check constraint \"b_range\" of relation \"generated_test\" is violated by some row");
        assert_eq!(err.constraint.as_deref(), Some("b_range"));
        assert_eq!(err.detail, None);
        assert_eq!(err.position, None);
        with_executor(&mut cx, |ex| {
            let td = tabledesc::build_table_desc(ex.se(), table)?;
            assert_eq!(rowstore::get_row(ex, &td, 1)?, Some(old_row.to_vec()));
            Ok(())
        })?;

        exec_alter_table(&mut cx, &alter("a * 3"))?;
        with_executor(&mut cx, |ex| {
            let td = tabledesc::build_table_desc(ex.se(), table)?;
            assert_eq!(rowstore::get_row(ex, &td, 1)?, Some(vec![Datum::Int4(10), Datum::Int4(30)]));
            Ok(())
        })
    }

    #[test]
    fn slot_index_is_one_based() -> Result<()> {
        assert_eq!(slot_index(1)?, 0);
        assert_eq!(slot_index(3)?, 2);
        assert!(slot_index(0).is_err());
        assert!(slot_index(-1).is_err());
        Ok(())
    }

    #[test]
    fn set_slot_writes_by_attnum_and_rejects_out_of_range() -> Result<()> {
        let mut row = vec![Datum::Null, Datum::Null];
        set_slot(&mut row, 2, Datum::Int4(7))?;
        assert_eq!(row[1], Datum::Int4(7));
        assert_eq!(row[0], Datum::Null);
        assert!(set_slot(&mut row, 3, Datum::Int4(1)).is_err());
        assert!(set_slot(&mut row, 0, Datum::Int4(1)).is_err());
        Ok(())
    }
}

/// `FollowUp::ValidatePartitionRows`: every row stored under `table` (itself or, when partitioned,
/// its leaves) must satisfy `table`'s partition constraint as the catalog now describes it.
fn validate_partition_rows(ex: &mut Executor, table: Oid, default_update: bool, attaching: bool) -> Result<()> {
    let snap = ex.se().env.snapshot().clone();
    let ttd = tabledesc::table_desc(&*ex.cx, table)?;
    for member in snap.inheritance_tree(table) {
        let Some(rel) = snap.relation(member) else { continue };
        if !rel.kind.has_storage() {
            continue;
        }
        let mtd = tabledesc::table_desc(&*ex.cx, member)?;
        let mut cursor = HeapCursor::new(member);
        let mut counter: u32 = 0;
        while let Some((_rowid, row)) = cursor.next(ex, &mtd, None)? {
            ex.tick(&mut counter)?;
            let row = crate::partition::convert_row(&mtd, &ttd, &row);
            if !crate::partition::check_partition_constraint(ex, &ttd, &row)? {
                let named = if attaching { &mtd } else { &ttd };
                let msg = if default_update {
                    format!("updated partition constraint for default partition \"{}\" would be violated by some row", named.name)
                } else {
                    format!("partition constraint of relation \"{}\" is violated by some row", named.name)
                };
                return Err(PgError::new(pgarbor_common::SqlState::CHECK_VIOLATION, msg).with_table(&named.schema, &named.name));
            }
        }
    }
    Ok(())
}
