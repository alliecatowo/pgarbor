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
use std::ops::Bound;

use pgarbor_catalog::model::{acl_mode, IndexMethod, Persistence, RelKind, TriggerEvent};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{ConflictPlanAction, ConflictSpec, InsertSpec};
use pgarbor_sql::ir::{BoundExpr, ExprKind, WcoKind};
use pgarbor_types::{oids, tuple, Datum, TypeId};

use crate::constraints;
use crate::dml_conflict::{self, ConflictOutcome, ConflictState};
use crate::eval;
use crate::after;
use crate::index_key;
use crate::index_maint;
use crate::index_method;
use crate::perm;
use crate::row_size;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::toast;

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
    let mut checks = spec.supplied_checks.iter().peekable();
    for (attnum, expr) in spec.defaults.iter() {
        while let Some((checked, check)) = checks.next_if(|(c, _)| c < attnum) {
            let slot = slot_index(td, *checked)?;
            row[slot] = eval::eval(ex, check, &row)?;
        }
        let slot = slot_index(td, *attnum)?;
        let value = eval::eval(ex, expr, &[])?;
        row[slot] = value;
    }
    for (checked, check) in checks {
        let slot = slot_index(td, *checked)?;
        row[slot] = eval::eval(ex, check, &row)?;
    }
    // Dropped slots are always NULL.
    for (slot, col) in td.cols.iter().enumerate() {
        if col.dropped {
            row[slot] = Datum::Null;
        }
    }
    // Stored generated columns see the full row built so far (attnum order). BEFORE ROW triggers run
    // first and may change it, so with those they wait for [`before_insert`].
    if td.kind != pgarbor_catalog::model::RelKind::PartitionedTable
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
    crate::triggers::before_row_computing(ex.cx, td, TriggerEvent::Insert, None, row, &[])
}

/// The BEFORE ROW INSERT triggers of the partition a row was routed to, then its stored generated columns,
/// by the partition's own expressions. A row they moved fails the partition constraint when it is stored.
pub(crate) fn before_routed_insert(ex: &mut Executor, leaf: &TableDesc, row: Vec<Datum>) -> Result<Option<Vec<Datum>>> {
    let row = crate::triggers::before_row_computing(ex.cx, leaf, TriggerEvent::Insert, None, row, &[])?;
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
    after::queue_row_events(ex, td, rowid, None, Some(row), &rechecks, &[])?;
    constraints::check_routed_wco_system(ex, td)?;
    constraints::check_stored_wco(ex, td, rowid, row, WcoKind::ViewCheck)?;
    ex.cx.stmt.rows_modified += 1;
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

enum BulkDefault {
    Const(usize, Datum),
    Nextval { slot: usize, seq_oid: Oid, identity: bool, target_ty: TypeId },
}

fn plain_btree_index(idx: &IndexDesc) -> bool {
    idx.valid
        && idx.stale.is_none()
        && idx.method == IndexMethod::Btree
        && idx.exclusion.is_empty()
        && !idx.deferrable
        && !idx.is_compared()
        && !index_method::handles(idx)
        && idx.predicate.is_none()
        && idx.include.is_empty()
        && !idx.keys.is_empty()
        && idx.keys.iter().all(|k| k.expr.is_none() && k.column.is_some())
}

/// Whether `INSERT` can run through [`insert_rows_bulk`] (plain heap table, no triggers, no FKs,
/// no RLS/WCO, no checks, no `ON CONFLICT`, no `RETURNING`, no savepoints/open read views).
pub(crate) fn can_bulk_insert(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
    returning_empty: bool,
    carried_empty: bool,
    wco_empty: bool,
) -> Result<bool> {
    if td.kind != RelKind::Table
        || spec.on_conflict.is_some()
        || !returning_empty
        || !carried_empty
        || !wco_empty
        || !spec.supplied_checks.is_empty()
        || !spec.generated.is_empty()
        || !td.fks_out.is_empty()
        || !td.fks_in.is_empty()
        || !td.checks.is_empty()
        || !td.virtual_not_null.is_empty()
        || !td.unfinished.is_empty()
        || td.renamed_labels.is_some()
        || ex.cx.stmt.view.is_some()
        || !ex.txn().can_bulk_write()
    {
        return Ok(false);
    }
    let snap = ex.se().env.snapshot();
    let Some(rel) = snap.relation(td.oid) else { return Ok(false) };
    if rel.row_security || rel.force_row_security {
        return Ok(false);
    }
    if snap.triggers_of(td.oid).any(|t| {
        t.events.contains(&TriggerEvent::Insert)
            && (t.row || t.old_table.is_some() || t.new_table.is_some())
    }) {
        return Ok(false);
    }
    if !td.indexes.iter().all(plain_btree_index) {
        return Ok(false);
    }
    for &attnum in &spec.columns {
        if td.col(attnum).is_none() {
            return Ok(false);
        }
    }
    for (attnum, expr) in &spec.defaults {
        if td.col(*attnum).is_none() {
            return Ok(false);
        }
        let ok = matches!(expr.kind, ExprKind::Const(_)) || match_nextval_default(expr).is_some();
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn encode_int4_key_body(v: i32, desc: bool) -> [u8; 4] {
    let mut b = ((v as u32) ^ 0x8000_0000).to_be_bytes();
    if desc {
        for byte in &mut b {
            *byte = !*byte;
        }
    }
    b
}

fn encode_int8_key_body(v: i64, desc: bool) -> [u8; 8] {
    let mut b = ((v as u64) ^ 0x8000_0000_0000_0000).to_be_bytes();
    if desc {
        for byte in &mut b {
            *byte = !*byte;
        }
    }
    b
}

enum BuiltIndexRun {
    Fixed { key_len: usize, val_len: usize, bytes: Vec<u8> },
    Pairs(Vec<(Vec<u8>, Vec<u8>)>),
}

/// Build a validated ascending run for one plain B-tree index over `(rowid, row)` pairs.
/// Returns `Ok(None)` if any unique key is NULL, duplicate, descending, or `<= existing_max`,
/// or if any entry exceeds inline size checks.
fn build_bulk_index_run(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    new_rows: &[(u64, u64, bool)],
    rows: &[Vec<Datum>],
    existing_max: Option<&[u8]>,
) -> Result<Option<BuiltIndexRun>> {
    idx.check_usable()?;
    let n = rows.len();
    let oid_bytes = index_key::index_prefix(idx.oid);
    // Fast packed path for single-column unique Int4/Int8 indexes.
    if idx.unique && idx.keys.len() == 1 && idx.key_cols.len() == 1 {
        let kc = idx.key_cols[0];
        let col_slot = match idx.keys[0].column {
            Some(a) if a >= 1 => a as usize - 1,
            _ => return Ok(None),
        };
        if kc.ty.oid == oids::INT4 {
            let key_len = 4 + 1 + 4;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut prev_key: Option<[u8; 9]> = None;
            for (i, row) in rows.iter().enumerate() {
                let Some(Datum::Int4(v)) = row.get(col_slot) else {
                    return Ok(None);
                };
                let body = encode_int4_key_body(*v, kc.desc);
                let key = [
                    oid_bytes[0], oid_bytes[1], oid_bytes[2], oid_bytes[3],
                    0x80, body[0], body[1], body[2], body[3],
                ];
                if i == 0
                    && let Some(max_k) = existing_max
                    && key.as_slice() <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_key
                    && key <= prev
                {
                    return Ok(None);
                }
                prev_key = Some(key);
                bytes.extend_from_slice(&key);
                bytes.extend_from_slice(&new_rows[i].0.to_be_bytes());
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
        if kc.ty.oid == oids::INT8 {
            let key_len = 4 + 1 + 8;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut prev_key: Option<[u8; 13]> = None;
            for (i, row) in rows.iter().enumerate() {
                let Some(Datum::Int8(v)) = row.get(col_slot) else {
                    return Ok(None);
                };
                let body = encode_int8_key_body(*v, kc.desc);
                let key = [
                    oid_bytes[0], oid_bytes[1], oid_bytes[2], oid_bytes[3],
                    0x80, body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
                ];
                if i == 0
                    && let Some(max_k) = existing_max
                    && key.as_slice() <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_key
                    && key <= prev
                {
                    return Ok(None);
                }
                prev_key = Some(key);
                bytes.extend_from_slice(&key);
                bytes.extend_from_slice(&new_rows[i].0.to_be_bytes());
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
    }
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
    let mut ascending = true;
    for (i, row) in rows.iter().enumerate() {
        let rowid = new_rows[i].0;
        let Some(e) = index_key::make_entry(ex, idx, rowid, row)? else {
            return Ok(None);
        };
        if idx.unique && e.probe.is_none() {
            return Ok(None);
        }
        e.check_size(ex, idx, rowid, row)?;
        if idx.unique {
            if i == 0
                && let Some(max_k) = existing_max
                && e.key.as_slice() <= max_k
            {
                return Ok(None);
            }
            if let Some((prev, _)) = pairs.last()
                && e.key <= *prev
            {
                return Ok(None);
            }
        } else if let Some((prev, _)) = pairs.last()
            && e.key <= *prev
        {
            ascending = false;
        }
        pairs.push((e.key, e.value));
    }
    if !idx.unique && !ascending {
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for w in pairs.windows(2) {
            if w[0].0 == w[1].0 {
                return Ok(None);
            }
        }
    }
    let _ = td;
    Ok(Some(BuiltIndexRun::Pairs(pairs)))
}

/// Minimum batch size for the bulk plain-table `INSERT` fast path. Smaller batches stay on the
/// row-by-row path so concurrent single-row writers keep exact per-row key locks and can run in
/// parallel on disjoint keys.
const BULK_INSERT_MIN: usize = 128;

/// Bulk plain-table `INSERT` fast path: batches sequence `nextval` reservations, allocates all
/// rowids in one `alloc_rows` call, checks unique B-tree indexes once via `scan_rev(limit 1)`
/// when keys are strictly ascending and uncontended, emits sorted runs directly onto the overlay,
/// and records a single `stat_counts::changed` delta.
///
/// Acquires `Exclusive` (non-blocking) on the target table so no concurrent writer can insert
/// overlapping unique keys or touch rows written without per-row key locks, while still allowing
/// concurrent `SELECT` (`AccessShare`) readers under MVCC.
///
/// Returns `Ok(None)` before any mutation if a precondition fails (e.g., concurrent locks).
/// Once sequence values have been reserved, any per-row constraint or duplicate violation is
/// handled by replaying the already-assembled rows row-by-row so sequences are never double-consumed.
pub(crate) fn insert_rows_bulk(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
    input_rows: &mut Vec<Vec<Datum>>,
) -> Result<Option<u64>> {
    let n = input_rows.len();
    if n == 0 {
        return Ok(Some(0));
    }
    if n < BULK_INSERT_MIN {
        return Ok(None);
    }
    // Check concurrent key locks on the table and every index prefix before touching sequences.
    let mut prefix_bufs: Vec<[u8; 4]> = Vec::with_capacity(1 + td.indexes.len());
    prefix_bufs.push(td.oid.to_be_bytes());
    for idx in &td.indexes {
        prefix_bufs.push(index_key::index_prefix(idx.oid));
    }
    let prefix_refs: Vec<&[u8]> = prefix_bufs.iter().map(|b| &b[..]).collect();
    if ex.txn().has_other_key_locks_with_prefixes(&prefix_refs) {
        return Ok(None);
    }

    // Parse defaults and verify privileges + lock any sequences BEFORE reserving values.
    let mut col_slots: Vec<usize> = Vec::with_capacity(spec.columns.len());
    for &attnum in &spec.columns {
        col_slots.push(slot_index(td, attnum)?);
    }
    let mut defaults: Vec<BulkDefault> = Vec::with_capacity(spec.defaults.len());
    for (attnum, expr) in &spec.defaults {
        let slot = slot_index(td, *attnum)?;
        match &expr.kind {
            ExprKind::Const(d) => defaults.push(BulkDefault::Const(slot, d.clone())),
            _ => {
                let Some((seq_oid, identity, target_ty)) = match_nextval_default(expr) else {
                    return Ok(None);
                };
                if !identity {
                    perm::require_sequence_privilege(ex.se(), seq_oid, acl_mode::USAGE | acl_mode::UPDATE)?;
                }
                if !ex.txn().lock_relation(seq_oid, LockMode::RowExclusive, WaitPolicy::Block)? {
                    return Ok(None);
                }
                defaults.push(BulkDefault::Nextval { slot, seq_oid, identity, target_ty });
            }
        }
    }

    // Check input widths and validate NOT NULL on supplied/const columns before burning sequence values.
    for input in input_rows.iter() {
        if input.len() != col_slots.len() {
            return Ok(None);
        }
    }
    let ncols = td.ncols();
    let mut supplied_mask = vec![false; ncols];
    for &slot in &col_slots {
        supplied_mask[slot] = true;
    }
    let mut seq_mask = vec![false; ncols];
    let mut const_null_fail = false;
    for d in &defaults {
        match d {
            BulkDefault::Const(slot, v) => {
                supplied_mask[*slot] = true;
                if v.is_null() && td.cols[*slot].not_null && !td.cols[*slot].dropped {
                    const_null_fail = true;
                }
            }
            BulkDefault::Nextval { slot, .. } => {
                supplied_mask[*slot] = true;
                seq_mask[*slot] = true;
            }
        }
    }
    if const_null_fail {
        return Ok(None);
    }
    for (slot, c) in td.cols.iter().enumerate() {
        if !c.dropped && c.not_null && !supplied_mask[slot] {
            return Ok(None);
        }
    }
    for input in input_rows.iter() {
        for (&slot, v) in col_slots.iter().zip(input.iter()) {
            if v.is_null() && !td.cols[slot].dropped && td.cols[slot].not_null && !seq_mask[slot] {
                return Ok(None);
            }
        }
    }

    // Upgrade table lock to Exclusive (NoWait) so concurrent writers cannot bypass skipped per-row
    // key locks; falls back cleanly to row-by-row if any other session holds a conflicting lock.
    if !ex.txn().lock_relation(td.oid, LockMode::Exclusive, WaitPolicy::NoWait)? {
        return Ok(None);
    }

    // Fetch existing max key ONCE per unique index via O(log N) backward seek.
    let mut existing_maxes: Vec<Option<Vec<u8>>> = Vec::with_capacity(td.indexes.len());
    for idx in &td.indexes {
        if !idx.unique {
            existing_maxes.push(None);
            continue;
        }
        let prefix = index_key::index_prefix(idx.oid);
        let upper = prefix_upper_bound(&prefix);
        let upper_bound = match &upper {
            Some(u) => Bound::Excluded(u.as_slice()),
            None => Bound::Unbounded,
        };
        let max_key = ex
            .txn()
            .scan_rev(Bound::Included(&prefix[..]), upper_bound)?
            .next()
            .transpose()?
            .map(|(k, _)| k);
        existing_maxes.push(max_key);
    }

    // Reserve sequence blocks (one mutex round-trip per sequence for the entire batch).
    let mut seq_batches: Vec<(usize, TypeId, Vec<i64>)> = Vec::new();
    for d in &defaults {
        let BulkDefault::Nextval { slot, seq_oid, target_ty, .. } = d else { continue };
        let (params, is_temp) = {
            let snap = ex.se().env.snapshot();
            let Some(seq) = snap.sequence(*seq_oid) else { return Ok(None) };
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
        let prev_temp = ex.txn().set_temp_writes(is_temp);
        let reserved = ex.txn().reserve_sequence_batch(*seq_oid, &params, n);
        ex.txn().set_temp_writes(prev_temp);
        let Some(vals) = reserved? else {
            // Only safe to fall back to row-by-row if no earlier sequence already reserved a block.
            if seq_batches.is_empty() {
                ex.txn().unlock_relation(td.oid, LockMode::Exclusive)?;
                return Ok(None);
            }
            let owned_inputs = std::mem::take(input_rows);
            let mut rows = assemble_rows_with_seqs(td, &col_slots, &defaults, &seq_batches, owned_inputs)?;
            let mut done = 0u64;
            for row in rows.drain(..) {
                let _ = insert_row_ref(ex, td, &row, WcoKind::RlsInsert)?;
                done += 1;
            }
            return Ok(Some(done));
        };
        // Verify narrow integer casts fit before building the batch; if one overflows, replay
        // through the standard cast error path without consuming sequence values twice.
        let mut narrow_overflow = None;
        if target_ty.oid == oids::INT4 {
            narrow_overflow = vals.iter().position(|&v| i32::try_from(v).is_err());
        } else if target_ty.oid == oids::INT2 {
            narrow_overflow = vals.iter().position(|&v| i16::try_from(v).is_err());
        }
        if let Some(bad_pos) = narrow_overflow {
            let mut done = 0u64;
            for i in 0..bad_pos {
                let mut row = vec![Datum::Null; ncols];
                for (&s, v) in col_slots.iter().zip(input_rows[i].iter()) {
                    row[s] = v.clone();
                }
                for d in &defaults {
                    if let BulkDefault::Const(s, v) = d {
                        row[*s] = v.clone();
                    }
                }
                for (s, ty, bvals) in &seq_batches {
                    row[*s] = match ty.oid {
                        oids::INT4 => Datum::Int4(bvals[i] as i32),
                        oids::INT2 => Datum::Int2(bvals[i] as i16),
                        _ => Datum::Int8(bvals[i]),
                    };
                }
                row[*slot] = match target_ty.oid {
                    oids::INT4 => Datum::Int4(vals[i] as i32),
                    oids::INT2 => Datum::Int2(vals[i] as i16),
                    _ => Datum::Int8(vals[i]),
                };
                let _ = insert_row_ref(ex, td, &row, WcoKind::RlsInsert)?;
                done += 1;
            }
            let type_name = if target_ty.oid == oids::INT4 { "integer" } else { "smallint" };
            let _ = done;
            return Err(PgError::new(
                pgarbor_common::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("{type_name} out of range"),
            ));
        }
        seq_batches.push((*slot, *target_ty, vals));
    }

    // Assemble complete rows (moving input values without cloning strings or rows).
    let owned_inputs = std::mem::take(input_rows);
    let rows = assemble_rows_with_seqs(td, &col_slots, &defaults, &seq_batches, owned_inputs)?;

    // Allocate all rowids and slots in one batch.
    let mut sizes = Vec::with_capacity(n);
    for row in &rows {
        sizes.push(row_size::tuple_len(ex, td, row)?);
    }
    let cid = ex.output_command()?;
    let new = ex.txn().alloc_rows(td.oid, &sizes, td.fill_reserve)?;
    if new.rows.len() != n {
        return Err(PgError::internal(format!(
            "row id allocation for table {} returned {} ids instead of {}",
            td.oid,
            new.rows.len(),
            n
        )));
    }
    let all_ascending_rowids = new.rows.windows(2).all(|w| w[0].0 < w[1].0);

    // Build and validate all index runs BEFORE writing anything to the overlay.
    let mut index_runs: Option<Vec<BuiltIndexRun>> = if all_ascending_rowids {
        let mut runs = Vec::with_capacity(td.indexes.len());
        let mut ok = true;
        for (idx_pos, idx) in td.indexes.iter().enumerate() {
            match build_bulk_index_run(ex, td, idx, &new.rows, &rows, existing_maxes[idx_pos].as_deref())? {
                Some(run) => runs.push(run),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        ok.then_some(runs)
    } else {
        None
    };

    // If any index check couldn't use the fast path (e.g., duplicate, descending key, or NULL in
    // unique), replay the already-assembled rows using the already-allocated rowids/slots so
    // neither sequence values nor page-space allocations are consumed a second time.
    let Some(runs) = index_runs.take() else {
        let mut done = 0u64;
        let mut ticks = 0u32;
        let mut ready = Vec::new();
        for (i, row) in rows.into_iter().enumerate() {
            ex.tick(&mut ticks)?;
            let (rowid, slot, moved) = new.rows[i];
            check_new_row(ex, td, &row, WcoKind::RlsInsert)?;
            rowstore::insert_heap_allocated(ex, td, &row, rowid, slot, moved)?;
            crate::stat_counts::changed(ex, td, [1, 0, 0]);
            let rechecks = index_maint::insert_entries_with(ex, td, rowid, &row, &mut ready)?;
            after::queue_row_events(ex, td, rowid, None, Some(&row), &rechecks, &[])?;
            constraints::check_routed_wco_system(ex, td)?;
            constraints::check_stored_wco(ex, td, rowid, &row, WcoKind::ViewCheck)?;
            ex.cx.stmt.rows_modified += 1;
            done += 1;
        }
        return Ok(Some(done));
    };

    // Encode heap rows in strictly ascending rowid order directly into packed contiguous buffers
    // (avoiding per-row Vec allocations for keys, values, and temporary tuple buffers).
    let xmin = ex.txn().write_xid();
    let est_val_bytes: usize = sizes.iter().map(|&s| s as usize + 8).sum();
    let mut keys: Vec<u8> = Vec::with_capacity(n * 12);
    let mut vals: Vec<u8> = Vec::with_capacity(est_val_bytes);
    let mut key_offsets: Vec<u32> = Vec::with_capacity(n + 1);
    let mut val_offsets: Vec<u32> = Vec::with_capacity(n + 1);
    key_offsets.push(0);
    val_offsets.push(0);
    let mut has_stamps = false;
    let mut ticks = 0u32;
    let mut use_packed = true;
    for (i, row) in rows.iter().enumerate() {
        ex.tick(&mut ticks)?;
        let (rowid, slot, moved) = new.rows[i];
        keys.extend_from_slice(&rowstore::row_key(td.oid, rowid));
        let val_start = vals.len();
        let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
        header.encode_with(rowid, &[], &mut vals);
        let tuple_start = vals.len();
        let fast_encoded = encode_plain_tuple_into(row, &mut vals);
        if fast_encoded {
            let tlen = vals.len() - tuple_start;
            if tlen >= toast::MAYBE_LONG {
                let long = toast::long_values(ex, td, row, tlen, None, &[])?;
                if !long.is_empty() {
                    let tuple = vals.split_off(tuple_start);
                    vals.truncate(val_start);
                    header.encode_with(rowid, &long, &mut vals);
                    vals.extend_from_slice(&tuple);
                }
            }
        } else {
            vals.truncate(val_start);
            let tuple = rowstore::encode_row(td, row)?;
            if !has_stamps && tuple::has_stamps(row, &tuple) {
                has_stamps = true;
            }
            let long = if tuple.len() < toast::MAYBE_LONG {
                Vec::new()
            } else {
                toast::long_values(ex, td, row, tuple.len(), None, &[])?
            };
            header.encode_with(rowid, &long, &mut vals);
            vals.extend_from_slice(&tuple);
        }
        let (Ok(ko), Ok(vo)) = (u32::try_from(keys.len()), u32::try_from(vals.len())) else {
            use_packed = false;
            break;
        };
        key_offsets.push(ko);
        val_offsets.push(vo);
    }
    if has_stamps {
        ex.txn().note_composite_versions();
    }

    if use_packed {
        ex.txn().put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
        for &(rowid, slot, moved) in &new.rows {
            if moved {
                let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                crate::row_order::place(ex.cx, td.oid, rowid, &header)?;
            }
        }
    } else {
        let mut heap_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
        for (i, row) in rows.iter().enumerate() {
            ex.tick(&mut ticks)?;
            let (rowid, slot, moved) = new.rows[i];
            let tuple = rowstore::encode_row(td, row)?;
            if !has_stamps && tuple::has_stamps(row, &tuple) {
                has_stamps = true;
            }
            let long = if tuple.len() < toast::MAYBE_LONG {
                Vec::new()
            } else {
                toast::long_values(ex, td, row, tuple.len(), None, &[])?
            };
            let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
            let mut val = Vec::with_capacity(tuple.len() + 8 + 8 * long.len());
            header.encode_with(rowid, &long, &mut val);
            val.extend_from_slice(&tuple);
            heap_entries.push((rowstore::row_key(td.oid, rowid).to_vec(), val));
        }
        if has_stamps {
            ex.txn().note_composite_versions();
        }
        ex.txn().put_sorted_fresh(heap_entries)?;
        for &(rowid, slot, moved) in &new.rows {
            if moved {
                let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                crate::row_order::place(ex.cx, td.oid, rowid, &header)?;
            }
        }
    }
    for run in runs {
        match run {
            BuiltIndexRun::Fixed { key_len, val_len, bytes } => {
                ex.txn().put_sorted_fixed(key_len, val_len, bytes)?;
            }
            BuiltIndexRun::Pairs(pairs) => {
                ex.txn().put_sorted_fresh(pairs)?;
            }
        }
    }
    crate::stat_counts::changed(ex, td, [n as i64, 0, 0]);
    ex.cx.stmt.rows_modified += n as u64;
    Ok(Some(n as u64))
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

/// Fast zero-allocation tuple v1 encoder matching `pgarbor_types::tuple::encode_row` byte-for-byte
/// for common scalar columns (`Null`, `Bool`, `Int2`, `Int4`, `Int8`, `Text`). Returns `false`
/// (leaving `out` unchanged) if any value has another type.
fn encode_plain_tuple_into(row: &[Datum], out: &mut Vec<u8>) -> bool {
    let start = out.len();
    out.push(0x01);
    put_varint(out, row.len() as u64);
    for d in row {
        match d {
            Datum::Null => out.push(0x00),
            Datum::Bool(false) => out.push(0x01),
            Datum::Bool(true) => out.push(0x02),
            Datum::Int2(v) => {
                out.push(0x03);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Datum::Int4(v) => {
                out.push(0x04);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Datum::Int8(v) => {
                out.push(0x05);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Datum::Text(s) => {
                out.push(0x09);
                put_varint(out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            _ => {
                out.truncate(start);
                return false;
            }
        }
    }
    true
}

fn assemble_rows_with_seqs(
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input_rows: Vec<Vec<Datum>>,
) -> Result<Vec<Vec<Datum>>> {
    let ncols = td.ncols();
    let const_defaults: Vec<(usize, &Datum)> = defaults
        .iter()
        .filter_map(|d| match d {
            BulkDefault::Const(slot, v) => Some((*slot, v)),
            BulkDefault::Nextval { .. } => None,
        })
        .collect();
    let mut rows = Vec::with_capacity(input_rows.len());
    for (i, input) in input_rows.into_iter().enumerate() {
        let mut row = Vec::with_capacity(ncols);
        row.resize(ncols, Datum::Null);
        for (&slot, v) in col_slots.iter().zip(input.into_iter()) {
            row[slot] = v;
        }
        for &(slot, v) in &const_defaults {
            row[slot] = v.clone();
        }
        for (slot, col) in td.cols.iter().enumerate() {
            if col.dropped {
                row[slot] = Datum::Null;
            }
        }
        for (slot, target_ty, vals) in seq_batches {
            let v = vals[i];
            row[*slot] = match target_ty.oid {
                oids::INT4 => Datum::Int4(v as i32),
                oids::INT2 => Datum::Int2(v as i16),
                _ => Datum::Int8(v),
            };
        }
        rows.push(row);
    }
    Ok(rows)
}

/// INSERT driver for one input row (module docs, "insert_input_row").
pub fn insert_input_row(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
    input: &[Datum],
    conflict_state: &mut ConflictState,
) -> Result<Option<InsertedRow>> {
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
        if spec.on_conflict.is_some() {
            return Err(PgError::unimplemented("SQL-04", "ON CONFLICT on a view with INSTEAD OF triggers"));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use crate::tabledesc::ColDesc;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_sql::ir::BoundExpr;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;
    use std::cell::Cell;

    fn col(attnum: i16, name: &str, dropped: bool) -> ColDesc {
        ColDesc {
            attnum,
            name: name.to_string(),
            ty: TypeId::INT4,
            not_null: false,
            dropped,
            generated: None,
            identity: None,
            missing: None,
            storage: None,
            compression: None,
            collation: 0,
        }
    }

    fn table(cols: Vec<ColDesc>) -> TableDesc {
        TableDesc {
            oid: 16400,
            schema: "public".to_string(),
            name: "t".to_string(),
            kind: RelKind::Table,
            cols,
            indexes: Vec::new(),
            unfinished: Vec::new(),
            checks: Vec::new(),
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
            renamed_labels: None,
            toast_target: None,
            fill_reserve: 0,
            fks_out: Vec::new(),
            fks_in: Vec::new(),
        }
    }

    /// Runs `f` with a live executor over an empty in-memory transaction and bootstrapped catalog.
    fn with_executor<T>(f: impl FnOnce(&mut Executor<'_, '_, '_>) -> T) -> T {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    #[test]
    fn assemble_places_supplied_values_and_nulls_dropped_slots() {
        let td = table(vec![col(1, "a", false), col(2, "gone", true), col(3, "c", false)]);
        let spec = InsertSpec { columns: vec![1, 3], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };
        let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(1), Datum::Int4(3)]));
        assert_eq!(out.unwrap(), vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]);
    }

    #[test]
    fn assemble_rejects_value_count_mismatch() {
        let td = table(vec![col(1, "a", false), col(2, "b", false)]);
        let spec = InsertSpec { columns: vec![1, 2], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };
        let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(1)]));
        assert!(out.is_err());
    }

    #[test]
    fn assemble_rejects_attnum_outside_relation() {
        let td = table(vec![col(1, "a", false)]);
        let spec = InsertSpec { columns: vec![9], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };
        let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(1)]));
        assert!(out.is_err());
    }

    #[test]
    fn defaults_fill_unsupplied_columns_and_generated_sees_full_row() {
        let td = table(vec![col(1, "a", false), col(2, "b", false), col(3, "c", false)]);
        let spec = InsertSpec {
            columns: vec![1],
            defaults: vec![(2, BoundExpr::constant(Datum::Int4(7), TypeId::INT4))],
            supplied_checks: Vec::new(),
            generated: vec![(3, BoundExpr::input_ref(1, TypeId::INT4))],
            on_conflict: None,
        };
        let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(5)]));
        assert_eq!(out.unwrap(), vec![Datum::Int4(5), Datum::Int4(7), Datum::Int4(7)]);
    }

    #[test]
    fn insert_row_rejects_null_in_not_null_column() {
        let mut c = col(1, "a", false);
        c.not_null = true;
        let td = table(vec![c]);
        let out = with_executor(|ex| insert_row(ex, &td, vec![Datum::Null]));
        assert!(out.is_err());
    }
}
