//! INSERT row processing (lease EXE-27, north-star). PG: `nodeModifyTable.c` (`ExecInsert`),
//! `execMain.c` (`ExecConstraints`), `execIndexing.c`. Spec: plan.rs `InsertSpec`.
//!
//! ## `assemble_row` (INSERT only)
//! The input row has ONE value per `spec.columns` entry (already assignment-coerced). Build the full
//! row of `td.ncols()` slots: place the supplied values at `attnum - 1`; for every `(attnum, expr)`
//! of `spec.defaults` evaluate `expr` (over the empty row; `nextval` etc. run once per row, in
//! attnum order) into its slot (this also covers columns replaced by `OVERRIDING USER VALUE`); remaining
//! live slots stay NULL; dropped slots NULL; then for `(attnum, expr)` of `spec.generated` (stored
//! generated columns, attnum order) evaluate `expr` over the full row so far and store the result;
//! VIRTUAL generated columns stay NULL in storage. A `SetToDefault{attnum}` that survived in the
//! input row values is replaced by the evaluated default of that column (`spec.defaults`).
//!
//! ## `insert_row` (shared by INSERT, COPY, CTAS, matview refresh, FK actions)
//! [`check_new_row`] (row security, NOT NULL, CHECK, partition bound) -> [`store_new_row`]:
//! `rowstore::insert_heap` (new rowid) -> `index_maint::insert_entries` (unique checks; 23505) ->
//! `after::queue_row_events` -> view check options. Returns the rowid. If
//! any step fails the statement aborts; partially written pieces are discarded with the transaction.
//! `ex.cx.stmt.rows_modified += 1`.
//!
//! ## `insert_input_row` (INSERT driver)
//! `assemble_row`; if `spec.on_conflict` is `Some` delegate to `dml_conflict::insert_or_resolve`
//! (which calls `insert_row` when there is no conflict); else `insert_row`. Returns
//! `Some(InsertedRow)` for rows that were inserted or updated, `None` for rows skipped by DO NOTHING.
//! A plain failing row is an `Err` (the statement fails).
use pgarbor_catalog::model::{acl_mode, Persistence, RelKind, TriggerEvent};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::plan::{ConflictPlanAction, ConflictSpec, InsertSpec};
use pgarbor_sql::ir::{BoundExpr, ExprKind, WcoKind};
use pgarbor_types::{oids, Datum, TypeId};

use crate::after;
use crate::constraints;
use crate::dml_conflict::{self, ConflictOutcome, ConflictState};
use crate::eval;
use crate::index_key;
use crate::index_maint;
use crate::perm;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

#[path = "dml_insert_bulk.rs"]
mod bulk;
#[path = "dml_insert_encode.rs"]
mod encode;
#[path = "dml_insert_index.rs"]
mod index;
#[cfg(test)]
#[path = "dml_insert_tests.rs"]
mod tests;

pub(crate) use bulk::insert_rows_bulk;
pub(crate) use index::can_bulk_insert;

/// A row that was inserted (or updated by ON CONFLICT DO UPDATE).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct InsertedRow {
    /// Relation that stored the row (the leaf partition for a routed insert; amendment pgarbor-exec-11).
    pub table: pgarbor_common::Oid,
    pub rowid: u64,
    /// The row `ON CONFLICT DO UPDATE` changed; `None` for an inserted row.
    pub old: Option<Vec<Datum>>,
    /// Full stored image (`ncols` slots): the RETURNING input.
    pub row: Vec<Datum>,
}

/// Slot index (attnum - 1) of an attnum that must exist in `td`.
fn slot_index(td: &TableDesc, attnum: i16) -> Result<usize> {
    if td.col(attnum).is_none() {
        return Err(PgError::internal(format!(
            "INSERT attnum {attnum} is outside relation \"{}\"",
            td.name
        )));
    }
    Ok(attnum as usize - 1)
}

/// Evaluate a `nextval('seq'::regclass)` default (with optional integer cast) without traversing
/// the full `eval` -> `eval_cast` -> `eval_func_call` -> `session_fns::call` dispatch chain.
/// Returns `Ok(None)` when the sequence is absent so the caller falls back to `eval::eval` for
/// the exact PostgreSQL error message.
fn eval_nextval_default(
    ex: &mut Executor,
    seq_oid: Oid,
    identity: bool,
    target_ty: TypeId,
) -> Result<Option<Datum>> {
    crate::temp::check_not_other_temp(&ex.se().env, seq_oid, "access")?;
    let (params, is_temp) = {
        let snap = ex.se().env.snapshot();
        let Some(seq) = snap.sequence(seq_oid) else {
            return Ok(None);
        };
        let params = pgarbor_core::SequenceParams {
            name: seq.name.clone(),
            increment: seq.increment,
            min_value: seq.min,
            max_value: seq.max,
            start: seq.start,
            cache: seq.cache,
            cycle: seq.cycle,
        };
        (params, seq.persistence == Persistence::Temp)
    };
    if !identity {
        perm::require_sequence_privilege(ex.se(), seq_oid, acl_mode::USAGE | acl_mode::UPDATE)?;
    }
    let prev_temp = ex.txn().set_temp_writes(is_temp);
    let res = ex.txn().seq_nextval(seq_oid, &params);
    ex.txn().set_temp_writes(prev_temp);
    let v = res?;
    crate::session_fns::record_seq_io(ex, seq_oid);
    let datum = match target_ty.oid {
        oids::INT8 => Datum::Int8(v),
        oids::INT4 => i32::try_from(v)
            .map(Datum::Int4)
            .map_err(|_| PgError::new(pgarbor_common::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))?,
        oids::INT2 => i16::try_from(v)
            .map(Datum::Int2)
            .map_err(|_| PgError::new(pgarbor_common::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "smallint out of range"))?,
        _ => return Ok(None),
    };
    Ok(Some(datum))
}

/// Build the full `ncols` row of an INSERT (module docs, "assemble_row").
pub fn assemble_row(ex: &mut Executor, td: &TableDesc, spec: &InsertSpec, input: &[Datum]) -> Result<Vec<Datum>> {
    if input.len() != spec.columns.len() {
        return Err(PgError::internal(format!(
            "INSERT row has {} values for {} target columns",
            input.len(),
            spec.columns.len()
        )));
    }
    let mut row: Vec<Datum> = vec![Datum::Null; td.ncols()];
    for (attnum, value) in spec.columns.iter().zip(input.iter()) {
        let slot = slot_index(td, *attnum)?;
        row[slot] = value.clone();
    }
    // Defaults are evaluated over no input row; they overwrite supplied values for OVERRIDING USER
    // VALUE columns. Deferred domain checks of supplied values run between them, in attnum order.
    // Evaluate DEFAULT and CHECK expressions under active masking so embedded query/XML functions
    // cannot leak unmasked data.
    if spec.supplied_checks.is_empty() {
        for (attnum, expr) in spec.defaults.iter() {
            let slot = slot_index(td, *attnum)?;
            let value = if let Some((seq_oid, identity, target_ty)) = match_nextval_default(expr) {
                match eval_nextval_default(ex, seq_oid, identity, target_ty)? {
                    Some(v) => v,
                    None => eval::eval(ex, expr, &[])?,
                }
            } else {
                eval::eval(ex, expr, &[])?
            };
            row[slot] = value;
        }
    } else {
        let mut checks = spec.supplied_checks.iter().peekable();
        for (attnum, expr) in spec.defaults.iter() {
            while let Some((checked, check)) = checks.next_if(|(c, _)| c < attnum) {
                let slot = slot_index(td, *checked)?;
                row[slot] = eval::eval(ex, check, &row)?;
            }
            let slot = slot_index(td, *attnum)?;
            let value = if let Some((seq_oid, identity, target_ty)) = match_nextval_default(expr) {
                match eval_nextval_default(ex, seq_oid, identity, target_ty)? {
                    Some(v) => v,
                    None => eval::eval(ex, expr, &[])?,
                }
            } else {
                eval::eval(ex, expr, &[])?
            };
            row[slot] = value;
        }
        for (checked, check) in checks {
            let slot = slot_index(td, *checked)?;
            row[slot] = eval::eval(ex, check, &row)?;
        }
    }
    // Dropped slots are always NULL.
    for (slot, col) in td.cols.iter().enumerate() {
        if col.dropped {
            row[slot] = Datum::Null;
        }
    }
    // Stored generated columns see the full row built so far (attnum order). BEFORE ROW triggers run
    // first and may change it, so with those they wait for [`before_insert`].
    if !spec.generated.is_empty()
        && td.kind != pgarbor_catalog::model::RelKind::PartitionedTable
        && !crate::triggers::has_row_before(ex.cx, td.oid, TriggerEvent::Insert)
    {
        for (attnum, expr) in spec.generated.iter() {
            let slot = slot_index(td, *attnum)?;
            let value = eval::eval(ex, expr, &row)?;
            row[slot] = value;
        }
    }
    Ok(row)
}

/// The BEFORE ROW INSERT triggers of `td`, then the stored generated columns of the row they return.
/// `None`: a trigger skipped the row. Without such triggers [`assemble_row`] completed the row.
pub(crate) fn before_insert(ex: &mut Executor, td: &TableDesc, row: Vec<Datum>) -> Result<Option<Vec<Datum>>> {
    if !crate::triggers::has_row_before(ex.cx, td.oid, TriggerEvent::Insert) {
        return Ok(Some(row));
    }
    crate::triggers::before_row_computing(ex.cx, td, TriggerEvent::Insert, None, row, &[], None)
}

/// The BEFORE ROW INSERT triggers of the partition a row was routed to, then its stored generated columns,
/// by the partition's own expressions. A row they moved fails the partition constraint when it is stored.
pub(crate) fn before_routed_insert(ex: &mut Executor, leaf: &TableDesc, row: Vec<Datum>) -> Result<Option<Vec<Datum>>> {
    let row = crate::triggers::before_row_computing(ex.cx, leaf, TriggerEvent::Insert, None, row, &[], None)?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(row))
}

/// Shared insert pipeline over a borrowed row (see [`insert_row`]).
fn insert_row_ref(ex: &mut Executor, td: &TableDesc, row: &[Datum], rls: WcoKind) -> Result<u64> {
    check_new_row(ex, td, row, rls)?;
    store_new_row(ex, td, row)
}

/// What a row must satisfy before it is stored, or before `ON CONFLICT` looks for the row it collides with.
pub(crate) fn check_new_row(ex: &mut Executor, td: &TableDesc, row: &[Datum], rls: WcoKind) -> Result<()> {
    if td.kind == pgarbor_catalog::model::RelKind::PartitionedTable {
        // Callers route first: the partition's triggers may skip the row.
        return Err(PgError::internal(format!("row for partitioned table \"{}\" was not routed", td.name)));
    }
    constraints::enforce(ex, td, row, rls)?;
    crate::partition::check_direct_insert(ex, td, row)
}

/// Store a row that passed [`check_new_row`].
pub(crate) fn store_new_row(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<u64> {
    store_new_row_with(ex, td, row, &mut Vec::new())
}

pub(crate) fn store_new_row_with(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    ready: &mut Vec<(Oid, index_key::EntryKey)>,
) -> Result<u64> {
    let rowid = rowstore::insert_heap(ex, td, row)?;
    crate::stat_counts::changed(ex, td, [1, 0, 0]);
    let rechecks = index_maint::insert_entries_with(ex, td, rowid, row, ready)?;
    if !rechecks.is_empty()
        || !td.fks_out.is_empty()
        || !td.fks_in.is_empty()
        || ex.cx.se.env.snapshot().triggers_of(td.oid).next().is_some()
    {
        after::queue_row_events(ex, td, rowid, None, Some(row), &rechecks, &[])?;
    }
    if !ex.cx.stmt.wco.is_empty() {
        constraints::check_routed_wco_system(ex, td)?;
        constraints::check_stored_wco(ex, td, rowid, row, WcoKind::ViewCheck)?;
    }
    ex.cx.stmt.rows_modified += 1;
    crate::ddl_repl::record_logical_insert(ex, td, row);
    Ok(rowid)
}

/// [`store_new_row`] as PG's speculative insertion (`ExecInsert`): the row and its index entries are
/// written under a token. `None`: another row turned out to have an arbiter's key, and nothing of
/// this one is left.
pub(crate) fn store_speculative_row(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    arbiters: Option<&[Oid]>,
) -> Result<Option<u64>> {
    ex.txn().speculative_begin()?;
    let written = rowstore::insert_heap(ex, td, row).and_then(|rowid| {
        Ok((rowid, index_maint::insert_speculative_entries(ex, td, rowid, row, arbiters)?))
    });
    let (rowid, entries) = match written {
        Ok(written) => written,
        Err(e) => {
            ex.txn().speculative_end(false)?;
            return Err(e);
        }
    };
    // Shown under the transaction before the token goes, so that a waiter it wakes still finds the row.
    if !entries.conflict && !entries.computed.is_empty() {
        let bytes = rowstore::encode_row(td, row)?;
        for key in &entries.computed {
            ex.txn().announce(key, rowid, bytes.clone());
        }
    }
    ex.txn().speculative_end(!entries.conflict)?;
    if entries.conflict {
        return Ok(None);
    }
    crate::stat_counts::changed(ex, td, [1, 0, 0]);
    after::queue_row_events(ex, td, rowid, None, Some(row), &entries.rechecks, &[])?;
    constraints::check_routed_wco_system(ex, td)?;
    constraints::check_stored_wco(ex, td, rowid, row, WcoKind::ViewCheck)?;
    ex.cx.stmt.rows_modified += 1;
    crate::ddl_repl::record_logical_insert(ex, td, row);
    Ok(Some(rowid))
}

/// constraints -> heap -> index entries -> FK hooks; returns the new rowid.
pub fn insert_row(ex: &mut Executor, td: &TableDesc, row: Vec<Datum>) -> Result<u64> {
    insert_row_ref(ex, td, &row, WcoKind::RlsInsert)
}

/// Store the new image of a row that an UPDATE moves to another partition: an insert to the storage,
/// but still an UPDATE to the row-security policies (PG `ExecInsert` picks the kind of the action).
pub(crate) fn insert_moved_row(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<u64> {
    insert_row_ref(ex, td, row, WcoKind::RlsUpdate)
}

/// ON CONFLICT of a partitioned target names the parent's arbiter indexes: translate them to the
/// routed leaf's partitions of those indexes.
fn leaf_conflict(ex: &Executor, leaf: &TableDesc, conflict: &ConflictSpec) -> ConflictSpec {
    let snap = ex.cx.se.env.snapshot();
    let descends = |index: Oid, ancestor: Oid| {
        std::iter::successors(snap.index(index), |i| snap.index(i.parent)).any(|i| i.oid == ancestor)
    };
    let mut leaf_plan = conflict.clone();
    for arbiter in &mut leaf_plan.arbiter_indexes {
        if let Some(found) = leaf.indexes.iter().find(|i| descends(i.oid, *arbiter)) {
            *arbiter = found.oid;
        }
    }
    leaf_plan
}

/// An upsert may update rows of the leaf a row is routed to, so that leaf must be able to replicate an update.
/// PG `ExecInitPartitionInfo` checks a partition when the first row is routed to it, not before.
fn check_upsert_leaf(ex: &mut Executor, leaf: Oid, spec: &InsertSpec) -> Result<()> {
    use pgarbor_catalog::publication_dml::{check_replica_identity, RowChange};
    let updates = spec.on_conflict.as_ref().is_some_and(|c| matches!(c.action, ConflictPlanAction::DoUpdate { .. }));
    if updates && !ex.rt.upsert_leaves.contains(&leaf) {
        check_replica_identity(ex.cx.se.env.snapshot(), leaf, RowChange::Update)?;
        ex.rt.upsert_leaves.insert(leaf);
    }
    Ok(())
}

/// Recognize a plain `nextval('seq'::regclass)` default (with optional integer cast for
/// `smallserial`/`serial`). Returns `(seq_oid, identity_next, target_ty)`.
fn match_nextval_default(expr: &BoundExpr) -> Option<(Oid, bool, TypeId)> {
    let target_ty = expr.ty;
    let inner = match &expr.kind {
        ExprKind::Cast(c) if matches!(target_ty.oid, oids::INT2 | oids::INT4 | oids::INT8) => &c.arg,
        _ if target_ty.oid == oids::INT8 => expr,
        _ => return None,
    };
    let ExprKind::FuncCall(f) = &inner.kind else { return None };
    if f.func != 1574 || f.name != "nextval" || f.args.len() != 1 {
        return None;
    }
    let ExprKind::Const(Datum::Oid(seq_oid)) = &f.args[0].kind else { return None };
    Some((*seq_oid, f.identity_next, target_ty))
}

/// INSERT driver for one input row (module docs, "insert_input_row").
pub fn insert_input_row(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
    input: &[Datum],
    conflict_state: &mut ConflictState,
) -> Result<Option<InsertedRow>> {
    // Fast path for plain positional table inserts with no defaults, checks, generated columns,
    // dropped columns, or ON CONFLICT: avoids zero-initializing a row buffer with Datum::Null and
    // per-column slot lookups before borrowing `input` for the constraint/store pipeline.
    if td.kind == RelKind::Table
        && spec.on_conflict.is_none()
        && spec.defaults.is_empty()
        && spec.supplied_checks.is_empty()
        && spec.generated.is_empty()
        && input.len() == td.ncols()
        && spec.columns.len() == input.len()
        && spec.columns.iter().enumerate().all(|(i, &a)| a >= 1 && a as usize == i + 1)
        && td.cols.iter().all(|c| !c.dropped)
    {
        if !crate::triggers::has_row_before(ex.cx, td.oid, TriggerEvent::Insert) {
            let rowid = insert_row_ref(ex, td, input, WcoKind::RlsInsert)?;
            return Ok(Some(InsertedRow { table: td.oid, rowid, old: None, row: input.to_vec() }));
        }
        let Some(row) = crate::triggers::before_row_computing(ex.cx, td, TriggerEvent::Insert, None, input.to_vec(), &[], None)? else {
            return Ok(None);
        };
        let rowid = insert_row_ref(ex, td, &row, WcoKind::RlsInsert)?;
        return Ok(Some(InsertedRow { table: td.oid, rowid, old: None, row }));
    }
    let row = assemble_row(ex, td, spec, input)?;
    // Tuple routing (partitioned target): store into the leaf, report the row in the target layout.
    if td.kind == pgarbor_catalog::model::RelKind::PartitionedTable {
        let rtd = crate::tabledesc::table_desc(&*ex.cx, td.oid)?;
        let (leaf, leaf_row) = crate::partition::route(ex, rtd, row)?;
        check_upsert_leaf(ex, leaf.oid, spec)?;
        let Some(leaf_row) = before_routed_insert(ex, &leaf, leaf_row)? else { return Ok(None) };
        let back = |r: &[Datum]| crate::partition::convert_row(&leaf, td, r);
        return match &spec.on_conflict {
            Some(conflict) => match dml_conflict::insert_or_resolve(
                ex,
                &leaf,
                td,
                &leaf_conflict(ex, &leaf, conflict),
                leaf_row,
                conflict_state,
            )? {
                ConflictOutcome::Inserted { rowid, row } => {
                    Ok(Some(InsertedRow { table: leaf.oid, rowid, old: None, row: back(&row) }))
                }
                ConflictOutcome::Updated { rowid, old, row } => {
                    Ok(Some(InsertedRow { table: leaf.oid, rowid, old: Some(back(&old)), row: back(&row) }))
                }
                ConflictOutcome::Skipped => Ok(None),
            },
            None => {
                let rowid = insert_row_ref(ex, &leaf, &leaf_row, WcoKind::RlsInsert)?;
                Ok(Some(InsertedRow { table: leaf.oid, rowid, old: None, row: back(&leaf_row) }))
            }
        };
    }
    // A view stores nothing: its INSTEAD OF triggers do the work, and the row they return is what
    // RETURNING sees.
    if td.kind == pgarbor_catalog::model::RelKind::View {
        let Some(row) = crate::triggers::instead_of_row(ex.cx, td, None, Some(row))? else { return Ok(None) };
        // The check options of auto-updatable views over this one.
        crate::constraints::check_rls_wco(ex, td, &row, WcoKind::ViewCheck)?;
        ex.cx.stmt.rows_modified += 1;
        return Ok(Some(InsertedRow { table: td.oid, rowid: 0, old: None, row }));
    }
    let Some(row) = before_insert(ex, td, row)? else { return Ok(None) };
    match &spec.on_conflict {
        Some(conflict) => match dml_conflict::insert_or_resolve(ex, td, td, conflict, row, conflict_state)? {
            ConflictOutcome::Inserted { rowid, row } => Ok(Some(InsertedRow { table: td.oid, rowid, old: None, row })),
            ConflictOutcome::Updated { rowid, old, row } => {
                Ok(Some(InsertedRow { table: td.oid, rowid, old: Some(old), row }))
            }
            ConflictOutcome::Skipped => Ok(None),
        },
        None => {
            let rowid = insert_row_ref(ex, td, &row, WcoKind::RlsInsert)?;
            Ok(Some(InsertedRow { table: td.oid, rowid, old: None, row }))
        }
    }
}
