//! Row locking, wait context, relation deletion, and `HeapCursor` scan interface.
use std::collections::VecDeque;
use std::ops::Bound;

use pgarbor_common::{LongValue, Oid, PgError, Result, RowHeader, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::Datum;

use crate::row_order::{self, MovedRows, StoredRow};
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::txn::{kv_scan_vec, LatestRead};

use super::write::get_stored;
use super::{datum_from_scalar, decode_tuple, decode_tuple_into, row_key, SCAN_BATCH};

/// Result of [`lock_row`].
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum RowLock {
    /// The row no longer exists (deleted by a concurrent committed transaction, or by this one).
    Gone,
    /// The row is locked and unchanged since the statement snapshot; payload = its current image
    /// (own earlier modifications of this transaction included).
    Current(Vec<Datum>),
    /// READ COMMITTED only: a concurrent transaction committed a new version after the snapshot;
    /// payload = the latest committed image. Callers run EvalPlanQual (module `modify`).
    Changed(Vec<Datum>),
    /// `NoWait` / `SkipLocked` and the row is locked by someone else.
    NotAvailable,
}

/// Lock the row `[td.oid][rowid]` and classify it (`ExecTxn::lock_and_read_latest`), decoding the
/// returned bytes with [`decode_row`] (`needed = None`). Under REPEATABLE READ / SERIALIZABLE a
/// concurrent change surfaces as the 40001 error of `lock_and_read_latest`. For UPDATE and DELETE;
/// see [`lock_row_for_select`].
pub fn lock_row(ex: &mut Executor, td: &TableDesc, rowid: u64, mode: LockMode, policy: WaitPolicy) -> Result<RowLock> {
    Ok(lock_row_with_header(ex, td, rowid, mode, policy)?.0)
}

/// Like [`lock_row`], also returning the decoded [`RowHeader`] for `Current`/`Changed` rows so
/// callers (`DELETE`) avoid a redundant `current_version` lookup.
pub(crate) fn lock_row_with_header(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    mode: LockMode,
    policy: WaitPolicy,
) -> Result<(RowLock, Option<RowHeader>)> {
    let read = ex
        .txn()
        .lock_and_read_latest(&row_key(td.oid, rowid), mode, policy)
        .map_err(|e| moved_is_updated(ex, td.oid, rowid, e))?;
    classify_with_header(ex, td, rowid, read)
}

/// [`lock_row`] for a SELECT with a locking clause and the queries of foreign keys, which PG runs as such
/// (`nodeLockRows.c`): the 40001 error calls a concurrent deletion an update too. `ForKeyShare` ignores an
/// UPDATE that keeps the key: [`lock_row_key_share`].
pub fn lock_row_for_select(ex: &mut Executor, td: &TableDesc, rowid: u64, mode: LockMode, policy: WaitPolicy) -> Result<RowLock> {
    if mode == LockMode::ForKeyShare {
        return lock_row_key_share(ex, td, rowid, policy);
    }
    let read = ex.txn().lock_current(&row_key(td.oid, rowid), mode, policy)?;
    if matches!(read, LatestRead::Locked { changed: true, .. }) && !ex.txn().isolation().uses_statement_snapshot() {
        return Err(pgarbor_core::error::serialization_concurrent_update());
    }
    Ok(classify_with_header(ex, td, rowid, read)?.0)
}

fn classify_with_header(ex: &mut Executor, td: &TableDesc, rowid: u64, read: LatestRead) -> Result<(RowLock, Option<RowHeader>)> {
    match read {
        LatestRead::NotAvailable => Ok((RowLock::NotAvailable, None)),
        LatestRead::Locked { value: None, .. } => Ok((RowLock::Gone, None)),
        LatestRead::Locked { value: Some(bytes), changed } => {
            let (header, tuple) = RowHeader::split(rowid, &bytes)?;
            let row = decode_tuple(td, Some(&header), tuple, None)?;
            ex.rt.versions.locked(td.oid, rowid, header);
            if changed {
                Ok((RowLock::Changed(row), Some(header)))
            } else {
                Ok((RowLock::Current(row), Some(header)))
            }
        }
    }
}

/// PG follows the versions of a row it locks, except into another partition: 40001 for a
/// [`RowLock::Gone`] row that went there. Not for ON CONFLICT, which starts over.
pub fn check_not_moved(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<()> {
    if ex.txn().row_moved_away(relid, rowid) {
        return Err(PgError::new(
            SqlState::SERIALIZATION_FAILURE,
            "tuple to be locked was already moved to another partition due to concurrent update",
        ));
    }
    Ok(())
}

/// Under a transaction snapshot a row that went to another partition is one that was updated.
fn moved_is_updated(ex: &mut Executor, relid: Oid, rowid: u64, e: PgError) -> PgError {
    if e.sqlstate == SqlState::SERIALIZATION_FAILURE && ex.txn().row_moved_away(relid, rowid) {
        return pgarbor_core::error::serialization_concurrent_update();
    }
    e
}

/// PG `heap_lock_tuple` with `LockTupleKeyShare`. An UPDATE that keeps the key does not conflict with this
/// lock, running or committed: the statement goes on with the version it read, whose values are the old
/// ones, and a transaction snapshot raises no 40001. Only another key or a deletion counts as a change.
fn lock_row_key_share(ex: &mut Executor, td: &TableDesc, rowid: u64, policy: WaitPolicy) -> Result<RowLock> {
    let key = row_key(td.oid, rowid);
    let read = get_stored(ex, td.oid, rowid)?;
    let read = read.as_deref().map(|v| RowHeader::split(rowid, v)).transpose()?;
    let mut lock = ex.txn().lock_current(&key, LockMode::ForKeyShare, policy)?;
    if lock == LatestRead::NotAvailable
        && let Some((version, _)) = &read
        && conflict_is_with_later_version(ex, td.oid, &key, rowid, version)?
    {
        // PG `heap_lock_updated_tuple`: NOWAIT and SKIP LOCKED hold for the version read, not for the later
        // ones, which it always waits for.
        lock = ex.txn().lock_current(&key, LockMode::ForKeyShare, WaitPolicy::Block)?;
    }
    let (latest, mut changed) = match lock {
        LatestRead::NotAvailable => return Ok(RowLock::NotAvailable),
        LatestRead::Locked { value, changed } => (value, changed),
    };
    if let Some(bytes) = &latest {
        let (header, tuple) = RowHeader::split(rowid, bytes)?;
        ex.rt.versions.locked(td.oid, rowid, header);
        let row = decode_tuple(td, Some(&header), tuple, None)?;
        // A row this transaction changed itself has its own rules, and they are the callers'.
        let read = read.filter(|(version, _)| *version != header && !ex.cx.txn.is_own_xid(header.xmin));
        if let Some((version, tuple)) = read {
            let old = decode_tuple(td, Some(&version), tuple, None)?;
            // The version read, and those between it and the newest one.
            let key_kept = ex.cx.txn.version_replaced(td.oid, &version).is_none_or(|r| r.key_kept)
                && !ex.cx.txn.rekeyed_since_snapshot(td.oid, rowid);
            if key_kept && !td.key_changed(&old, &row) {
                return Ok(RowLock::Current(old));
            }
            changed = true;
        }
        if !changed {
            return Ok(RowLock::Current(row));
        }
        if ex.txn().isolation().uses_statement_snapshot() {
            return Ok(RowLock::Changed(row));
        }
    } else if !changed || ex.txn().isolation().uses_statement_snapshot() {
        return Ok(RowLock::Gone);
    }
    Err(pgarbor_core::error::serialization_concurrent_update())
}

/// Whether the version of the row that the statement read was replaced under the same key, so that a lock
/// FOR KEY SHARE has to wait for belongs to a later version of the row.
fn conflict_is_with_later_version(
    ex: &mut Executor,
    relid: Oid,
    key: &[u8],
    rowid: u64,
    read: &RowHeader,
) -> Result<bool> {
    let Some(replaced) = ex.txn().version_replaced(relid, read).filter(|r| r.key_kept) else { return Ok(false) };
    if replaced.running {
        return Ok(true);
    }
    // Whoever replaced it is done: with a commit there is a newer version, else this one is current.
    let latest = ex.txn().latest_scan_vec(Bound::Included(key), Bound::Included(key), 1)?;
    let latest = latest.first().map(|(_, v)| RowHeader::split(rowid, v)).transpose()?;
    Ok(latest.is_none_or(|(header, _)| header != *read))
}

/// The CONTEXT PG gives an error raised while waiting for another transaction's row lock
/// (`XactLockTableWaitErrorCb`): deadlock, lock timeout or cancellation. `action` is the operation
/// that was waiting (`updating`, `deleting`, `locking`, `inserting index`).
pub fn wait_context(ex: &mut Executor, e: PgError, td: &TableDesc, rowid: u64, action: &str) -> PgError {
    if !is_wait_error(&e) {
        return e;
    }
    let slot = newest_version(ex, td.oid, rowid).ok().flatten().map_or(rowid, |v| v.slot);
    wait_context_at(e, slot, &td.name, action)
}

/// [`wait_context`] for the version in `slot` and a relation, or index, called `name`.
pub fn wait_context_at(e: PgError, slot: u64, name: &str, action: &str) -> PgError {
    match pgarbor_types::tid::rowid_text(slot) {
        Ok(tid) if is_wait_error(&e) => e.with_context_line(format!("while {action} tuple {tid} in relation \"{name}\"")),
        _ => e,
    }
}

/// Whether `e` ended a wait for a lock.
fn is_wait_error(e: &PgError) -> bool {
    [SqlState::DEADLOCK_DETECTED, SqlState::LOCK_NOT_AVAILABLE, SqlState::QUERY_CANCELED].contains(&e.sqlstate)
}

/// The newest committed version of a row, or this transaction's own.
pub fn newest_version(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<Option<RowHeader>> {
    let key = row_key(relid, rowid);
    let newest = ex.txn().latest_scan_vec(Bound::Included(&key), Bound::Included(&key), 1)?;
    newest.first().map(|(_, stored)| RowHeader::split(rowid, stored).map(|(version, _)| version)).transpose()
}

/// Delete EVERY key whose first four bytes equal `relid` (a table's heap rows or an index's
/// entries) and what `heap_space` recorded for it: DROP TABLE/INDEX data, TRUNCATE, REFRESH, aborted
/// index builds. PG gives the relation a new file or none at all, whatever the snapshot of the
/// statement shows, so rows committed since then go too: the caller's lock keeps out new ones. Scans in
/// `SCAN_BATCH` chunks and deletes through the transaction view. Returns the number of keys deleted.
pub fn delete_relation_data(ex: &mut Executor, relid: Oid) -> Result<u64> {
    let prior = ex.txn().begin_latest_read()?;
    let deleted = delete_keys_of(ex, relid);
    if let Some(prior) = prior {
        ex.txn().end_latest_read(prior);
    }
    crate::vector_index::invalidate_node_cache(relid);
    deleted
}

fn delete_keys_of(ex: &mut Executor, relid: Oid) -> Result<u64> {
    ex.txn().new_storage(relid);
    ex.rt.versions.forget();
    let prefix = relid.to_be_bytes();
    let next = relid.checked_add(1).map(|r| r.to_be_bytes());
    let upper: Bound<&[u8]> = match &next {
        Some(b) => Bound::Excluded(&b[..]),
        None => Bound::Unbounded,
    };
    crate::heap_space::forget(ex.cx, relid, true)?;
    row_order::forget(ex.cx, relid, true)?;
    if let Some(next_bytes) = &next
        && ex.txn().can_bulk_write()
    {
        let deleted = ex.txn().count_prefix_range(&prefix, next_bytes)?;
        ex.txn().delete_range(&prefix, next_bytes)?;
        return Ok(deleted);
    }
    let mut last: Option<Vec<u8>> = None;
    let mut deleted: u64 = 0;
    loop {
        ex.check_interrupts()?;
        // Collect one chunk first: no KvIter is alive while the keys are deleted.
        let batch = {
            let lower: Bound<&[u8]> = match &last {
                Some(k) => Bound::Excluded(k.as_slice()),
                None => Bound::Included(&prefix[..]),
            };
            kv_scan_vec(&*ex.cx.txn, lower, upper, SCAN_BATCH)?
        };
        let n = batch.len();
        for (k, _) in batch {
            // Nobody else writes to the relation: the caller holds ACCESS EXCLUSIVE.
            ex.txn().delete_fresh(&k)?;
            deleted += 1;
            last = Some(k);
        }
        if n < SCAN_BATCH {
            break;
        }
    }
    Ok(deleted)
}

/// Maximum adaptive batch size for sequential raw scans after the initial `SCAN_BATCH`.
/// Kept modest so `raw_bytes` + `raw_ends` + `raw_rowids` remain L1/L2-hot while cutting B+tree
/// re-descents by 4x on large scans.
pub(super) const MAX_SCAN_BATCH: usize = 1024;
/// Byte cap for `raw_bytes` per refill so wide rows stay cache-friendly.
pub(super) const MAX_SCAN_BATCH_BYTES: usize = 32 * 1024;

/// Resumable sequential scan of one table (module docs). Rows come in their physical order.
// CONTRACT
#[derive(Debug)]
pub struct HeapCursor {
    pub(super) relid: Oid,
    /// Last key returned (exclusive lower bound of the next refill); `None` = start of the table.
    pub(super) last_key: Option<[u8; 12]>,
    /// Fetched but not yet returned (`StoredRow` path for callers needing raw bytes / `long_values`).
    pub(super) buf: VecDeque<StoredRow>,
    /// Packed tuple bytes for the current `next_for_scan` batch (reused across refills).
    pub(super) raw_bytes: Vec<u8>,
    /// Exclusive end offsets into `raw_bytes` (start of row `i` is `0` for `i == 0`, else `raw_ends[i - 1]`).
    pub(super) raw_ends: Vec<u32>,
    /// Row ids for the current raw batch (parallel to `raw_ends` or length `raw_count`).
    pub(super) raw_rowids: Vec<u64>,
    /// Row headers for the current raw batch (populated ONLY when `need_version == true`).
    pub(super) raw_versions: Vec<RowHeader>,
    /// Single projected scalar column decoded directly from pinned leaf pages (zero `raw_bytes`
    /// copy and zero tuple re-parse).
    pub(super) raw_scalars: Vec<(u8, u64)>,
    pub(super) raw_scalar_col: Option<usize>,
    /// Row count in the current zero-copy batch when no tuple bytes are needed (e.g. `count(*)`).
    pub(super) raw_count: usize,
    pub(super) raw_pos: usize,
    /// Adaptive fetch limit for `refill_raw` (starts at `SCAN_BATCH`, ramps to `MAX_SCAN_BATCH`).
    pub(super) batch_limit: usize,
    /// The last refill returned fewer than the requested batch size: no more data.
    pub(super) exhausted: bool,
    /// [`HeapCursor::for_query`].
    pub(super) query: bool,
    /// Last rowid of the scan ([`HeapCursor::seek`]); `None` = end of the table.
    pub(super) last_rowid: Option<u64>,
    /// What is remembered of the long values of the row returned last.
    pub long_values: Vec<LongValue>,
    /// The rows that are not where their row id is, which `buf` then leaves out; `None` = order by row id.
    pub(super) moved: Option<MovedRows>,
    /// True once `moved` has been checked and found permanently empty for this scan pass.
    pub(super) no_moved: bool,
    /// The rows come from a scan shared with other participants of a parallel plan.
    pub(super) share: Option<crate::node_gather::Share>,
}

/// Projection and fetch hints for [`HeapCursor::next_row_fast_into`].
#[derive(Clone, Copy)]
pub(crate) struct FastScanOpts<'a> {
    pub(crate) needed: Option<&'a [bool]>,
    pub(crate) need_version: bool,
    pub(crate) need_tuple: bool,
    pub(crate) single_col: Option<usize>,
}

impl HeapCursor {
    pub fn new(relid: Oid) -> HeapCursor {
        HeapCursor {
            relid,
            last_key: None,
            buf: VecDeque::new(),
            raw_bytes: Vec::new(),
            raw_ends: Vec::new(),
            raw_rowids: Vec::new(),
            raw_versions: Vec::new(),
            raw_scalars: Vec::new(),
            raw_scalar_col: None,
            raw_count: 0,
            raw_pos: 0,
            batch_limit: SCAN_BATCH,
            exhausted: false,
            query: false,
            last_rowid: None,
            moved: Some(MovedRows::default()),
            no_moved: false,
            long_values: Vec::new(),
            share: None,
        }
    }

    /// [`HeapCursor::new`] in the order of the row ids: for what is kept by row id, like block ranges.
    pub fn by_rowid(relid: Oid) -> HeapCursor {
        HeapCursor { moved: None, ..HeapCursor::new(relid) }
    }

    /// A query's scan: reads through the statement's read view (`StmtState::view`), unlike
    /// [`HeapCursor::new`], which always sees the latest writes.
    pub fn for_query(relid: Oid) -> HeapCursor {
        HeapCursor { query: true, ..HeapCursor::new(relid) }
    }

    /// Continue with the rows `lo..=hi` in the order of their row ids.
    pub fn seek(&mut self, lo: u64, hi: u64) {
        self.reset();
        self.last_key = lo.checked_sub(1).map(|before| row_key(self.relid, before));
        self.last_rowid = Some(hi);
        self.moved = None;
    }

    /// Rowid of the next row in the order of the row ids, without decoding or consuming it.
    pub fn first_rowid(&mut self, ex: &Executor) -> Result<Option<u64>> {
        if let Some(&rowid) = self.raw_rowids.get(self.raw_pos) {
            return Ok(Some(rowid));
        }
        if self.buf.is_empty() && !self.exhausted {
            self.refill(ex)?;
        }
        Ok(self.buf.front().map(|row| row.rowid))
    }

    /// Restart from the first row.
    pub fn reset(&mut self) {
        self.last_rowid = None;
        self.last_key = None;
        self.moved = self.moved.is_some().then(MovedRows::default);
        self.no_moved = false;
        self.buf.clear();
        self.raw_bytes.clear();
        self.raw_ends.clear();
        self.raw_rowids.clear();
        self.raw_versions.clear();
        self.raw_scalars.clear();
        self.raw_scalar_col = None;
        self.raw_count = 0;
        self.raw_pos = 0;
        self.batch_limit = SCAN_BATCH;
        self.exhausted = false;
    }

    /// True when the next call to [`Self::next_for_scan`] / [`Self::next_row_fast`] is guaranteed
    /// not to perform KV I/O.
    #[inline]
    pub(crate) fn buffered_without_io(&self) -> bool {
        (self.raw_pos < self.raw_count || !self.buf.is_empty())
            && (self.moved.is_none() || self.no_moved)
    }

    /// Ultra-fast check for the plain unshared sequential path (`raw_count > 0` implies
    /// `share.is_none() && (moved.is_none() || no_moved)`).
    #[inline]
    pub(crate) fn has_raw_buffered(&self) -> bool {
        self.raw_pos < self.raw_count
    }

    pub fn relid(&self) -> Oid {
        self.relid
    }

    /// Row id and version of the next row, without decoding it.
    pub(crate) fn next_place(&mut self, ex: &Executor) -> Result<Option<(u64, RowHeader)>> {
        Ok(self.next_stored(ex)?.map(|row| (row.rowid, row.version)))
    }

    /// Next `(rowid, completed row)`; `needed` as in [`decode_row`]. Calls
    /// `ex.check_interrupts()` once per refill.
    pub fn next(&mut self, ex: &mut Executor, td: &TableDesc, needed: Option<&[bool]>) -> Result<Option<(u64, Vec<Datum>)>> {
        Ok(self.next_version(ex, td, needed)?.map(|(rowid, _, row)| (rowid, row)))
    }

    /// [`HeapCursor::next`] with the header of the row's version.
    pub fn next_version(
        &mut self,
        ex: &mut Executor,
        td: &TableDesc,
        needed: Option<&[bool]>,
    ) -> Result<Option<(u64, RowHeader, Vec<Datum>)>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        let Some(row) = self.next_stored(ex)? else { return Ok(None) };
        self.long_values = row.long_values()?;
        let values = decode_tuple(td, Some(&row.version), row.tuple(), needed)?;
        Ok(Some((row.rowid, row.version, values)))
    }

    /// Rowid of a heap key (inline fast path for `refill_raw` without copying a `[u8; 12]`).
    #[inline]
    pub(super) fn rowid_only(key: &[u8]) -> Result<u64> {
        let arr: &[u8; 12] = key
            .try_into()
            .map_err(|_| PgError::corruption(format!("invalid heap key of length {}", key.len())))?;
        Ok(u64::from_be_bytes([arr[4], arr[5], arr[6], arr[7], arr[8], arr[9], arr[10], arr[11]]))
    }

    /// Pop one decoded row from the current raw batch directly into `out` (reusing `Vec<Datum>`
    /// capacity and skipping `RowHeader` consumption when `need_version == false`).
    #[inline]
    fn take_raw_row_into(
        &mut self,
        td: &TableDesc,
        needed: Option<&[bool]>,
        need_version: bool,
        out: &mut Vec<Datum>,
    ) -> Result<(u64, Option<RowHeader>)> {
        let idx = self.raw_pos;
        self.raw_pos = idx + 1;
        let rowid = self.raw_rowids[idx];
        let version = if need_version { self.raw_versions.get(idx).copied() } else { None };
        let ncols = td.ncols();
        if let Some(col) = self.raw_scalar_col {
            let (tag, bits) = self.raw_scalars[idx];
            if out.len() != ncols {
                out.clear();
                out.resize(ncols, Datum::Null);
            } else {
                for (i, slot) in out.iter_mut().enumerate() {
                    if i != col && !matches!(slot, Datum::Null) {
                        *slot = Datum::Null;
                    }
                }
            }
            if let Some(slot) = out.get_mut(col) {
                *slot = datum_from_scalar(tag, bits);
            }
        } else if self.raw_ends.is_empty() {
            if out.len() != ncols {
                out.clear();
                out.resize(ncols, Datum::Null);
            } else {
                for slot in out.iter_mut() {
                    if !matches!(slot, Datum::Null) {
                        *slot = Datum::Null;
                    }
                }
            }
        } else {
            let start = if idx == 0 { 0 } else { self.raw_ends[idx - 1] as usize };
            let end = self.raw_ends[idx] as usize;
            let tuple = self.raw_bytes.get(start..end).unwrap_or_default();
            decode_tuple_into(td, version.as_ref(), tuple, needed, out)?;
        }
        Ok((rowid, version))
    }

    /// Ultra-fast single-row pop into `out` when `self.has_raw_buffered()` is already true and the
    /// caller does not need `RowHeader` fields.
    #[inline]
    pub(crate) fn next_buffered_fast_into(
        &mut self,
        td: &TableDesc,
        needed: Option<&[bool]>,
        need_version: bool,
        out: &mut Vec<Datum>,
    ) -> Result<u64> {
        let (rowid, _) = self.take_raw_row_into(td, needed, need_version, out)?;
        Ok(rowid)
    }

    /// Fast path for plain sequential scans that do not need `RowHeader` fields, writing directly
    /// into `out` to avoid per-row `Vec<Datum>` allocation.
    #[inline]
    pub(crate) fn next_row_fast_into(
        &mut self,
        ex: &mut Executor,
        td: &TableDesc,
        opts: FastScanOpts<'_>,
        out: &mut Vec<Datum>,
    ) -> Result<Option<u64>> {
        let FastScanOpts { needed, need_version, need_tuple, single_col } = opts;
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        if self.share.is_none() && (self.moved.is_none() || self.no_moved) {
            if self.raw_pos < self.raw_count {
                let (rowid, _) = self.take_raw_row_into(td, needed, need_version, out)?;
                return Ok(Some(rowid));
            }
            if !self.buf.is_empty() {
                let Some(row) = self.buf.pop_front() else { return Ok(None) };
                decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
                return Ok(Some(row.rowid));
            }
            while !self.exhausted {
                self.refill_raw(ex, td.ncols(), need_version, need_tuple, single_col)?;
                if self.raw_pos < self.raw_count {
                    let (rowid, _) = self.take_raw_row_into(td, needed, need_version, out)?;
                    return Ok(Some(rowid));
                }
            }
            return Ok(None);
        }
        // Check whether `moved` is empty before allocating `StoredRow` buffers on batch 1.
        if self.share.is_none() && self.buf.is_empty() && !self.exhausted
            && let Some(moved) = &mut self.moved
                && moved.peek(ex, self.relid, self.query)?.is_none() {
                    self.no_moved = true;
                    return self.next_row_fast_into(ex, td, opts, out);
                }
        let Some(row) = self.next_stored(ex)? else { return Ok(None) };
        decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
        Ok(Some(row.rowid))
    }

    /// Next `(rowid, version)` writing the decoded row into `out`, reusing its `Vec<Datum>`
    /// capacity across rows.
    #[inline]
    pub(crate) fn next_for_scan_into(
        &mut self,
        ex: &mut Executor,
        td: &TableDesc,
        needed: Option<&[bool]>,
        out: &mut Vec<Datum>,
    ) -> Result<Option<(u64, RowHeader)>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        if self.share.is_none() && (self.moved.is_none() || self.no_moved) {
            if self.raw_pos < self.raw_count && !self.raw_versions.is_empty() {
                let (rowid, version) = self.take_raw_row_into(td, needed, true, out)?;
                if let Some(version) = version {
                    return Ok(Some((rowid, version)));
                }
            }
            if !self.buf.is_empty() {
                let Some(row) = self.buf.pop_front() else { return Ok(None) };
                decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
                return Ok(Some((row.rowid, row.version)));
            }
            while !self.exhausted {
                self.refill_raw(ex, td.ncols(), true, true, None)?;
                if self.raw_pos < self.raw_count {
                    let (rowid, version) = self.take_raw_row_into(td, needed, true, out)?;
                    if let Some(version) = version {
                        return Ok(Some((rowid, version)));
                    }
                }
            }
            return Ok(None);
        }
        // Check whether `moved` is empty before allocating `StoredRow` buffers on batch 1.
        if self.share.is_none() && self.buf.is_empty() && !self.exhausted
            && let Some(moved) = &mut self.moved
                && moved.peek(ex, self.relid, self.query)?.is_none() {
                    self.no_moved = true;
                    return self.next_for_scan_into(ex, td, needed, out);
                }
        let Some(row) = self.next_stored(ex)? else { return Ok(None) };
        decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
        Ok(Some((row.rowid, row.version)))
    }
}
