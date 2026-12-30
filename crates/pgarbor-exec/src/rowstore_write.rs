//! Heap row writes, point reads, storage rewrite/move, and deletion.
use std::ops::Bound;

use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{LongValue, Oid, PgError, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_types::Datum;

use crate::row_order;
use crate::row_size::tuple_len;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::toast;
use crate::txn::kv_scan_vec;

use super::{
    decode_row, decode_tuple, decode_tuple_into, encode_for_storage, encode_plain_datum_and_size, put_varint, row_key,
    rowid_of_key, stored, ScratchBuf, SCAN_BATCH,
};

const HEADER_RESERVE: usize = 48;

/// Single-pass encoder + physical size calculator for plain short scalar rows.
/// Appends tuple v1 bytes directly into `out` and returns `Some(size)` (matching `encode_row` v1
/// and `row_size::tuple_len` byte-for-byte, guaranteeing no TOAST and no composite stamps).
/// Returns `None` (leaving `out` truncated to its starting length) on any error condition or
/// non-plain datum so callers fall back cleanly to the general path.
pub(super) fn encode_plain_row_to_buf(td: &TableDesc, row: &[Datum], out: &mut Vec<u8>) -> Option<u32> {
    use pgarbor_types::physical::{max_align, TUPLE_HEADER};
    let ncols = td.ncols();
    if row.len() != ncols {
        return None;
    }
    let start = out.len();
    out.push(0x01);
    put_varint(out, ncols as u64);
    let mut has_null = false;
    let mut data = 0usize;
    for (col, d) in td.cols.iter().zip(row.iter()) {
        if col.dropped && !matches!(d, Datum::Null) {
            out.truncate(start);
            return None;
        }
        if !encode_plain_datum_and_size(d, col.ty.oid, col.storage, out, &mut has_null, &mut data) {
            out.truncate(start);
            return None;
        }
        if data > 2032 {
            out.truncate(start);
            return None;
        }
    }
    if out.len() - start >= toast::MAYBE_LONG {
        out.truncate(start);
        return None;
    }
    let bitmap = if has_null { ncols.div_ceil(8) } else { 0 };
    let size = max_align(TUPLE_HEADER + bitmap) + data;
    if size > 2032 {
        out.truncate(start);
        return None;
    }
    Some(size as u32)
}

/// Pre-allocated placement metadata for [`put_plain_heap`].
struct AllocatedRow {
    rowid: u64,
    slot: u64,
    moved: bool,
    cid: u32,
}

/// Write a pre-encoded plain tuple stored at `scratch.0[HEADER_RESERVE..tuple_end]` (no TOAST,
/// no stamps) by encoding the `RowHeader` directly in front of it with zero extra allocation or
/// tuple copy.
fn put_plain_heap(
    ex: &mut Executor,
    td: &TableDesc,
    alloc: AllocatedRow,
    scratch: &mut Vec<u8>,
    tuple_end: usize,
) -> Result<()> {
    let AllocatedRow { rowid, slot, moved, cid } = alloc;
    let header = RowHeader { moved, ..RowHeader::new(ex.txn().write_xid(), cid, slot) };
    header.encode_with(rowid, &[], scratch);
    let hdr_len = scratch.len() - tuple_end;
    if hdr_len <= HEADER_RESERVE {
        let start = HEADER_RESERVE - hdr_len;
        scratch.copy_within(tuple_end..tuple_end + hdr_len, start);
        ex.txn().put_fresh(&row_key(td.oid, rowid), &scratch[start..tuple_end])?;
    } else {
        let hdr = scratch[tuple_end..].to_vec();
        let mut value = Vec::with_capacity(hdr.len() + (tuple_end - HEADER_RESERVE));
        value.extend_from_slice(&hdr);
        value.extend_from_slice(&scratch[HEADER_RESERVE..tuple_end]);
        ex.txn().put_fresh(&row_key(td.oid, rowid), &value)?;
    }
    if moved {
        row_order::place(ex.cx, td.oid, rowid, &header)?;
    }
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Insert a NEW row: allocate a rowid, `put_fresh` the key. Returns the rowid. Does NOT touch
/// indexes, constraints or foreign keys (`dml_insert` orchestrates those).
pub fn insert_heap(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<u64> {
    // Encode first so that a malformed row burns no row id.
    let mut scratch = ScratchBuf::take();
    if scratch.0.len() < HEADER_RESERVE {
        scratch.0.resize(HEADER_RESERVE, 0);
    } else {
        scratch.0.truncate(HEADER_RESERVE);
    }
    if let Some(size) = encode_plain_row_to_buf(td, row, &mut scratch.0) {
        let tuple_end = scratch.0.len();
        let cid = ex.output_command()?;
        let new = ex.txn().alloc_rows(td.oid, &[size], td.fill_reserve)?;
        let &(rowid, slot, moved) = new.rows.first().ok_or_else(|| PgError::internal("no row id was allocated"))?;
        put_plain_heap(ex, td, AllocatedRow { rowid, slot, moved, cid }, &mut scratch.0, tuple_end)?;
        return Ok(rowid);
    }
    drop(scratch);
    let tuple = encode_for_storage(ex, td, row)?;
    let values = toast::long_values(ex, td, row, tuple.len(), None, &[])?;
    let cid = ex.output_command()?;
    let size = tuple_len(ex, td, row)?;
    let new = ex.txn().alloc_rows(td.oid, &[size], td.fill_reserve)?;
    let &(rowid, slot, moved) = new.rows.first().ok_or_else(|| PgError::internal("no row id was allocated"))?;
    let header = RowHeader { moved, ..RowHeader::new(ex.txn().write_xid(), cid, slot) };
    ex.txn().put_fresh(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
    if moved {
        row_order::place(ex.cx, td.oid, rowid, &header)?;
    }
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(rowid)
}

/// Insert a NEW row using an already-allocated `(rowid, slot, moved)` tuple from `alloc_rows`.
pub(crate) fn insert_heap_allocated(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    rowid: u64,
    slot: u64,
    moved: bool,
) -> Result<()> {
    let mut scratch = ScratchBuf::take();
    if scratch.0.len() < HEADER_RESERVE {
        scratch.0.resize(HEADER_RESERVE, 0);
    } else {
        scratch.0.truncate(HEADER_RESERVE);
    }
    if encode_plain_row_to_buf(td, row, &mut scratch.0).is_some() {
        let tuple_end = scratch.0.len();
        let cid = ex.output_command()?;
        return put_plain_heap(ex, td, AllocatedRow { rowid, slot, moved, cid }, &mut scratch.0, tuple_end);
    }
    drop(scratch);
    let tuple = encode_for_storage(ex, td, row)?;
    let values = toast::long_values(ex, td, row, tuple.len(), None, &[])?;
    let cid = ex.output_command()?;
    let header = RowHeader { moved, ..RowHeader::new(ex.txn().write_xid(), cid, slot) };
    ex.txn().put_fresh(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
    if moved {
        row_order::place(ex.cx, td.oid, rowid, &header)?;
    }
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Insert many rows with ONE `alloc_rowids(n)` call (COPY, INSERT..SELECT). Returns the rowids.
pub fn insert_heap_batch(ex: &mut Executor, td: &TableDesc, rows: &[Vec<Datum>]) -> Result<Vec<u64>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    // Encode everything first so that a malformed row burns no row ids.
    let mut values: Vec<Vec<u8>> = Vec::with_capacity(rows.len());
    for row in rows {
        values.push(encode_for_storage(ex, td, row)?);
    }
    let mut sizes = Vec::with_capacity(rows.len());
    for row in rows {
        sizes.push(tuple_len(ex, td, row)?);
    }
    let cid = ex.output_command()?;
    let new = ex.txn().alloc_rows(td.oid, &sizes, td.fill_reserve)?;
    let xmin = ex.txn().write_xid();
    if new.rows.len() != rows.len() {
        return Err(PgError::internal(format!(
            "row id allocation for table {} returned {} ids instead of {}",
            td.oid,
            new.rows.len(),
            rows.len()
        )));
    }
    let mut ids: Vec<u64> = Vec::with_capacity(rows.len());
    for (i, value) in values.iter().enumerate() {
        if i > 0 && i % 1024 == 0 {
            ex.check_interrupts()?;
        }
        let (rowid, slot, moved) = new.rows[i];
        let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
        let long = toast::long_values(ex, td, &rows[i], value.len(), None, &[])?;
        ex.txn().put_fresh(&row_key(td.oid, rowid), &stored(&header, rowid, &long, value))?;
        row_order::place(ex.cx, td.oid, rowid, &header)?;
        ids.push(rowid);
    }
    Ok(ids)
}

/// The header of the row's version in the transaction view, `None` for an absent row.
fn current_version(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<Option<RowHeader>> {
    if let Some(header) = ex.rt.versions.latest(relid, rowid) {
        return Ok(Some(header));
    }
    let value = ex.txn().get(&row_key(relid, rowid))?;
    value.map(|v| RowHeader::split(rowid, &v).map(|(header, _)| header)).transpose()
}

/// Read one row through the transaction view (own writes visible). `None` if absent.
pub fn get_row(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<Option<Vec<Datum>>> {
    let key = row_key(td.oid, rowid);
    match ex.txn().get(&key)? {
        Some(bytes) => Ok(Some(decode_row(td, &bytes, None)?)),
        None => Ok(None),
    }
}

/// The stored value of a row, through the statement's read view.
pub(crate) fn get_stored(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<Option<Vec<u8>>> {
    let key = row_key(relid, rowid);
    match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, &key),
        None => ex.cx.txn.get(&key),
    }
}

/// [`get_row`] for a query's scan, with the version's header: through the statement's read view.
pub fn get_row_for_query(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<Option<(RowHeader, Vec<Datum>)>> {
    let key = row_key(td.oid, rowid);
    let value = match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, &key)?,
        None => ex.cx.txn.get(&key)?,
    };
    let Some(value) = value else { return Ok(None) };
    let (header, tuple) = RowHeader::split(rowid, &value)?;
    Ok(Some((header, decode_tuple(td, Some(&header), tuple, None)?)))
}

/// [`get_row_for_query`] writing directly into `out`, reusing its `Vec<Datum>` capacity across rows.
pub(crate) fn get_row_for_query_into(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    out: &mut Vec<Datum>,
) -> Result<Option<RowHeader>> {
    let key = row_key(td.oid, rowid);
    let value = match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, &key)?,
        None => ex.cx.txn.get(&key)?,
    };
    let Some(value) = value else { return Ok(None) };
    let (header, tuple) = RowHeader::split(rowid, &value)?;
    decode_tuple_into(td, Some(&header), tuple, None, out)?;
    Ok(Some(header))
}

/// Whether a command nested in the running query (a trigger's or a volatile function's) wrote the row
/// after the query took its read view. Callers rule out the query's own writes first. A query without
/// a view has nothing that could nest a write (`build::nested_writes_possible`).
pub(crate) fn written_since_query_start(ex: &Executor, relid: Oid, rowid: u64) -> bool {
    ex.cx.stmt.view.as_ref().is_some_and(|view| view.written(&row_key(relid, rowid)))
}

/// The version of the row that the running query reads, when that can be older than the statement's
/// snapshot: a cursor's query keeps the snapshot of the moment it was opened.
pub(crate) fn version_at_open(ex: &Executor, relid: Oid, rowid: u64) -> Result<Option<RowHeader>> {
    let Some(view) = ex.cx.stmt.view.as_ref().filter(|v| v.is_pinned()) else { return Ok(None) };
    let value = ex.cx.txn.view_get(view, &row_key(relid, rowid))?;
    value.map(|v| RowHeader::split(rowid, &v).map(|(header, _)| header)).transpose()
}

/// Refuse to write a row a nested command wrote (PG `TM_SelfModified` with a later command id): the
/// change would be lost.
pub(crate) fn check_not_self_modified(ex: &Executor, relid: Oid, rowid: u64, change: &str) -> Result<()> {
    if written_since_query_start(ex, relid, rowid) {
        return Err(crate::error::tuple_already_modified(change));
    }
    Ok(())
}

/// Replace a row by a new version (UPDATE keeps the rowid, the version gets its own slot). Plain `put`
/// (takes the key lock if not yet held).
pub fn write_row(ex: &mut Executor, td: &TableDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    let anywhere = Placement { heap_only: false };
    write_row_locked(
        ex,
        td,
        rowid,
        row,
        WriteRowOpts { mode: LockMode::ForUpdate, placement: anywhere, computed: &[], known_header: None, lock_held: false },
    )
}

/// Where an UPDATE may put the new version.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Placement {
    /// No index needs an entry for it if it is on the page of the old one.
    pub heap_only: bool,
}

impl Placement {
    /// The slots on the page of `slot`.
    fn page(slot: u64) -> std::ops::Range<u64> {
        let start = slot.saturating_sub(1) / ROWS_PER_BLOCK * ROWS_PER_BLOCK + 1;
        start..start.saturating_add(ROWS_PER_BLOCK)
    }
}

/// Options controlling locking and placement for [`write_row_locked`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteRowOpts<'a> {
    pub(crate) mode: LockMode,
    pub(crate) placement: Placement,
    pub(crate) computed: &'a [i16],
    pub(crate) known_header: Option<RowHeader>,
    pub(crate) lock_held: bool,
}

/// Store a row using the mode selected by the current UPDATE: `ForNoKeyUpdate` if the key stays, which the
/// replaced version tells others. When the caller already locked `rowid` and read its header, pass
/// `known_header` to skip the redundant `current_version` lookup; pass `lock_held = true` only when
/// the caller already holds a lock on `row_key(td.oid, rowid)` at least as strong as `mode` and no
/// nested command can have modified the row since locking.
pub(crate) fn write_row_locked(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    row: &[Datum],
    opts: WriteRowOpts<'_>,
) -> Result<()> {
    let WriteRowOpts { mode, placement, computed, known_header, lock_held } = opts;
    let tuple = encode_for_storage(ex, td, row)?;
    let old = match known_header {
        Some(header) => Some(header),
        None => current_version(ex, td.oid, rowid)?,
    };
    let key = row_key(td.oid, rowid);
    let values = toast::long_values(ex, td, row, tuple.len(), Some(&key), computed)?;
    let cid = ex.output_command()?;
    let page = old.map(|old| Placement::page(old.slot));
    let size = tuple_len(ex, td, row)?;
    let slot = match page.clone() {
        Some(page) => ex.txn().alloc_slot_near(td.oid, page, size, td.fill_reserve)?,
        None => placed_slot(ex, td, size)?,
    };
    let xmin = ex.txn().write_xid();
    // The row id does not tell where the row is now.
    let mut header = RowHeader { moved: true, ..RowHeader::new(xmin, cid, slot) };
    let Some(old) = old else {
        ex.txn().put(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
        row_order::place(ex.cx, td.oid, rowid, &header)?;
        ex.rt.versions.wrote(td.oid, rowid, header);
        return Ok(());
    };
    let same_page = page.is_some_and(|page| page.contains(&slot));
    if placement.heap_only && same_page {
        header.root = old.root;
    }
    if let Some(stats) = ex.txn().stats() {
        let counter = stats.reads(td.oid);
        if !same_page {
            counter.newpage_updated.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else if placement.heap_only {
            counter.hot_updated.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // Both writes take the same lock: a plain `put` would raise a no-key-update lock.
    // When the caller already holds a lock at least as strong as `mode`, `put_fresh` skips the
    // redundant `lock_key` (and its fresh-head B+tree comparison on concurrent commits).
    let put = |ex: &mut Executor, value: &[u8]| {
        if lock_held {
            ex.txn().put_fresh(&key, value)
        } else {
            match mode {
                LockMode::ForNoKeyUpdate => ex.txn().put_no_key_update(&key, value),
                _ => ex.txn().put(&key, value),
            }
        }
    };
    put(ex, &stored(&header, rowid, &values, &tuple))?;
    // Now that this transaction holds the row, tell others that the old version ends.
    header.xmax = ex.txn().end_version(td.oid, &old, cid, mode);
    ex.txn().note_replaced(td.oid, rowid, &old);
    if header.xmax != 0 {
        put(ex, &stored(&header, rowid, &values, &tuple))?;
    }
    row_order::leave(ex.cx, td.oid, &old)?;
    row_order::place(ex.cx, td.oid, rowid, &header)?;
    ex.rt.versions.ended(td.oid, old);
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Store a row of a table that is written again as a whole (ALTER TABLE), after [`renumber_rows`] gave its
/// version `at` a place in the new storage: a new row of this transaction, like PG `ATRewriteTable`.
pub fn rewrite_row(ex: &mut Executor, td: &TableDesc, rowid: u64, at: &RowHeader, row: &[Datum]) -> Result<()> {
    let (xmin, cid) = (ex.txn().write_xid(), ex.output_command()?);
    let header = RowHeader { xmin, cid, xmax: 0, ..*at };
    let tuple = encode_for_storage(ex, td, row)?;
    // The new TOAST table gets the values anew.
    let values = toast::long_values(ex, td, row, tuple.len(), None, &[])?;
    ex.txn().put(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Rows of `relid` are going to be stored from an empty start ([`move_row`]).
pub fn start_storage(ex: &mut Executor, relid: Oid) -> Result<()> {
    row_order::forget(ex.cx, relid, false)?;
    ex.txn().new_storage(relid);
    ex.rt.versions.forget();
    Ok(())
}

/// Store a row of a table whose rows move to a new storage (CLUSTER), after [`start_storage`] and in
/// ascending order of `rowid`: the version stays as it was, except for its slot. An `xmax` left behind is
/// that of a finished transaction, which PG clears too. `values`: what the row remembers of its long values.
pub fn move_row(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    version: RowHeader,
    values: &[LongValue],
    row: &[Datum],
) -> Result<()> {
    let size = tuple_len(ex, td, row)?;
    let slot = placed_slot(ex, td, size)?;
    let tuple = encode_for_storage(ex, td, row)?;
    let version = RowHeader::new(version.xmin, version.cid, slot);
    let values = toast::moved_values(ex, td, row, tuple.len(), values.to_vec())?;
    ex.txn().put(&row_key(td.oid, rowid), &stored(&version, rowid, &values, &tuple))?;
    ex.rt.versions.wrote(td.oid, rowid, version);
    Ok(())
}

/// Move the rows of a table to a new storage in their physical order (PG `VACUUM FULL`): the versions stay
/// as they are, without the marks of finished transactions, and get the slots from 1. Row ids do not
/// change, so neither do the indexes, nor what a branch comparison sees. The caller holds ACCESS
/// EXCLUSIVE and reads the latest commit.
pub fn renumber_rows(ex: &mut Executor, relid: Oid, stored_as: Option<&TableDesc>) -> Result<()> {
    let (prefix, end) = (row_key(relid, 0), row_key(relid, u64::MAX));
    let mut order: Vec<(u64, u64)> = Vec::new();
    let mut last: Option<Vec<u8>> = None;
    loop {
        ex.check_interrupts()?;
        let lower = last.as_deref().map_or(Bound::Included(&prefix[..]), Bound::Excluded);
        let batch = kv_scan_vec(&*ex.cx.txn, lower, Bound::Included(&end[..]), SCAN_BATCH)?;
        let n = batch.len();
        for (key, value) in batch {
            let rowid = rowid_of_key(&key)?;
            order.push((RowHeader::split(rowid, &value)?.0.slot, rowid));
            last = Some(key);
        }
        if n < SCAN_BATCH {
            break;
        }
    }
    order.sort_unstable();
    start_storage(ex, relid)?;
    // The rows decide where they go by their size; `stored_as` describes them while ALTER TABLE converts them.
    let built = match stored_as {
        None if !order.is_empty() => Some(crate::tabledesc::build_table_desc(ex.se(), relid)?),
        _ => None,
    };
    let described = stored_as.or(built.as_ref());
    let in_place = row_order::in_place(order.iter().map(|(_, rowid)| *rowid));
    for (i, ((_, rowid), in_place)) in order.into_iter().zip(in_place).enumerate() {
        if i % 1024 == 0 {
            ex.check_interrupts()?;
        }
        let Some(td) = described else { break };
        let key = row_key(relid, rowid);
        let Some(value) = ex.txn().get(&key)? else { continue };
        let (old, tuple) = RowHeader::split(rowid, &value)?;
        let row = decode_tuple(td, Some(&old), tuple, None)?;
        let size = tuple_len(ex, td, &row)?;
        let slot = placed_slot(ex, td, size)?;
        let new = RowHeader { moved: !in_place, ..RowHeader::new(old.xmin, old.cid, slot) };
        let values = if tuple.len() < toast::MAYBE_LONG {
            Vec::new()
        } else {
            toast::moved_values(ex, td, &decode_tuple(td, Some(&old), tuple, None)?, tuple.len(), RowHeader::long_values(&value)?)?
        };
        if new != old || !values.is_empty() {
            ex.txn().put(&key, &stored(&new, rowid, &values, tuple))?;
        }
        row_order::place(ex.cx, relid, rowid, &new)?;
    }
    Ok(())
}

/// Store a row under a given version header: a change of how a value is stored that PG does not make
/// (it keeps an enum label's OID in the row), so the version must not change, nor its place.
pub fn store_version(ex: &mut Executor, td: &TableDesc, rowid: u64, version: &RowHeader, row: &[Datum]) -> Result<()> {
    let tuple = encode_for_storage(ex, td, row)?;
    let key = row_key(td.oid, rowid);
    let values = toast::long_values(ex, td, row, tuple.len(), Some(&key), &[])?;
    ex.txn().put(&key, &stored(version, rowid, &values, &tuple))?;
    ex.rt.versions.wrote(td.oid, rowid, *version);
    Ok(())
}

/// The slot of one more version with a tuple of `size` bytes, after all others.
fn placed_slot(ex: &mut Executor, td: &TableDesc, size: u32) -> Result<u64> {
    let slots = ex.txn().alloc_placed_slots(td.oid, &[size], td.fill_reserve)?;
    slots.first().copied().ok_or_else(|| PgError::internal("no slot was allocated"))
}

/// Delete a row's heap key. Returns whether it existed in the transaction view.
pub fn delete_heap(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<bool> {
    let old = current_version(ex, relid, rowid)?;
    let cid = ex.output_command()?;
    let key = row_key(relid, rowid);
    toast::lock_for_dropped(ex, relid, &key, 0)?;
    let existed = ex.txn().delete(&key)?;
    if let Some(old) = old {
        row_order::leave(ex.cx, relid, &old)?;
        ex.txn().end_version(relid, &old, cid, LockMode::ForUpdate);
        ex.rt.versions.ended(relid, old);
    }
    Ok(existed)
}

/// Fast heap delete when the caller already locked `rowid` (`ForUpdate`) and optionally captured
/// its `RowHeader` from `lock_row_with_header`. Skips redundant `current_version`, TOAST lookup
/// (when `!has_toast`), and existence-read/re-lock (when `known_header.is_some()`).
pub(crate) fn delete_heap_fast(
    ex: &mut Executor,
    relid: Oid,
    rowid: u64,
    known_header: Option<RowHeader>,
    has_toast: bool,
) -> Result<bool> {
    let key = row_key(relid, rowid);
    let cid = ex.output_command()?;
    let (old, existed) = match known_header {
        Some(header) => {
            if has_toast {
                toast::lock_for_dropped(ex, relid, &key, 0)?;
            }
            ex.txn().delete_fresh(&key)?;
            (Some(header), true)
        }
        None => {
            let old = current_version(ex, relid, rowid)?;
            if has_toast {
                toast::lock_for_dropped(ex, relid, &key, 0)?;
            }
            let existed = ex.txn().delete(&key)?;
            (old, existed)
        }
    };
    if let Some(old) = old {
        row_order::leave(ex.cx, relid, &old)?;
        ex.txn().end_version(relid, &old, cid, LockMode::ForUpdate);
        ex.rt.versions.ended(relid, old);
    }
    Ok(existed)
}

/// This transaction locked the row at the request of a statement (`SELECT ... FOR UPDATE`, a foreign
/// key check, ON CONFLICT): the version just locked by [`lock_row`] shows it.
pub fn mark_locked(ex: &mut Executor, relid: Oid, rowid: u64, mode: LockMode) -> Result<()> {
    if let Some(version) = current_version(ex, relid, rowid)? {
        ex.txn().lock_version(relid, &version, mode);
    }
    Ok(())
}
