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
use pgarbor_types::physical::{max_align, TUPLE_HEADER};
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
use crate::rowstore::{self, put_varint};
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

enum BulkDefault {
    Const(usize, Datum),
    Nextval { slot: usize, seq_oid: Oid, target_ty: TypeId },
}

#[derive(Clone, Copy)]
enum SlotSource {
    Null,
    Input(usize),
    Const(usize),
    Seq(usize),
}

fn build_slot_sources(
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
) -> Vec<SlotSource> {
    let mut sources = vec![SlotSource::Null; td.ncols()];
    for (in_idx, &slot) in col_slots.iter().enumerate() {
        sources[slot] = SlotSource::Input(in_idx);
    }
    for (def_idx, d) in defaults.iter().enumerate() {
        if let BulkDefault::Const(slot, _) = d {
            sources[*slot] = SlotSource::Const(def_idx);
        }
    }
    for (slot, col) in td.cols.iter().enumerate() {
        if col.dropped {
            sources[slot] = SlotSource::Null;
        }
    }
    for (sb_idx, &(slot, _, _)) in seq_batches.iter().enumerate() {
        sources[slot] = SlotSource::Seq(sb_idx);
    }
    sources
}

/// Precomputed per-column encoding instruction for the zero-copy plain bulk INSERT slab path.
/// Avoids touching `td.cols`, `col.ty.oid`, `col.storage`, `defaults`, or `sources` inside the
/// per-row loop.
enum PlainCol {
    Null,
    InputBool(usize),
    InputInt2(usize),
    InputInt4(usize),
    InputOid(usize),
    InputInt8(usize),
    InputText(usize),
    Const { bytes: [u8; 9], len: u8, align: usize, data_len: usize },
    ConstText(usize), // index into defaults
    SeqInt2(usize),
    SeqInt4(usize),
    SeqInt8(usize),
}

fn build_plain_cols(
    td: &TableDesc,
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
) -> Option<Vec<PlainCol>> {
    let mut plan = Vec::with_capacity(sources.len());
    for (slot, &src) in sources.iter().enumerate() {
        if matches!(src, SlotSource::Null) {
            plan.push(PlainCol::Null);
            continue;
        }
        let col = &td.cols[slot];
        let ty = col.ty.oid;
        let pc = match src {
            SlotSource::Null => PlainCol::Null,
            SlotSource::Input(in_idx) => match ty {
                oids::BOOL => PlainCol::InputBool(in_idx),
                oids::INT2 => PlainCol::InputInt2(in_idx),
                oids::INT4 => PlainCol::InputInt4(in_idx),
                oids::OID => PlainCol::InputOid(in_idx),
                oids::INT8 => PlainCol::InputInt8(in_idx),
                oids::TEXT | oids::VARCHAR | oids::BPCHAR if col.storage != Some(b'p') => {
                    PlainCol::InputText(in_idx)
                }
                _ => return None,
            },
            SlotSource::Const(def_idx) => {
                let BulkDefault::Const(_, ref d) = defaults[def_idx] else {
                    return None;
                };
                match (d, ty) {
                    (Datum::Null, _) => PlainCol::Null,
                    (Datum::Bool(b), oids::BOOL) => PlainCol::Const {
                        bytes: [if *b { 0x02 } else { 0x01 }, 0, 0, 0, 0, 0, 0, 0, 0],
                        len: 1,
                        align: 1,
                        data_len: 1,
                    },
                    (Datum::Int2(v), oids::INT2) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x03, le[0], le[1], 0, 0, 0, 0, 0, 0],
                            len: 3,
                            align: 2,
                            data_len: 2,
                        }
                    }
                    (Datum::Int4(v), oids::INT4) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x04, le[0], le[1], le[2], le[3], 0, 0, 0, 0],
                            len: 5,
                            align: 4,
                            data_len: 4,
                        }
                    }
                    (Datum::Oid(v), oids::OID) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x15, le[0], le[1], le[2], le[3], 0, 0, 0, 0],
                            len: 5,
                            align: 4,
                            data_len: 4,
                        }
                    }
                    (Datum::Int8(v), oids::INT8) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x05, le[0], le[1], le[2], le[3], le[4], le[5], le[6], le[7]],
                            len: 9,
                            align: 8,
                            data_len: 8,
                        }
                    }
                    (Datum::Text(s), oids::TEXT | oids::VARCHAR | oids::BPCHAR)
                        if s.len() <= 126 && col.storage != Some(b'p') =>
                    {
                        PlainCol::ConstText(def_idx)
                    }
                    _ => return None,
                }
            }
            SlotSource::Seq(sb_idx) => {
                let seq_ty = seq_batches[sb_idx].1.oid;
                match (seq_ty, ty) {
                    (oids::INT2, oids::INT2) => PlainCol::SeqInt2(sb_idx),
                    (oids::INT4, oids::INT4) => PlainCol::SeqInt4(sb_idx),
                    (oids::INT8, oids::INT8) => PlainCol::SeqInt8(sb_idx),
                    _ => return None,
                }
            }
        };
        plan.push(pc);
    }
    Some(plan)
}

type EncodedPlainRows = (Vec<u32>, Vec<u32>, Vec<u8>);

#[inline]
fn estimate_plain_row_bytes(
    plan: &[PlainCol],
    defaults: &[BulkDefault],
    input_rows: &[Vec<Datum>],
    hdr_len: usize,
) -> usize {
    let mut base = hdr_len + 2;
    let mut text_cols: Vec<usize> = Vec::new();
    for p in plan {
        match *p {
            PlainCol::Null | PlainCol::InputBool(_) => base += 1,
            PlainCol::InputInt2(_) | PlainCol::SeqInt2(_) => base += 3,
            PlainCol::InputInt4(_) | PlainCol::InputOid(_) | PlainCol::SeqInt4(_) => base += 5,
            PlainCol::InputInt8(_) | PlainCol::SeqInt8(_) => base += 9,
            PlainCol::Const { len, .. } => base += len as usize,
            PlainCol::ConstText(def_idx) => {
                if let BulkDefault::Const(_, Datum::Text(ref s)) = defaults[def_idx] {
                    base += 2 + s.len();
                }
            }
            PlainCol::InputText(idx) => text_cols.push(idx),
        }
    }
    if !text_cols.is_empty() && !input_rows.is_empty() {
        let samples = input_rows.len().min(32);
        let step = (input_rows.len() / samples).max(1);
        let mut max_text = 0usize;
        let mut count = 0usize;
        let mut i = 0usize;
        while i < input_rows.len() && count < samples {
            let row = &input_rows[i];
            let mut row_t = 0usize;
            for &idx in &text_cols {
                if let Some(Datum::Text(s)) = row.get(idx) {
                    row_t += 2 + s.len();
                } else {
                    row_t += 1;
                }
            }
            if row_t > max_text {
                max_text = row_t;
            }
            i += step;
            count += 1;
        }
        // Always include the last row so monotonically growing strings never force a late realloc.
        if let Some(last) = input_rows.last() {
            let mut row_t = 0usize;
            for &idx in &text_cols {
                if let Some(Datum::Text(s)) = last.get(idx) {
                    row_t += 2 + s.len();
                } else {
                    row_t += 1;
                }
            }
            if row_t > max_text {
                max_text = row_t;
            }
        }
        base += max_text + 1;
    }
    base.max(16)
}

/// Specialized straight-line encoder for 2-column `(InputInt4(0), InputText(1))` batches.
/// Uses a single preloaded stack buffer per row (`row_hdr + [0x01, 0x02]`), one `extend_from_slice`
/// into `vals` per row, chunked interrupt checks, and zero inner column-dispatch loops.
/// For `slen <= 126`, tuple length `<= 135 < toast::MAYBE_LONG (254)` and physical row size
/// `<= hdr_with_null + 131 << 2032`, so both checks hold unconditionally.
#[inline]
fn try_encode_int4_text_vals(
    ex: &Executor,
    input_rows: &[Vec<Datum>],
    row_hdr: &[u8],
    hdr_no_null: usize,
    hdr_with_null: usize,
) -> Result<Option<EncodedPlainRows>> {
    if row_hdr.len() > 30 {
        return Ok(None);
    }
    let n = input_rows.len();
    let prefix_len = row_hdr.len() + 2;
    let max_row_bytes = prefix_len + 7 + 126;
    if n.checked_mul(max_row_bytes).is_none_or(|b| b > u32::MAX as usize) {
        return Ok(None);
    }
    let mut max_text = 0usize;
    if !input_rows.is_empty() {
        let samples = n.min(32);
        let step = (n / samples).max(1);
        let mut i = 0usize;
        for _ in 0..samples {
            if let Some(Datum::Text(s)) = input_rows[i].get(1) {
                max_text = max_text.max(s.len());
            }
            i += step;
        }
        if let Some(last) = input_rows.last().and_then(|r| r.get(1))
            && let Datum::Text(s) = last {
                max_text = max_text.max(s.len());
            }
    }
    let est_row_bytes = (prefix_len + 7 + max_text + 1).max(16);
    let mut sizes = Vec::with_capacity(n);
    let mut offsets = Vec::with_capacity(n + 1);
    let mut vals = Vec::with_capacity(n.saturating_mul(est_row_bytes));
    offsets.push(0u32);

    let mut row_buf = [0u8; 256];
    row_buf[..row_hdr.len()].copy_from_slice(row_hdr);
    row_buf[row_hdr.len()] = 0x01;
    row_buf[row_hdr.len() + 1] = 0x02;

    let size_no_null_base = (hdr_no_null + 5) as u32;
    let size_null_text_base = (hdr_with_null + 1) as u32;
    let size_int4_null = (hdr_with_null + 4) as u32;
    let size_both_null = hdr_with_null as u32;

    for chunk in input_rows.chunks(1024) {
        ex.check_interrupts()?;
        for input in chunk {
            let [d0, d1] = input.as_slice() else {
                return Ok(None);
            };
            match (d0, d1) {
                (Datum::Int4(v), Datum::Text(s)) if s.len() <= 126 => {
                    let slen = s.len();
                    let p = prefix_len;
                    row_buf[p] = 0x04;
                    row_buf[p + 1..p + 5].copy_from_slice(&v.to_le_bytes());
                    row_buf[p + 5] = 0x09;
                    row_buf[p + 6] = slen as u8;
                    row_buf[p + 7..p + 7 + slen].copy_from_slice(s.as_bytes());
                    vals.extend_from_slice(&row_buf[..p + 7 + slen]);
                    sizes.push(size_no_null_base + slen as u32);
                    offsets.push(vals.len() as u32);
                }
                (Datum::Int4(v), Datum::Null) => {
                    let p = prefix_len;
                    row_buf[p] = 0x04;
                    row_buf[p + 1..p + 5].copy_from_slice(&v.to_le_bytes());
                    row_buf[p + 5] = 0x00;
                    vals.extend_from_slice(&row_buf[..p + 6]);
                    sizes.push(size_int4_null);
                    offsets.push(vals.len() as u32);
                }
                (Datum::Null, Datum::Text(s)) if s.len() <= 126 => {
                    let slen = s.len();
                    let p = prefix_len;
                    row_buf[p] = 0x00;
                    row_buf[p + 1] = 0x09;
                    row_buf[p + 2] = slen as u8;
                    row_buf[p + 3..p + 3 + slen].copy_from_slice(s.as_bytes());
                    vals.extend_from_slice(&row_buf[..p + 3 + slen]);
                    sizes.push(size_null_text_base + slen as u32);
                    offsets.push(vals.len() as u32);
                }
                (Datum::Null, Datum::Null) => {
                    let p = prefix_len;
                    row_buf[p] = 0x00;
                    row_buf[p + 1] = 0x00;
                    vals.extend_from_slice(&row_buf[..p + 2]);
                    sizes.push(size_both_null);
                    offsets.push(vals.len() as u32);
                }
                _ => return Ok(None),
            }
        }
    }
    Ok(Some((sizes, offsets, vals)))
}

/// Encode all rows in a batch directly from precomputed `PlainCol` instructions into one
/// contiguous `vals` buffer with `row_hdr` embedded immediately in front of every tuple,
/// computing physical `sizes` and `val_offsets` in the same single pass with zero per-row
/// `Vec<Datum>` allocations and zero secondary tuple-copy pass when rows are placed in-place.
#[allow(clippy::too_many_arguments)]
fn try_encode_plain_vals(
    ex: &mut Executor,
    td: &TableDesc,
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input_rows: &[Vec<Datum>],
    row_hdr: &[u8],
    expected_input_len: usize,
) -> Result<Option<EncodedPlainRows>> {
    let Some(plan) = build_plain_cols(td, sources, defaults, seq_batches) else {
        return Ok(None);
    };
    let n = input_rows.len();
    let ncols = td.ncols();
    let ncols_is_small = ncols < 128;
    let ncols_byte = ncols as u8;
    let hdr_no_null = max_align(TUPLE_HEADER);
    let hdr_with_null = max_align(TUPLE_HEADER + ncols.div_ceil(8));
    if matches!(plan.as_slice(), [PlainCol::InputInt4(0), PlainCol::InputText(1)]) {
        return try_encode_int4_text_vals(ex, input_rows, row_hdr, hdr_no_null, hdr_with_null);
    }
    let est_row_bytes = estimate_plain_row_bytes(&plan, defaults, input_rows, row_hdr.len());
    let mut sizes = Vec::with_capacity(n);
    let mut offsets = Vec::with_capacity(n + 1);
    let mut vals = Vec::with_capacity(n.saturating_mul(est_row_bytes));
    offsets.push(0u32);
    let mut prefix_buf = [0u8; 32];
    let use_prefix = ncols_is_small && row_hdr.len() <= 30;
    let prefix_len = row_hdr.len() + 2;
    if use_prefix {
        prefix_buf[..row_hdr.len()].copy_from_slice(row_hdr);
        prefix_buf[row_hdr.len()] = 0x01;
        prefix_buf[row_hdr.len() + 1] = ncols_byte;
    }
    let mut ticks = 0u32;
    for (row_idx, input) in input_rows.iter().enumerate() {
        ex.tick(&mut ticks)?;
        if input.len() != expected_input_len {
            return Ok(None);
        }
        let row_start = vals.len();
        let tup_start = if use_prefix {
            vals.extend_from_slice(&prefix_buf[..prefix_len]);
            row_start + row_hdr.len()
        } else {
            vals.extend_from_slice(row_hdr);
            let ts = vals.len();
            vals.push(0x01);
            if ncols_is_small {
                vals.push(ncols_byte);
            } else {
                put_varint(&mut vals, ncols as u64);
            }
            ts
        };
        let mut has_null = false;
        let mut data = 0usize;
        for col_plan in &plan {
            match *col_plan {
                PlainCol::Null => {
                    vals.push(0x00);
                    has_null = true;
                }
                PlainCol::InputBool(idx) => match input[idx] {
                    Datum::Bool(b) => {
                        vals.push(if b { 0x02 } else { 0x01 });
                        data += 1;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputInt2(idx) => match input[idx] {
                    Datum::Int2(v) => {
                        vals.push(0x03);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(2) + 2;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputInt4(idx) => match input[idx] {
                    Datum::Int4(v) => {
                        vals.push(0x04);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(4) + 4;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputOid(idx) => match input[idx] {
                    Datum::Oid(v) => {
                        vals.push(0x15);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(4) + 4;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputInt8(idx) => match input[idx] {
                    Datum::Int8(v) => {
                        vals.push(0x05);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(8) + 8;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputText(idx) => match &input[idx] {
                    Datum::Text(s) if s.len() <= 126 => {
                        let slen = s.len();
                        vals.push(0x09);
                        vals.push(slen as u8);
                        vals.extend_from_slice(s.as_bytes());
                        data += 1 + slen;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::Const { ref bytes, len, align, data_len } => {
                    vals.extend_from_slice(&bytes[..len as usize]);
                    data = data.next_multiple_of(align) + data_len;
                }
                PlainCol::ConstText(def_idx) => {
                    let BulkDefault::Const(_, Datum::Text(ref s)) = defaults[def_idx] else {
                        return Ok(None);
                    };
                    let slen = s.len();
                    vals.push(0x09);
                    vals.push(slen as u8);
                    vals.extend_from_slice(s.as_bytes());
                    data += 1 + slen;
                }
                PlainCol::SeqInt2(sb_idx) => {
                    let v = seq_batches[sb_idx].2[row_idx] as i16;
                    vals.push(0x03);
                    vals.extend_from_slice(&v.to_le_bytes());
                    data = data.next_multiple_of(2) + 2;
                }
                PlainCol::SeqInt4(sb_idx) => {
                    let v = seq_batches[sb_idx].2[row_idx] as i32;
                    vals.push(0x04);
                    vals.extend_from_slice(&v.to_le_bytes());
                    data = data.next_multiple_of(4) + 4;
                }
                PlainCol::SeqInt8(sb_idx) => {
                    let v = seq_batches[sb_idx].2[row_idx];
                    vals.push(0x05);
                    vals.extend_from_slice(&v.to_le_bytes());
                    data = data.next_multiple_of(8) + 8;
                }
            }
            if data > 2032 {
                vals.truncate(row_start);
                return Ok(None);
            }
        }
        let tlen = vals.len() - tup_start;
        if tlen >= toast::MAYBE_LONG {
            vals.truncate(row_start);
            return Ok(None);
        }
        let size = (if has_null { hdr_with_null } else { hdr_no_null }) + data;
        if size > 2032 {
            vals.truncate(row_start);
            return Ok(None);
        }
        let Ok(end) = u32::try_from(vals.len()) else {
            return Ok(None);
        };
        sizes.push(size as u32);
        offsets.push(end);
    }
    Ok(Some((sizes, offsets, vals)))
}

fn fill_row_buf(
    td: &TableDesc,
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input: &[Datum],
    row_idx: usize,
    row_buf: &mut [Datum],
) {
    for (slot, &src) in sources.iter().enumerate() {
        row_buf[slot] = match src {
            SlotSource::Null => Datum::Null,
            SlotSource::Input(in_idx) => input[in_idx].clone(),
            SlotSource::Const(def_idx) => match &defaults[def_idx] {
                BulkDefault::Const(_, v) => v.clone(),
                BulkDefault::Nextval { .. } => Datum::Null,
            },
            SlotSource::Seq(sb_idx) => {
                let (_, ty, ref vals) = seq_batches[sb_idx];
                let v = vals[row_idx];
                match ty.oid {
                    oids::INT4 => Datum::Int4(v as i32),
                    oids::INT2 => Datum::Int2(v as i16),
                    _ => Datum::Int8(v),
                }
            }
        };
        if td.cols[slot].dropped {
            row_buf[slot] = Datum::Null;
        }
    }
}

/// Build a validated ascending run for one plain B-tree index directly from `sources` without
/// materializing per-row `Vec<Datum>` buffers.
#[allow(clippy::too_many_arguments)]
fn build_bulk_index_run_sources(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    new_rows: &[(u64, u64, bool)],
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input_rows: &[Vec<Datum>],
    existing_max: Option<&[u8]>,
) -> Result<Option<BuiltIndexRun>> {
    idx.check_usable()?;
    let n = input_rows.len();
    let oid_bytes = index_key::index_prefix(idx.oid);
    if idx.unique && idx.keys.len() == 1 && idx.key_cols.len() == 1 {
        let kc = idx.key_cols[0];
        let col_slot = match idx.keys[0].column {
            Some(a) if a >= 1 => a as usize - 1,
            _ => return Ok(None),
        };
        let Some(&src) = sources.get(col_slot) else {
            return Ok(None);
        };
        if kc.ty.oid == oids::INT4 || kc.ty.oid == oids::OID {
            let is_oid = kc.ty.oid == oids::OID;
            let key_len = 4 + 1 + 4;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut entry = [0u8; 17];
            entry[..4].copy_from_slice(&oid_bytes);
            entry[4] = 0x80;
            let mut prev_okey: Option<u32> = None;
            let flip = if kc.desc { u32::MAX } else { 0 };
            let sign = if is_oid { 0u32 } else { 0x8000_0000u32 };
            if let SlotSource::Seq(sb_idx) = src {
                if is_oid {
                    return Ok(None);
                }
                let (_, ty, ref vals) = seq_batches[sb_idx];
                if ty.oid != oids::INT4 {
                    return Ok(None);
                }
                for (i, &raw_i64) in vals.iter().enumerate() {
                    let okey = ((raw_i64 as i32 as u32) ^ sign) ^ flip;
                    entry[5..9].copy_from_slice(&okey.to_be_bytes());
                    if i == 0
                        && let Some(max_k) = existing_max
                        && &entry[..9] <= max_k
                    {
                        return Ok(None);
                    }
                    if let Some(prev) = prev_okey
                        && okey <= prev
                    {
                        return Ok(None);
                    }
                    prev_okey = Some(okey);
                    entry[9..17].copy_from_slice(&new_rows[i].0.to_be_bytes());
                    bytes.extend_from_slice(&entry);
                }
                return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
            }
            for (i, input) in input_rows.iter().enumerate() {
                let raw: u32 = match src {
                    SlotSource::Input(in_idx) => match input[in_idx] {
                        Datum::Int4(v) if !is_oid => v as u32,
                        Datum::Oid(v) if is_oid => v,
                        _ => return Ok(None),
                    },
                    SlotSource::Const(def_idx) => match defaults[def_idx] {
                        BulkDefault::Const(_, Datum::Int4(v)) if !is_oid => v as u32,
                        BulkDefault::Const(_, Datum::Oid(v)) if is_oid => v,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                let okey = (raw ^ sign) ^ flip;
                entry[5..9].copy_from_slice(&okey.to_be_bytes());
                if i == 0
                    && let Some(max_k) = existing_max
                    && &entry[..9] <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_okey
                    && okey <= prev
                {
                    return Ok(None);
                }
                prev_okey = Some(okey);
                entry[9..17].copy_from_slice(&new_rows[i].0.to_be_bytes());
                bytes.extend_from_slice(&entry);
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
        if kc.ty.oid == oids::INT8 {
            let key_len = 4 + 1 + 8;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut entry = [0u8; 21];
            entry[..4].copy_from_slice(&oid_bytes);
            entry[4] = 0x80;
            let mut prev_okey: Option<u64> = None;
            let flip = if kc.desc { u64::MAX } else { 0 };
            if let SlotSource::Seq(sb_idx) = src {
                let (_, ty, ref vals) = seq_batches[sb_idx];
                if ty.oid != oids::INT8 {
                    return Ok(None);
                }
                for (i, &raw) in vals.iter().enumerate() {
                    let okey = ((raw as u64) ^ 0x8000_0000_0000_0000) ^ flip;
                    entry[5..13].copy_from_slice(&okey.to_be_bytes());
                    if i == 0
                        && let Some(max_k) = existing_max
                        && &entry[..13] <= max_k
                    {
                        return Ok(None);
                    }
                    if let Some(prev) = prev_okey
                        && okey <= prev
                    {
                        return Ok(None);
                    }
                    prev_okey = Some(okey);
                    entry[13..21].copy_from_slice(&new_rows[i].0.to_be_bytes());
                    bytes.extend_from_slice(&entry);
                }
                return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
            }
            for (i, input) in input_rows.iter().enumerate() {
                let raw: i64 = match src {
                    SlotSource::Input(in_idx) => match input[in_idx] {
                        Datum::Int8(v) => v,
                        _ => return Ok(None),
                    },
                    SlotSource::Const(def_idx) => match defaults[def_idx] {
                        BulkDefault::Const(_, Datum::Int8(v)) => v,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                let okey = ((raw as u64) ^ 0x8000_0000_0000_0000) ^ flip;
                entry[5..13].copy_from_slice(&okey.to_be_bytes());
                if i == 0
                    && let Some(max_k) = existing_max
                    && &entry[..13] <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_okey
                    && okey <= prev
                {
                    return Ok(None);
                }
                prev_okey = Some(okey);
                entry[13..21].copy_from_slice(&new_rows[i].0.to_be_bytes());
                bytes.extend_from_slice(&entry);
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
    }
    let mut row_buf = vec![Datum::Null; td.ncols()];
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
    let mut ascending = true;
    for (i, input) in input_rows.iter().enumerate() {
        fill_row_buf(td, sources, defaults, seq_batches, input, i, &mut row_buf);
        let rowid = new_rows[i].0;
        let Some(e) = index_key::make_entry(ex, idx, rowid, &row_buf)? else {
            return Ok(None);
        };
        if idx.unique && e.probe.is_none() {
            return Ok(None);
        }
        e.check_size(ex, idx, rowid, &row_buf)?;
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
    Ok(Some(BuiltIndexRun::Pairs(pairs)))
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
        || !ex.txn().can_bulk_insert()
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

fn reserve_seq_batch_counted(
    ex: &mut Executor,
    seq_oid: Oid,
    params: &pgarbor_core::SequenceParams,
    is_temp: bool,
    n: usize,
) -> Result<Option<Vec<i64>>> {
    let prev_temp = ex.txn().set_temp_writes(is_temp);
    let reserved = ex.txn().reserve_sequence_batch(seq_oid, params, n);
    ex.txn().set_temp_writes(prev_temp);
    if let Ok(Some(vals)) = &reserved
        && let Ok(hits) = i64::try_from(vals.len())
    {
        crate::session_fns::record_seq_io_n(ex, seq_oid, hits);
    }
    reserved
}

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
    if n < BULK_INSERT_MIN || crate::ddl_repl::has_logical_slots(ex) {
        return Ok(None);
    }
    // Check concurrent key locks on the table and every index prefix before touching sequences.
    if td.indexes.len() < 8 {
        let mut prefix_bufs = [[0u8; 4]; 8];
        let mut prefix_refs: [&[u8]; 8] = [&[]; 8];
        prefix_bufs[0] = td.oid.to_be_bytes();
        for (i, idx) in td.indexes.iter().enumerate() {
            prefix_bufs[i + 1] = index_key::index_prefix(idx.oid);
        }
        let n_prefixes = 1 + td.indexes.len();
        for i in 0..n_prefixes {
            prefix_refs[i] = &prefix_bufs[i];
        }
        if ex.txn().has_other_key_locks_with_prefixes(&prefix_refs[..n_prefixes]) {
            return Ok(None);
        }
    } else {
        let mut prefix_bufs: Vec<[u8; 4]> = Vec::with_capacity(1 + td.indexes.len());
        prefix_bufs.push(td.oid.to_be_bytes());
        for idx in &td.indexes {
            prefix_bufs.push(index_key::index_prefix(idx.oid));
        }
        let prefix_refs: Vec<&[u8]> = prefix_bufs.iter().map(|b| &b[..]).collect();
        if ex.txn().has_other_key_locks_with_prefixes(&prefix_refs) {
            return Ok(None);
        }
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
                defaults.push(BulkDefault::Nextval { slot, seq_oid, target_ty });
            }
        }
    }

    // Check input widths and validate NOT NULL on supplied/const columns in one pass before
    // burning sequence values. Use inline stack masks for tables up to 64 columns.
    let ncols = td.ncols();
    let mut supplied_stack = [false; 64];
    let mut seq_stack = [false; 64];
    let mut supplied_heap = Vec::new();
    let mut seq_heap = Vec::new();
    let (supplied_mask, seq_mask): (&mut [bool], &mut [bool]) = if ncols <= 64 {
        (&mut supplied_stack[..ncols], &mut seq_stack[..ncols])
    } else {
        supplied_heap.resize(ncols, false);
        seq_heap.resize(ncols, false);
        (&mut supplied_heap[..], &mut seq_heap[..])
    };
    for &slot in &col_slots {
        supplied_mask[slot] = true;
    }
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
    let need_null_check = col_slots
        .iter()
        .any(|&slot| !td.cols[slot].dropped && td.cols[slot].not_null && !seq_mask[slot]);
    let expected_len = col_slots.len();
    let has_nextval = defaults.iter().any(|d| matches!(d, BulkDefault::Nextval { .. }));
    if need_null_check {
        for input in input_rows.iter() {
            if input.len() != expected_len {
                return Ok(None);
            }
            for (&slot, v) in col_slots.iter().zip(input.iter()) {
                if v.is_null() && !td.cols[slot].dropped && td.cols[slot].not_null && !seq_mask[slot] {
                    return Ok(None);
                }
            }
        }
    } else if has_nextval {
        for input in input_rows.iter() {
            if input.len() != expected_len {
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
        let reserved = reserve_seq_batch_counted(ex, *seq_oid, &params, is_temp, n);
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

    // Zero-row-allocation, zero-tuple-copy fast path: for plain scalar batches, encode the common
    // in-place `RowHeader` + tuple v1 bytes straight into the final contiguous `vals` buffer while
    // computing physical `sizes` and `val_offsets` in one pass. When rows are allocated in-place
    // (`!moved && slot == rowid`), `vals` and `val_offsets` are handed straight to
    // `put_sorted_packed` with zero secondary copy.
    let slot_sources = build_slot_sources(td, &col_slots, &defaults, &seq_batches);
    let cid = ex.output_command()?;
    let xmin = ex.txn().write_xid();
    let mut hdr_vec = Vec::with_capacity(16);
    RowHeader::new(xmin, cid, 1).encode_with(1, &[], &mut hdr_vec);
    if let Some((sizes, val_offsets, vals)) =
        try_encode_plain_vals(ex, td, &slot_sources, &defaults, &seq_batches, input_rows, &hdr_vec, expected_len)?
    {
        let new = ex.txn().alloc_rows(td.oid, &sizes, td.fill_reserve)?;
        if new.rows.len() != n {
            return Err(PgError::internal(format!(
                "row id allocation for table {} returned {} ids instead of {}",
                td.oid,
                new.rows.len(),
                n
            )));
        }
        // Fuse ascending-rowid and in-place checks into a single pass over `new.rows`.
        let mut all_ascending_rowids = true;
        let mut all_in_place = true;
        let mut prev_rowid: Option<u64> = None;
        for &(rowid, slot, moved) in &new.rows {
            if let Some(prev) = prev_rowid
                && rowid <= prev {
                    all_ascending_rowids = false;
                }
            prev_rowid = Some(rowid);
            if moved || slot != rowid {
                all_in_place = false;
            }
            if !all_ascending_rowids && !all_in_place {
                break;
            }
        }
        let mut index_runs: Option<Vec<BuiltIndexRun>> = if all_ascending_rowids {
            let mut runs = Vec::with_capacity(td.indexes.len());
            let mut ok = true;
            for (idx_pos, idx) in td.indexes.iter().enumerate() {
                match build_bulk_index_run_sources(
                    ex,
                    td,
                    idx,
                    &new.rows,
                    &slot_sources,
                    &defaults,
                    &seq_batches,
                    input_rows,
                    existing_maxes[idx_pos].as_deref(),
                )? {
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
        if let Some(runs) = index_runs.take() {
            let first_vlen = (val_offsets[1] - val_offsets[0]) as usize;
            let all_same_vlen = val_offsets.windows(2).all(|w| (w[1] - w[0]) as usize == first_vlen);
            let oid_be = td.oid.to_be_bytes();
            let mut kbuf = [0u8; 12];
            kbuf[..4].copy_from_slice(&oid_be);
            if all_in_place && all_same_vlen {
                let stride = 12 + first_vlen;
                let mut bytes = Vec::with_capacity(n * stride);
                for (i, &(rowid, _, _)) in new.rows.iter().enumerate() {
                    let v_lo = val_offsets[i] as usize;
                    kbuf[4..12].copy_from_slice(&rowid.to_be_bytes());
                    bytes.extend_from_slice(&kbuf);
                    bytes.extend_from_slice(&vals[v_lo..v_lo + first_vlen]);
                }
                ex.txn().put_sorted_fixed(12, first_vlen, bytes)?;
            } else if all_in_place && u32::try_from(n.saturating_mul(12)).is_ok() {
                let mut keys: Vec<u8> = Vec::with_capacity(n * 12);
                for &(rowid, _, _) in &new.rows {
                    kbuf[4..12].copy_from_slice(&rowid.to_be_bytes());
                    keys.extend_from_slice(&kbuf);
                }
                let key_offsets: Vec<u32> = (0..=n as u32).map(|i| i * 12).collect();
                ex.txn().put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
            } else {
                // Rare path: one or more rows were moved/reused slots; rewrite each row with its
                // specific RowHeader while slicing tuple bytes out of `vals`.
                let hdr_len = hdr_vec.len();
                let mut keys: Vec<u8> = Vec::with_capacity(n * 12);
                let mut out_vals: Vec<u8> = Vec::with_capacity(vals.len() + n * 4);
                let mut key_offsets: Vec<u32> = Vec::with_capacity(n + 1);
                let mut out_val_offsets: Vec<u32> = Vec::with_capacity(n + 1);
                key_offsets.push(0);
                out_val_offsets.push(0);
                let mut use_packed = true;
                for (i, &(rowid, slot, moved)) in new.rows.iter().enumerate() {
                    kbuf[4..12].copy_from_slice(&rowid.to_be_bytes());
                    keys.extend_from_slice(&kbuf);
                    let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                    header.encode_with(rowid, &[], &mut out_vals);
                    let t_lo = val_offsets[i] as usize + hdr_len;
                    let t_hi = val_offsets[i + 1] as usize;
                    out_vals.extend_from_slice(&vals[t_lo..t_hi]);
                    let (Ok(ko), Ok(vo)) = (u32::try_from(keys.len()), u32::try_from(out_vals.len())) else {
                        use_packed = false;
                        break;
                    };
                    key_offsets.push(ko);
                    out_val_offsets.push(vo);
                }
                if use_packed {
                    ex.txn().put_sorted_packed(key_offsets, out_val_offsets, keys, out_vals)?;
                } else {
                    let mut heap_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
                    for (i, &(rowid, slot, moved)) in new.rows.iter().enumerate() {
                        let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                        let t_lo = val_offsets[i] as usize + hdr_len;
                        let t_hi = val_offsets[i + 1] as usize;
                        let mut val = Vec::with_capacity(t_hi - t_lo + 8);
                        header.encode_with(rowid, &[], &mut val);
                        val.extend_from_slice(&vals[t_lo..t_hi]);
                        heap_entries.push((rowstore::row_key(td.oid, rowid).to_vec(), val));
                    }
                    ex.txn().put_sorted_fresh(heap_entries)?;
                }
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
            return Ok(Some(n as u64));
        }
        // Index validation rejected the fast path: replay assembled rows using the already-allocated
        // rowids/slots so neither sequence values nor page-space allocations are consumed twice.
        let owned_inputs = std::mem::take(input_rows);
        let rows = assemble_rows_with_seqs(td, &col_slots, &defaults, &seq_batches, owned_inputs)?;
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
    }

    // General path (non-plain types, long/TOAST rows, or fast-defaulted/stamped values).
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
        for (&slot, v) in col_slots.iter().zip(input) {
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
        let Some(row) = crate::triggers::before_row_computing(ex.cx, td, TriggerEvent::Insert, None, input.to_vec(), &[])? else {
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

    #[test]
    fn plain_vals_encoder_matches_encode_row_and_tuple_len() {
        let mut text_col = col(2, "b", false);
        text_col.ty = TypeId::TEXT;
        let mut oid_col = col(3, "c", false);
        oid_col.ty = TypeId::OID;
        let td = table(vec![col(1, "a", false), text_col, oid_col]);
        let defaults = vec![BulkDefault::Const(2, Datum::Oid(42))];
        let seq_batches = vec![(0usize, TypeId::INT4, vec![10i64, 11i64])];
        let inputs = vec![vec![Datum::Text("hi".into())], vec![Datum::Null]];
        let sources = build_slot_sources(&td, &[1], &defaults, &seq_batches);
        let mut hdr = Vec::new();
        RowHeader::new(7, 1, 1).encode_with(1, &[], &mut hdr);
        with_executor(|ex| {
            let (sizes, offsets, vals) =
                try_encode_plain_vals(ex, &td, &sources, &defaults, &seq_batches, &inputs, &hdr, 1)
                    .unwrap()
                    .expect("plain vals should apply");
            let assembled = assemble_rows_with_seqs(&td, &[1], &defaults, &seq_batches, inputs).unwrap();
            for (i, row) in assembled.iter().enumerate() {
                let got_entry = &vals[offsets[i] as usize..offsets[i + 1] as usize];
                assert_eq!(&got_entry[..hdr.len()], hdr.as_slice());
                assert_eq!(&got_entry[hdr.len()..], rowstore::encode_row(&td, row).unwrap().as_slice());
                assert_eq!(sizes[i], row_size::tuple_len(ex, &td, row).unwrap());
            }
        });
    }

    #[test]
    fn can_bulk_insert_uses_txn_can_bulk_insert_not_can_bulk_write() {
        struct BulkFlagTxn {
            inner: MemTxn,
            allow_write: bool,
            allow_insert: bool,
        }
        impl pgarbor_common::KvRead for BulkFlagTxn {
            fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> { self.inner.get(key) }
            fn scan<'a>(&'a self, l: Bound<&[u8]>, u: Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> { self.inner.scan(l, u) }
            fn scan_rev<'a>(&'a self, l: Bound<&[u8]>, u: Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> { self.inner.scan_rev(l, u) }
        }
        impl pgarbor_common::KvWrite for BulkFlagTxn {
            fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> { self.inner.put(key, value) }
            fn delete(&mut self, key: &[u8]) -> Result<bool> { self.inner.delete(key) }
        }
        impl crate::txn::ExecTxn for BulkFlagTxn {
            fn txn_id(&self) -> u64 { self.inner.txn_id() }
            fn isolation(&self) -> pgarbor_core::IsolationLevel { self.inner.isolation() }
            fn is_read_only(&self) -> bool { self.inner.is_read_only() }
            fn check_interrupts(&self) -> Result<()> { self.inner.check_interrupts() }
            fn check_writable(&self, cmd: &str) -> Result<()> { self.inner.check_writable(cmd) }
            fn alloc_rowids(&mut self, relid: pgarbor_common::RelId, n: u64) -> Result<std::ops::Range<u64>> { self.inner.alloc_rowids(relid, n) }
            fn alloc_slots(&mut self, relid: pgarbor_common::RelId, n: u64) -> Result<std::ops::Range<u64>> { self.inner.alloc_slots(relid, n) }
            fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()> { self.inner.put_fresh(key, value) }
            fn lock_current(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<crate::txn::LatestRead> { self.inner.lock_current(key, mode, policy) }
            fn pending_list(&mut self, index: Oid, change: &mut dyn FnMut(&mut pgarbor_core::PendingList)) { self.inner.pending_list(index, change) }
            fn lock_relation(&mut self, relid: pgarbor_common::RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> { self.inner.lock_relation(relid, mode, policy) }
            fn unlock_relation(&mut self, relid: pgarbor_common::RelId, mode: LockMode) -> Result<()> { self.inner.unlock_relation(relid, mode) }
            fn lock_relation_session(&mut self, relid: pgarbor_common::RelId, mode: LockMode) -> Result<()> { self.inner.lock_relation_session(relid, mode) }
            fn unlock_relation_session(&mut self, relid: pgarbor_common::RelId, mode: LockMode) -> Result<()> { self.inner.unlock_relation_session(relid, mode) }
            fn lock_ddl(&mut self) -> Result<()> { self.inner.lock_ddl() }
            fn try_lock_ddl(&mut self, shared: bool) -> Result<bool> { self.inner.try_lock_ddl(shared) }
            fn lock_shared_ddl(&mut self) -> Result<()> { self.inner.lock_shared_ddl() }
            fn create_database(&mut self, oid: Oid, source: pgarbor_core::txn::DatabaseSource) -> Result<()> { self.inner.create_database(oid, source) }
            fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()> { self.inner.drop_database(oid, name, force) }
            fn other_database_session_roles(&self, oid: Oid) -> Vec<Oid> { self.inner.other_database_session_roles(oid) }
            fn ensure_rewrite_snapshot(&mut self, tables: &[pgarbor_common::RelId]) -> Result<()> { self.inner.ensure_rewrite_snapshot(tables) }
            fn require_unused_database(&self, oid: Oid, name: &str) -> Result<()> { self.inner.require_unused_database(oid, name) }
            fn committed_database(&self, oid: Oid) -> Result<Option<Box<dyn pgarbor_common::KvRead>>> { self.inner.committed_database(oid) }
            fn advisory_lock(&mut self, k: pgarbor_core::locks::AdvisoryKey, m: pgarbor_core::locks::AdvisoryMode, s: pgarbor_core::locks::AdvisoryScope, w: bool) -> Result<bool> { self.inner.advisory_lock(k, m, s, w) }
            fn advisory_unlock(&mut self, k: pgarbor_core::locks::AdvisoryKey, m: pgarbor_core::locks::AdvisoryMode) -> Result<pgarbor_core::locks::UnlockResult> { self.inner.advisory_unlock(k, m) }
            fn advisory_unlock_all(&mut self) -> Result<()> { self.inner.advisory_unlock_all() }
            fn alloc_oid(&mut self, seed: &dyn Fn(&dyn pgarbor_common::KvRead) -> Result<Oid>) -> Result<Oid> { self.inner.alloc_oid(seed) }
            fn next_attribute_version(&mut self, above: u64) -> Result<u64> { self.inner.next_attribute_version(above) }
            fn seq_nextval(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams) -> Result<i64> { self.inner.seq_nextval(r, p) }
            fn seq_setval(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams, v: i64, c: bool) -> Result<i64> { self.inner.seq_setval(r, p, v, c) }
            fn seq_currval(&self, r: pgarbor_common::RelId, n: &str) -> Result<i64> { self.inner.seq_currval(r, n) }
            fn seq_lastval(&self) -> Result<(pgarbor_common::RelId, i64)> { self.inner.seq_lastval() }
            fn seq_state(&self, r: pgarbor_common::RelId) -> Result<pgarbor_core::sequence::SequenceState> { self.inner.seq_state(r) }
            fn seq_create(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams) -> Result<()> { self.inner.seq_create(r, p) }
            fn seq_restart(&mut self, r: pgarbor_common::RelId, v: i64) -> Result<()> { self.inner.seq_restart(r, v) }
            fn seq_drop(&mut self, r: pgarbor_common::RelId) -> Result<()> { self.inner.seq_drop(r) }
            fn can_bulk_write(&mut self) -> bool { self.allow_write }
            fn can_bulk_insert(&mut self) -> bool { self.allow_insert }
        }

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let rel_spec = pgarbor_catalog::ddl::spec::CreateTableSpec {
            namespace: 2200,
            name: "bulk_flag_t".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![pgarbor_catalog::ddl::spec::ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&rel_spec).map(|_| ())).unwrap();
        let oid = env.snapshot().user_relations().find(|r| r.name == "bulk_flag_t").unwrap().oid;
        let td = table(vec![col(1, "a", false)]);
        let td = TableDesc { oid, ..td };
        let spec = InsertSpec { columns: vec![1], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };

        let check = |allow_write, allow_insert| -> bool {
            let mut txn = BulkFlagTxn { inner: MemTxn::new(), allow_write, allow_insert };
            let cell = Cell::new(1u128);
            let guc = NoGuc;
            let services = NoServices;
            let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &cell, 0, 0);
            let mut cx = ExecContext::new(&mut txn, se);
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, &mut cx);
            can_bulk_insert(&mut ex, &td, &spec, true, true, true).unwrap()
        };
        assert!(check(false, true), "can_bulk_insert must allow bulk insert when only attempt logging disables can_bulk_write");
        assert!(!check(true, false), "can_bulk_insert must deny bulk insert when txn.can_bulk_insert() is false");
    }

    #[test]
    fn int4_text_vals_encoder_matches_encode_row_and_tuple_len() {
        let mut text_col = col(2, "val", false);
        text_col.ty = TypeId::TEXT;
        let td = table(vec![col(1, "id", false), text_col]);
        let inputs = vec![
            vec![Datum::Int4(1), Datum::Text("v1".into())],
            vec![Datum::Int4(2), Datum::Null],
            vec![Datum::Null, Datum::Text("hello".into())],
            vec![Datum::Null, Datum::Null],
        ];
        let sources = build_slot_sources(&td, &[0, 1], &[], &[]);
        let mut hdr = Vec::new();
        RowHeader::new(9, 1, 1).encode_with(1, &[], &mut hdr);
        with_executor(|ex| {
            let (sizes, offsets, vals) =
                try_encode_plain_vals(ex, &td, &sources, &[], &[], &inputs, &hdr, 2)
                    .unwrap()
                    .expect("int4+text fast encoder should apply");
            for (i, row) in inputs.iter().enumerate() {
                let got_entry = &vals[offsets[i] as usize..offsets[i + 1] as usize];
                assert_eq!(&got_entry[..hdr.len()], hdr.as_slice());
                assert_eq!(&got_entry[hdr.len()..], rowstore::encode_row(&td, row).unwrap().as_slice());
                assert_eq!(sizes[i], row_size::tuple_len(ex, &td, row).unwrap());
            }
        });
    }
}
