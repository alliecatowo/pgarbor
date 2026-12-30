//! [`ExecTxn`]: the executor's view of the current transaction, and its adapter over
//! `pgarbor_core::TxnKv`. Fully implemented, frozen (v1).
//!
//! The executor never touches `pgarbor_core::Txn` directly (it only sees `&mut dyn ExecTxn`), so
//! unit tests can run the whole executor over [`crate::memtxn::MemTxn`] without an `Engine`, and
//! `pgarbor-core` internals can change behind this trait.
//!
//! ## What the trait guarantees (read before writing any DML code)
//! 1. **Reads see this transaction's own writes** (overlay over snapshot). Reads do NOT see rows
//!    committed by other transactions after the statement snapshot, even if a lock wait just
//!    finished: use [`ExecTxn::lock_and_read_latest`] to learn about those.
//! 2. **Plain `put`/`delete` take an exclusive key lock** (core `TxnKv` write protocol) but under READ
//!    COMMITTED they do NOT fail when somebody committed a change to that key meanwhile, and they
//!    silently overwrite it. Therefore:
//!    * unique-index inserts, ON CONFLICT arbitration, and UPDATE/DELETE of an existing row MUST first
//!      call [`ExecTxn::lock_and_read_latest`] and decide from ITS answer, never from `get` alone;
//!    * brand-new heap rows use [`ExecTxn::alloc_rowids`] + [`ExecTxn::put_fresh`] (no lock).
//! 3. **Sequences and OIDs are non-transactional** (core `alloc`/`sequence::store`).
//! 4. Every write method fails with 25P02 in a failed transaction and 25006 in a read-only one.
use pgarbor_common::rowver::PageRoom;
use std::ops::Range;

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_common::{KvIter, KvRead, KvWrite, Oid, PgError, RelId, Result, RowHeader, TxnId};
use pgarbor_core::attempt::AttemptMark;
use pgarbor_core::later::StorageChange;
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope, LockMode, UnlockResult};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::sequence::{SequenceParams, SequenceState};
use pgarbor_core::ssi::{IndexItem, IndexItems};
use pgarbor_core::txn::{DatabaseSource, OuterSnapshot, TxnSnapshot};
use pgarbor_core::versions::NewRows;
use pgarbor_core::{FrozenView, IsolationLevel, Replaced, WaitPolicy};

#[path = "txn_catalog.rs"]
mod txn_catalog;
#[macro_use]
#[path = "txn_reader.rs"]
mod txn_reader;
#[path = "txn_kv.rs"]
mod txn_kv;

pub use txn_catalog::ExecCatalogStore;
pub use txn_kv::catalog_change_concerns;
pub use txn_reader::kv_scan_vec;
pub(crate) use txn_reader::Reader;

/// Answer of [`ExecTxn::lock_and_read_latest`].
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LatestRead {
    /// The key is locked by this transaction now. `value` is the LATEST COMMITTED value merged with
    /// this transaction's own pending write (own write wins); `None` = the key does not exist.
    /// `changed` = the latest committed value differs from what this statement's snapshot sees (a
    /// concurrent transaction committed a change to this key): READ COMMITTED callers re-evaluate
    /// against `value` (EvalPlanQual), REPEATABLE READ / SERIALIZABLE never get `changed = true`
    /// (the call fails with 40001 `could not serialize access due to concurrent update`/`delete`),
    /// except with `ForKeyShare`: whether the change matters depends on the row's key.
    Locked { value: Option<Vec<u8>>, changed: bool },
    /// `WaitPolicy::NoWait` / `SkipLocked` and another transaction holds the lock.
    NotAvailable,
}

/// The first slot no version has had, the slots known to be empty, and those of versions of running
/// transactions with their bytes (core `Txn::begin_free_slots`).
pub type FreeSlots = (u64, Vec<Range<u64>>, Vec<(Range<u64>, u32)>);

/// The transaction as the executor sees it (module docs). Object-safe; `KvWrite` is a supertrait so
/// `&mut dyn ExecTxn` can be passed wherever `&mut dyn KvWrite` is expected (catalog code).
// CONTRACT
/// Callback for zero-allocation raw key/value range visitors.
pub type RawVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;

pub trait ExecTxn: KvWrite {
    /// The transaction, if other threads can read through it: what parallel workers need. `None` runs a parallel
    /// plan in the leader alone.
    fn parallel_reader(&self) -> Option<&pgarbor_core::txn::Txn> { None }

    // ---- identity / state --------------------------------------------------------------------
    /// In-process transaction id (diagnostics, `txid_current()`, catalog stamps).
    fn txn_id(&self) -> u64;
    /// The SQL-visible transaction id, once a write or `txid_current()` has assigned one.
    fn xid(&self) -> Option<u64> { None }
    /// The SQL-visible transaction id, assigning it now if there is none (`txid_current()`).
    fn request_xid(&mut self) -> u64 { self.txn_id() }
    /// Whether the transaction `id` was rolled back (`txid_status` reads the commit log for it).
    fn was_rolled_back(&self, _id: u64) -> bool { false }
    /// Whether another transaction, a prepared one too, is running under the id `id`.
    fn is_running_xid(&self, _id: u64) -> bool { false }
    /// `(xmin, xmax, running ids)` of the current snapshot (`pg_current_snapshot`).
    fn xid_snapshot(&self) -> (u64, u64, Vec<u64>) { (self.txn_id(), self.txn_id(), Vec::new()) }
    /// See `Txn::recent_xmin`.
    fn recent_xmin(&self) -> u64 { self.xid_snapshot().0 }
    /// The oldest transaction id of the database file.
    fn oldest_xid(&self) -> u64 { pgarbor_common::xid_horizon::FIRST_NORMAL_XID }
    /// The next id the engine would allocate: every id below it is assigned to some transaction.
    fn next_txn_id(&self) -> u64 { self.txn_id() + 1 }
    /// PG `GetStableLatestTransactionId()`: cached once per transaction for `age(xid)`.
    fn stable_latest_xid(&self) -> u64 { self.xid().unwrap_or_else(|| self.next_txn_id()) }
    /// Durable end of the database's commit log in bytes (`Container::commit_position`), which
    /// `pg_current_wal_lsn()` reports. `None` for a view that is not backed by a database file.
    fn commit_position(&self) -> Option<u64> { None }
    /// Rows with long values were written: builds that do not know their header must refuse the file.
    /// Nothing to do for a view that is not backed by a database file.
    fn note_long_values(&mut self) {}
    /// A built-in operator family got a stored copy: builds that do not know such copies must refuse the file.
    fn note_builtin_family_members(&mut self) {}
    /// Composite values with a version were written: builds that do not know them must refuse the file.
    fn note_composite_versions(&mut self) {}
    /// What the database file says about itself. `None` for a view that is not backed by one.
    fn control_data(&self) -> Result<Option<pgarbor_catalog::session::ControlData>> { Ok(None) }
    /// Isolation level of the transaction.
    fn isolation(&self) -> IsolationLevel;
    fn is_read_only(&self) -> bool;
    /// `COMMIT` / `ROLLBACK` inside a procedure (amendment pgarbor-exec-procedural): see
    /// `Txn::end_and_restart`. Adapters that do not own a real transaction cannot.
    fn end_and_restart(
        &mut self,
        _commit: bool,
        _after_end: &mut dyn FnMut(bool) -> Result<Option<pgarbor_core::types::TxnOptions>>,
    ) -> Result<()> {
        Err(PgError::unimplemented("EXE-39", "transaction control inside procedures"))
    }
    /// `SET TRANSACTION` run by procedural code. `no_query_yet`: nothing has used the snapshot of
    /// the transaction that code started, so it is taken again under the new characteristics.
    fn set_transaction_modes(&mut self, modes: &pgarbor_sql::ir::TxnModes, no_query_yet: bool) -> Result<()> { let _ = (modes, no_query_yet); Err(PgError::unimplemented("EXE-39", "transaction control inside procedures")) }
    /// Live transaction mode, or None for adapters that only expose the session setting.
    fn transaction_deferrable(&self) -> Option<bool> { None }
    /// Poll cancel / terminate / statement timeout (57014 / FATAL 57P01). Call at least once per
    /// 1024 rows in every loop that can run long.
    fn check_interrupts(&self) -> Result<()>;
    /// 25006 `cannot execute <command> in a read-only transaction` when read-only.
    fn check_writable(&self, command: &str) -> Result<()>;
    /// Permit writes in a read-only transaction while a temporary relation is written. Returns the
    /// previous setting, which the caller restores.
    fn set_temp_writes(&mut self, on: bool) -> bool { let _ = on; false }

    // ---- heap rows ---------------------------------------------------------------------------
    /// `n` consecutive fresh row ids for table `relid` (core `alloc::next_rowids`; non-transactional,
    /// never reused, ids start at 1). `n == 0` gives an empty range.
    fn alloc_rowids(&mut self, relid: RelId, n: u64) -> Result<Range<u64>>;
    /// Row ids and slots (`ctid`) of `n` new rows (amendment pgarbor-common-row-versions). The defaults
    /// of the version methods describe a view without other transactions.
    fn alloc_rows(&mut self, relid: RelId, sizes: &[u32], _reserve: u32) -> Result<NewRows> {
        let rowids = self.alloc_rowids(relid, sizes.len() as u64)?;
        Ok(NewRows { rows: rowids.map(|r| (r, r, false)).collect() })
    }
    /// Slots in the table's new storage for the versions of `sizes` bytes that are rewritten into it
    /// (core `Txn::alloc_placed_slots`).
    fn alloc_placed_slots(&mut self, relid: RelId, sizes: &[u32], _reserve: u32) -> Result<Vec<u64>> { Ok(self.alloc_slots(relid, sizes.len() as u64)?.collect()) }
    /// What was written to `relid` so far (core `Txn::rows_written`); `None` if nobody counts.
    fn rows_written(&self, _relid: RelId) -> Result<Option<RowsWritten>> { Ok(None) }
    /// Whether a row of `relid` can have another slot than its row id (core `Txn::rows_moved`).
    fn rows_moved(&self, _relid: RelId) -> Result<bool> { Ok(true) }
    /// Slots for the new versions of `n` existing rows.
    fn alloc_slots(&mut self, relid: RelId, n: u64) -> Result<Range<u64>>;
    /// The slot of the new version of one existing row, whose old version is on the page with the slots
    /// `page` (core `Txn::alloc_slot_near`).
    fn alloc_slot_near(&mut self, relid: RelId, _page: Range<u64>, _size: u32, _reserve: u32) -> Result<u64> { Ok(self.alloc_slots(relid, 1)?.start) }
    /// Keep the pages of these slots from being pruned until the mark returned here is given to
    /// `unpin_pages` (core `Txn::pin_pages`).
    fn pin_pages(&mut self, _relid: RelId, _slots: [Option<u64>; 2]) -> usize { 0 }
    fn unpin_pages(&mut self, _mark: usize) {}
    /// VACUUM is going to look for slots without a version (core `Txn::begin_free_slots`).
    fn begin_free_slots(&mut self, _relid: RelId) -> Result<Option<FreeSlots>> { Ok(None) }
    /// See `Txn::has_restored_prepared`.
    fn has_restored_prepared(&self) -> bool { false }
    /// It found these, given as ranges (core `Txn::free_slots`).
    fn free_slots(&mut self, _relid: RelId, _end: u64, _runs: &[Range<u64>], _rooms: &[PageRoom]) {}
    /// The table is about to be written again from empty: its slots start at 1.
    fn new_storage(&mut self, _relid: RelId) {}
    /// Id of the current (sub)transaction, which stamps the rows it writes.
    fn write_xid(&mut self) -> u64 { self.txn_id() }
    /// Whether `xid` is this transaction or a subtransaction of it.
    fn is_own_xid(&self, xid: u64) -> bool { xid == self.txn_id() }
    /// Command id of a statement that writes or locks rows; every call gives a new one.
    fn next_command(&mut self) -> Result<u32> { Ok(0) }
    /// This transaction locked the row version `v`.
    fn lock_version(&mut self, _relid: RelId, _v: &RowHeader, _mode: LockMode) {}
    /// Command `cid` deletes or replaces the row version `v` under the row lock `mode`: the `xmax` of a
    /// replacement.
    fn end_version(&mut self, _relid: RelId, _v: &RowHeader, _cid: u32, _mode: LockMode) -> u64 { 0 }
    /// `pg_export_snapshot()`: the identifier under which other transactions can import the snapshot.
    fn export_snapshot(&mut self) -> Result<String> { Err(PgError::unimplemented("CORE-SNAPSHOT-EXPORT", "pg_export_snapshot without an engine")) }
    /// How the row version `v` was replaced, `None` if no transaction did.
    fn version_replaced(&self, _relid: RelId, _v: &RowHeader) -> Option<Replaced> { None }
    /// See `pgarbor_core::Txn::note_replaced`.
    fn note_replaced(&mut self, _relid: RelId, _rowid: u64, _old: &RowHeader) {}
    /// See `pgarbor_core::Txn::rekeyed_since_snapshot`.
    fn rekeyed_since_snapshot(&self, _relid: RelId, _rowid: u64) -> bool { false }
    /// `xmax` and `cmin`/`cmax` of the row version `v` as of now.
    fn version_state(&self, _relid: RelId, v: &RowHeader) -> (u64, u32) { (v.xmax, v.cid) }
    /// Insert a key whose uniqueness is guaranteed by construction (a heap row key built from a row
    /// id just returned by [`ExecTxn::alloc_rowids`], or a brand-new index entry of such a row's
    /// non-unique index): no key lock, no outcome check (core `TxnKv::put_fresh`).
    fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    /// Delete a key only the holder of a row it already locked writes (core `TxnKv::delete_fresh`).
    fn delete_fresh(&mut self, key: &[u8]) -> Result<()> { self.delete(key).map(|_| ()) }
    /// Write an existing heap row with an explicitly selected NO KEY UPDATE mode.
    fn put_no_key_update(&mut self, key: &[u8], value: &[u8]) -> Result<()> { self.put(key, value) }

    /// Delete a key when the caller does not need to know whether it existed. Adapters may avoid
    /// reading/materializing the old value while preserving the write protocol.
    fn delete_without_existence_read(&mut self, key: &[u8]) -> Result<()> { self.delete(key).map(|_| ()) }

    /// Whether bulk overlay operations (`delete_range`, `put_sorted_fresh`) are currently safe
    /// (no undo logging / savepoints, no open read views, no speculative token, not SERIALIZABLE).
    fn can_bulk_write(&mut self) -> bool { false }

    /// Whether bulk sorted-run inserts (`put_sorted_*`) are currently safe (implicit transaction,
    /// no open read views, no savepoints/subxacts, no speculative token, not SERIALIZABLE).
    /// Takes `&mut self` to match [`ExecTxn::can_bulk_write`] and `TxnKv::can_bulk_insert`
    /// (`Overlay::has_open_views` prunes dead weak views). Unlike `can_bulk_write`, attempt undo
    /// logging is permitted because sorted runs record an O(1) undo sentinel.
    fn can_bulk_insert(&mut self) -> bool { false }

    /// Whether any other session currently holds or waits on a key lock under any of `prefixes`.
    fn has_other_key_locks_with_prefixes(&self, _prefixes: &[&[u8]]) -> bool { true }

    /// Record a half-open `[start, end)` range deletion on the overlay.
    fn delete_range(&mut self, _start: &[u8], _end: &[u8]) -> Result<()> { Err(PgError::internal("delete_range unsupported in this transaction view")) }

    /// Store a strictly ascending run of fresh `(key, value)` entries on the overlay.
    fn put_sorted_fresh(&mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        for (k, v) in entries {
            self.put_fresh(&k, &v)?;
        }
        Ok(())
    }

    /// Store a packed fixed-width strictly ascending run of fresh entries on the overlay.
    fn put_sorted_fixed(&mut self, key_len: usize, val_len: usize, bytes: Vec<u8>) -> Result<()> {
        let Some(stride) = key_len.checked_add(val_len) else {
            return Err(PgError::internal("fixed sorted run stride overflow"));
        };
        if stride == 0 || !bytes.len().is_multiple_of(stride) {
            return Err(PgError::internal("invalid fixed sorted run buffer"));
        }
        for chunk in bytes.chunks_exact(stride) {
            self.put_fresh(&chunk[..key_len], &chunk[key_len..])?;
        }
        Ok(())
    }

    /// Store a packed variable-width strictly ascending run of fresh entries on the overlay.
    fn put_sorted_packed(
        &mut self,
        key_offsets: Vec<u32>,
        val_offsets: Vec<u32>,
        keys: Vec<u8>,
        vals: Vec<u8>,
    ) -> Result<()> {
        if key_offsets.len() != val_offsets.len() {
            return Err(PgError::internal("invalid packed sorted run offsets"));
        }
        for i in 0..key_offsets.len().saturating_sub(1) {
            let k = &keys[key_offsets[i] as usize..key_offsets[i + 1] as usize];
            let v = &vals[val_offsets[i] as usize..val_offsets[i + 1] as usize];
            self.put_fresh(k, v)?;
        }
        Ok(())
    }

    /// Zero-allocation raw leaf scan over half-open `[start, end)`. Returns `Ok(false)` when the
    /// adapter cannot serve the range directly (caller falls back to `scan`).
    fn visit_prefix_raw(
        &self,
        _start: &[u8],
        _end: &[u8],
        _f: RawVisitor<'_>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Borrowed range scan under `view` (when `Some`) or the transaction's current view (when
    /// `None`), visiting up to `limit` `(key, value)` pairs in ascending bytewise order without
    /// forcing per-entry heap allocations. Callback returns `Ok(true)` to continue or `Ok(false)`
    /// to stop early.
    fn visit_range_in_view(
        &self,
        view: Option<&ReadView>,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
        f: RawVisitor<'_>,
    ) -> Result<()> {
        if limit == 0 {
            return Ok(());
        }
        match view {
            Some(view) => {
                for (k, v) in self.view_scan_vec(view, lower, upper, limit)? {
                    if !f(&k, &v)? {
                        break;
                    }
                }
                Ok(())
            }
            None => {
                let mut seen = 0usize;
                self.visit_range(lower, upper, &mut |k, v| {
                    seen += 1;
                    if !f(k, v)? {
                        return Ok(false);
                    }
                    Ok(seen < limit)
                })
            }
        }
    }

    /// Count live keys in half-open `[start, end)` without decoding tuples.
    fn count_prefix_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        let mut count = 0u64;
        for item in self.scan(std::ops::Bound::Included(start), std::ops::Bound::Excluded(end))? {
            let _ = item?;
            count += 1;
        }
        Ok(count)
    }

    /// Reserve a batch of `count` values from a non-cycling, positive-increment `CACHE 1` sequence
    /// in a single mutex lock acquisition. `Ok(None)` = fall back to per-row `seq_nextval`.
    fn reserve_sequence_batch(
        &mut self,
        _relid: RelId,
        _params: &SequenceParams,
        _count: usize,
    ) -> Result<Option<Vec<i64>>> {
        Ok(None)
    }

    // ---- statement read view (amendment exec-statement-snapshot) ------------------------------
    /// View of the transaction's writes as of now, or `None` when the adapter has none (its
    /// `view_*` reads then see the latest writes).
    fn open_read_view(&mut self) -> Option<ReadView> { None }
    /// [`ExecTxn::open_read_view`] that stays on the current snapshot when later statements take
    /// newer ones.
    fn open_pinned_view(&mut self) -> Result<Option<ReadView>> { Ok(None) }
    /// `view`, opened under the current snapshot, made to stay on it as [`ExecTxn::open_pinned_view`] does.
    fn pin_view(&self, view: &ReadView) -> Result<ReadView> { Ok(view.clone()) }
    /// The value of `key` counts as read although nobody fetched it (an index-only scan and its row):
    /// writers of the key conflict with a serializable transaction.
    fn note_read(&self, _key: &[u8]) -> Result<()> { Ok(()) }
    /// `get` that does not see writes made after `view` was opened. For query scans only:
    /// constraint checks and row locks must keep reading the latest version.
    fn view_get(&self, _view: &ReadView, key: &[u8]) -> Result<Option<Vec<u8>>> { self.get(key) }
    /// [`kv_scan_vec`] under the same rule as [`ExecTxn::view_get`].
    fn view_scan_vec(
        &self,
        _view: &ReadView,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let it: KvIter<'_> = self.scan(lower, upper)?;
        it.take(limit).collect()
    }
    /// Descending [`ExecTxn::view_scan_vec`]: up to `limit` pairs under `view` in reverse bytewise
    /// order.
    fn view_scan_rev_vec(
        &self,
        _view: &ReadView,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let it: KvIter<'_> = self.scan_rev(lower, upper)?;
        it.take(limit).collect()
    }
    /// A snapshot that outlives the statement (amendment exec-statement-snapshot), or `None` when
    /// the adapter has none (its `scan_frozen` then sees the latest writes).
    fn freeze(&mut self) -> Result<Option<FrozenView>> { Ok(None) }
    /// Every pair of the range as it was when `at` was taken.
    fn scan_frozen(
        &self,
        _at: &FrozenView,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scan(lower, upper)?.collect()
    }

    /// Whether `key` holds what only this transaction reads and no commit applies.
    /// `Txn::keep_frozen_contents`.
    fn keep_frozen_contents(&mut self, _relation: RelId) -> Result<()> { Ok(()) }

    fn is_private(&self, _key: &[u8]) -> bool { false }

    /// Entries as of the latest commit, merged with this transaction's writes. For constraint checks
    /// that hold a lock excluding concurrent writers of what they read.
    fn latest_scan_vec(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let it: KvIter<'_> = self.scan(lower, upper)?;
        it.take(limit).collect()
    }

    /// Read the latest committed data (plus own writes) until [`ExecTxn::end_latest_read`]; see
    /// `Txn::begin_latest_read` (amendment exec-latest-read). `None` when the adapter's reads
    /// already see the latest data.
    fn begin_latest_read(&mut self) -> Result<Option<TxnSnapshot>> { Ok(None) }
    fn end_latest_read(&mut self, _prior: TxnSnapshot) {}

    // ---- locking -----------------------------------------------------------------------------
    /// Lock `key` (exclusive row/key lock, `mode` = `ForUpdate` or `ForNoKeyUpdate` or
    /// `ForShare`/`ForKeyShare` for SELECT FOR ...) and return the latest committed value merged
    /// with own writes (see [`LatestRead`]). Waits for conflicting holders under `WaitPolicy::Block`
    /// subject to lock_timeout / deadlock detection / cancel. The caller decides what a value committed
    /// after the snapshot of a REPEATABLE READ transaction means: a unique key is looked up as of now, as
    /// in PG, and is then written with [`ExecTxn::put_fresh`]. Locking is no read of a SERIALIZABLE
    /// transaction (PG `_bt_check_unique`, `heap_lock_tuple`). For rows see [`ExecTxn::lock_and_read_latest`].
    fn lock_current(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LatestRead>;
    /// [`ExecTxn::lock_current`] that fails with 40001 under REPEATABLE READ / SERIALIZABLE when the value
    /// was changed after the transaction's snapshot.
    fn lock_and_read_latest(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LatestRead> {
        let read = self.lock_current(key, mode, policy)?;
        match &read {
            LatestRead::Locked { value, changed: true } if !self.isolation().uses_statement_snapshot() => {
                Err(if value.is_some() {
                    pgarbor_core::error::serialization_concurrent_update()
                } else {
                    pgarbor_core::error::serialization_concurrent_delete()
                })
            }
            _ => Ok(read),
        }
    }
    /// Whether another transaction that is still running deleted or replaced the row version `v`. A
    /// transaction that only locked it does not count.
    fn ended_by_other(&self, _relid: RelId, _v: &RowHeader) -> bool { false }
    /// See `Txn::removable_before`.
    fn removable_before(&self, _temporary: bool) -> u64 { u64::MAX }
    /// See `Txn::vacuum_removable_before`.
    fn vacuum_removable_before(&self, temporary: bool) -> u64 { self.removable_before(temporary) }
    /// See `Txn::dead_entries_marked_before`.
    fn dead_entries_marked_before(&self, _index: Oid) -> u64 { 0 }
    /// See `Txn::pending_list`.
    fn pending_list(&mut self, index: Oid, change: &mut dyn FnMut(&mut pgarbor_core::PendingList));

    /// See `Txn::mark_dead_entries`.
    fn mark_dead_entries(&self, _index: Oid, _xid: u64) -> bool { false }
    /// See `Txn::set_untracked_reads`.
    fn set_untracked_reads(&mut self, _on: bool) -> bool { false }
    /// See `SsiTracker::on_search`.
    fn note_search(&self, _index: Oid, _search: IndexItem) -> Result<IndexItems> { Ok(Vec::new()) }
    /// See `SsiTracker::on_index_key`.
    fn note_index_key(&self, _index: Oid, _key: IndexItem) -> Result<IndexItems> { Ok(Vec::new()) }
    /// This transaction does not see what `writer` wrote.
    fn conflict_with_writer(&self, _writer: TxnId) -> Result<()> { Ok(()) }
    /// Transaction `reader` does not see what this one wrote.
    fn conflict_with_reader(&self, _reader: TxnId) -> Result<()> { Ok(()) }
    /// See `TxnKv::get_untracked`.
    fn get_untracked(&self, key: &[u8]) -> Result<Option<Vec<u8>>> { self.get(key) }
    /// The value of `key` in the transaction's snapshot, without its own writes. None without a snapshot.
    fn snapshot_get(&self, _key: &[u8]) -> Result<Option<Vec<u8>>> { Ok(None) }
    /// Store an entry that only this transaction reads and no commit writes.
    fn put_private(&mut self, key: &[u8], value: &[u8]) -> Result<()> { self.put(key, value) }
    /// The statement is about to fail because of the value of `key`: a SERIALIZABLE transaction reports the
    /// serialization failure that writing the key would have been instead (PG `_bt_check_unique`).
    fn note_write(&self, _key: &[u8]) -> Result<()> { Ok(()) }
    /// Show `value` to other transactions under `key` until this one ends
    /// (`pgarbor_core::Txn::announce`). A single-session implementation has nobody to tell.
    fn announce(&mut self, _key: &[u8], _item: u64, _value: Vec<u8>) {}
    /// What other unfinished transactions announced under `key`.
    fn announced_by_others(&self, _key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> { Vec::new() }
    /// This transaction and its current subtransaction, to name a lock that stands for what the
    /// subtransaction did. A single-session implementation has nobody to tell apart.
    fn writer_id(&self) -> (u64, u32) { (0, 0) }
    /// Whether this transaction already holds a lock on `key`. A single-session implementation
    /// keeps no locks to give up.
    fn holds_key(&self, _key: &[u8]) -> bool { false }
    /// Release a lock that protects nothing read or written yet.
    fn release_key(&mut self, _key: &[u8]) -> Result<()> { Ok(()) }
    /// This transaction deletes row `rowid` to store it in another partition.
    fn move_row_away(&mut self, _relid: RelId, _rowid: u64) {}
    /// Whether a transaction that this one overlapped committed the move of row `rowid` to another partition.
    fn row_moved_away(&self, _relid: RelId, _rowid: u64) -> bool { false }
    /// Begin a speculative insertion: what is written until [`ExecTxn::speculative_end`] can be taken
    /// back. A single-session implementation never has to.
    fn speculative_begin(&mut self) -> Result<()> { Ok(()) }
    /// Confirm the speculative insertion (`keep`), or take back its writes and key locks.
    fn speculative_end(&mut self, keep: bool) -> Result<()> {
        if keep {
            Ok(())
        } else {
            Err(PgError::internal("this transaction cannot take back a speculative insertion"))
        }
    }
    /// Show the encoded row behind the unique key `key` of the speculative insertion.
    fn speculative_row(&mut self, _key: &[u8], _rowid: u64, _row: Vec<u8>) {}
    /// Wait out another transaction's speculative insertion of `key`. False when there is none.
    fn wait_for_speculative(&mut self, _key: &[u8]) -> Result<bool> { Ok(false) }
    /// The rows other unfinished transactions have shown behind `key`, as `(rowid, encoded row)`.
    fn rows_behind_key(&self, _key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> { Vec::new() }
    /// Wait until no other transaction holds a write lock on `key`, keeping no lock on it. False
    /// when `policy` does not block and there is such a writer.
    fn wait_for_key(&mut self, _key: &[u8], _policy: WaitPolicy) -> Result<bool> { Ok(true) }
    /// [`wait_for_key`](Self::wait_for_key) before an in-place update of a catalog row: false for
    /// an autovacuum worker when another transaction holds the row, which then skips the update.
    fn wait_for_inplace_update(&mut self, _key: &[u8]) -> Result<bool> { Ok(true) }
    /// Table-level lock (DML: `RowExclusive`/`AccessShare`; DDL: `AccessExclusive`; LOCK TABLE: any).
    /// Returns false only for `NoWait`/`SkipLocked` when the lock is not available.
    /// How many table locks the transaction has newly taken (core `Txn::relation_locks_taken`).
    fn relation_locks_taken(&self) -> u64 { 0 }
    fn lock_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool>;
    /// [`ExecTxn::lock_relation`] for a statement that finds out itself, with [`ExecTxn::catalog_moved_on`], whether
    /// it still means this relation: a stale snapshot is no error here.
    fn lock_named_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> { self.lock_relation(relid, mode, policy) }
    /// Lock an index or a child of a table that is locked already, or a table a check reads. True when it waited
    /// and others have committed since the statement's snapshot.
    fn lock_more(&mut self, _relid: RelId, _mode: LockMode) -> Result<bool> { Ok(false) }
    /// Release one successful `lock_relation` of this statement before the transaction ends
    /// (PG `UnlockRelationOid`).
    fn unlock_relation(&mut self, relid: RelId, mode: LockMode) -> Result<()>;
    /// A table lock that outlives the transaction, for a statement that commits and goes on. Waits for
    /// conflicting holders; the statement gives it back with `unlock_relation_session`, on failure too.
    fn lock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()>;
    fn unlock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()>;
    /// A schema change took a table lock with [`ExecTxn::lock_relation`]. [`ExecTxn::lock_ddl`] gives
    /// these back, and restarts the statement, rather than wait for the catalog lock while holding them.
    fn note_schema_lock(&mut self, _relid: RelId, _mode: LockMode) {}
    /// Take the per-branch catalog write lock (`pgarbor_catalog::ddl_lock_key()`), protocol step 1 of
    /// the catalog contract. If another transaction committed catalog changes after this statement's
    /// snapshot, fails with [`crate::error::catalog_retry`] (the session re-snapshots and re-binds
    /// under READ COMMITTED; under REPEATABLE READ / SERIALIZABLE that is the final 40001).
    fn lock_ddl(&mut self) -> Result<()>;
    /// [`ExecTxn::lock_ddl`] for a change that can also be left to a later run: it neither waits nor asks
    /// for a restart. False when another transaction holds the lock or has changed the catalog since the
    /// statement's snapshot. `shared_catalogs` takes their lock as well.
    fn try_lock_ddl(&mut self, shared_catalogs: bool) -> Result<bool>;
    /// [`ExecTxn::lock_ddl`] for a change that is left out when another transaction holds the lock: false
    /// then, without waiting. A catalog that has changed restarts the statement as `lock_ddl` does.
    fn lock_ddl_if_free(&mut self) -> Result<bool> { self.lock_ddl().map(|()| true) }
    /// Make the following [`ExecTxn::lock_ddl`] calls share the lock with other parallel DDL (or not).
    /// Returns the previous setting.
    fn set_parallel_ddl(&mut self, _on: bool) -> bool { false }
    fn parallel_ddl(&self) -> bool { false }
    /// Keep other transactions from creating a relation or type of this name until this one ends.
    fn lock_object_name(&mut self, _namespace: Oid, _name: &str) -> Result<()> { Ok(()) }
    /// Take the write lock of the shared catalogs (`pgarbor_catalog::shared_ddl_lock_key()`), which
    /// every database of the branch contends for. Same outcome as [`ExecTxn::lock_ddl`]. Taken after
    /// it, so the two locks are always acquired in one order.
    fn lock_shared_ddl(&mut self) -> Result<()>;
    /// Create the data tree of a new logical database at commit.
    fn create_database(&mut self, oid: Oid, source: DatabaseSource) -> Result<()>;
    /// Remove the data tree of a logical database at commit.
    fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()>;
    /// Authenticated roles of the other sessions connected to database `oid`.
    fn other_database_session_roles(&self, oid: Oid) -> Vec<Oid>;
    /// Check after locking the entire rewrite set and before any mutation: the snapshot has the latest
    /// rows of `tables`. A transaction snapshot that lacks some fails with 40001.
    fn ensure_rewrite_snapshot(&mut self, tables: &[RelId]) -> Result<()>;

    /// Like [`ExecTxn::ensure_rewrite_snapshot`], for DDL that reads all rows of `tables`, which are
    /// locked: PostgreSQL reads them with the latest snapshot whatever the transaction's is. When the
    /// transaction snapshot has to stay and lacks some, the latest one takes its place until
    /// [`ExecTxn::end_latest_read`] gets the returned one back.
    fn begin_table_read(&mut self, _tables: &[RelId]) -> Result<Option<TxnSnapshot>> { Ok(None) }

    // Index builds beside writers (`concurrent_index`). The defaults are for adapters whose
    // transaction is the only one.

    /// The data snapshot statements read under now, to compare with a later one.
    fn data_snapshot(&self) -> Option<TxnSnapshot> { None }
    /// Read under the latest committed data from now on (READ COMMITTED only).
    fn refresh_snapshot(&mut self) -> Result<()> { Ok(()) }
    /// See `Txn::push_statement_snapshot`.
    fn push_statement_snapshot(&mut self) -> Result<Option<OuterSnapshot>> { Ok(None) }
    /// See `Txn::pop_statement_snapshot`.
    fn pop_statement_snapshot(&mut self, _outer: OuterSnapshot) -> Result<()> { Ok(()) }
    /// See `Txn::output_left`.
    fn output_left(&self) -> bool { false }
    fn set_output_left(&mut self, _left: bool) -> bool { false }
    /// See `Txn::set_named_before_restart`.
    fn set_named_before_restart(&mut self, _named: Option<(String, u32)>) {}
    fn take_named_before_restart(&mut self) -> Option<(String, u32)> { None }
    /// See `Txn::writes_so_far`.
    fn writes_so_far(&self) -> u64 { 0 }
    /// See `Txn::hide_snapshot`.
    fn hide_snapshot(&mut self) {}
    /// See `Txn::wait_for_lockers`: the snapshot is gone afterwards, until [`ExecTxn::refresh_snapshot`].
    fn wait_for_lockers(&mut self, _relids: &[RelId], _mode: LockMode) -> Result<()> { Ok(()) }
    /// Wait for the transactions that read under a snapshot as old as `limit`.
    fn wait_for_readers_as_of(&mut self, _limit: &TxnSnapshot) -> Result<()> { Ok(()) }
    /// [`ExecTxn::wait_for_readers_as_of`]; the snapshot is gone afterwards, as with
    /// [`ExecTxn::wait_for_lockers`].
    fn wait_for_older_snapshots(&mut self, _limit: &TxnSnapshot) -> Result<()> { Ok(()) }
    /// The keys in `[lower, upper)` whose committed value now is not the one in `since`.
    fn changed_keys(&self, _since: &TxnSnapshot, _lower: &[u8], _upper: Option<&[u8]>) -> Result<Vec<Vec<u8>>> { Ok(Vec::new()) }
    /// See `Txn::write_if_unchanged`.
    fn write_if_unchanged(&mut self, key: &[u8], value: Option<&[u8]>, _unchanged: &[&[u8]]) -> Result<()> {
        match value {
            Some(value) => self.put(key, value),
            None => self.delete(key).map(drop),
        }
    }
    /// 55006 when another session is connected to database `oid`, called `name`.
    fn require_unused_database(&self, oid: Oid, name: &str) -> Result<()>;
    /// The latest committed rows of another database, `None` for one that stores none.
    fn committed_database(&self, oid: Oid) -> Result<Option<Box<dyn KvRead>>>;

    /// See `Txn::mark_attempt`; `None` where there is nothing to undo with.
    fn mark_attempt(&mut self) -> Result<Option<AttemptMark>> { Ok(None) }
    /// Keep or abandon what was done since the mark.
    fn end_attempt(&mut self, _mark: Option<AttemptMark>, _abandoned: bool) -> Result<()> { Ok(()) }

    /// Whether `relid` was truncated, rewritten or dropped after the snapshot of this statement.
    fn storage_replaced(&self, _relid: RelId) -> bool { false }

    /// Whether catalog changes committed since the statement was bound matter to writing `relid`.
    fn catalog_change_concerns(&self, _relid: RelId) -> Result<bool> { Ok(true) }

    /// Whether catalog changes were committed since the statement read the catalog: it starts again
    /// (`error::catalog_retry`).
    fn catalog_moved_on(&self) -> Result<bool> { Ok(false) }
    /// See `pgarbor_core::Txn::pin_snapshot`. A transaction without snapshots has nothing to pin.
    fn pin_snapshot(&mut self) {}
    fn exchange_pinned_snapshot(&mut self) -> bool { false }
    fn unpin_snapshot(&mut self) {}
    /// `pg_advisory_*` family (core `locks::advisory`). `wait = false` = the `pg_try_*` forms.
    fn advisory_lock(&mut self, key: AdvisoryKey, mode: AdvisoryMode, scope: AdvisoryScope, wait: bool) -> Result<bool>;
    fn advisory_unlock(&mut self, key: AdvisoryKey, mode: AdvisoryMode) -> Result<UnlockResult>;
    fn advisory_unlock_all(&mut self) -> Result<()>;

    // ---- ids / sequences ---------------------------------------------------------------------
    /// Fresh OID for a catalog object (core `alloc::next_oid`, non-transactional). `seed` must be
    /// `pgarbor_catalog::persist::oid_seed`-like: smallest OID above every catalog OID.
    fn alloc_oid(&mut self, seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid>;
    /// A new attribute version above `above` (core `Engine::next_attribute_version`, non-transactional).
    fn next_attribute_version(&mut self, above: u64) -> Result<u64>;
    /// `nextval` (core `sequence::store::nextval`).
    fn seq_nextval(&mut self, relid: RelId, params: &SequenceParams) -> Result<i64>;
    /// `setval(seq, value, is_called)`; returns `value`.
    fn seq_setval(&mut self, relid: RelId, params: &SequenceParams, value: i64, is_called: bool) -> Result<i64>;
    /// `currval`: 55000 `currval of sequence "s" is not yet defined in this session`.
    fn seq_currval(&self, relid: RelId, name: &str) -> Result<i64>;
    /// `lastval`, with the sequence it belongs to: 55000 `lastval is not yet defined in this session`.
    fn seq_lastval(&self) -> Result<(RelId, i64)>;
    /// Visible state for `SELECT * FROM seq` / `pg_sequences`.
    fn seq_state(&self, relid: RelId) -> Result<SequenceState>;
    /// CREATE SEQUENCE: transactional initial state `(start, 0, false)`.
    fn seq_create(&mut self, relid: RelId, params: &SequenceParams) -> Result<()>;
    /// ALTER SEQUENCE RESTART: next `nextval` returns `value`.
    fn seq_restart(&mut self, relid: RelId, value: i64) -> Result<()>;
    /// DROP SEQUENCE: delete the state.
    fn seq_drop(&mut self, relid: RelId) -> Result<()>;

    /// The current subtransaction created `table`, or (`created` = false) gave it new storage.
    fn note_new_storage(&mut self, _table: RelId, _created: bool) {}
    /// A temporary relation is dropped (core `Txn::note_temp_drop`).
    fn note_temp_drop(&mut self) {}
    /// The relation has other contents for older snapshots too once this commits.
    fn note_storage_change(&mut self, _relation: RelId, _change: StorageChange) {}
    /// Whether the current subtransaction or a committed child of it did so (core `Txn::has_new_storage`).
    fn has_new_storage(&self, _table: RelId) -> bool { false }

    // ---- internal subtransactions (amendment exec-10) ----------------------------------------
    /// Start an internal subtransaction (PL/pgSQL exception block); legal in implicit transactions.
    /// The cumulative statistics, `None` for a view that keeps none.
    fn stats(&self) -> Option<&pgarbor_common::relstats::TxnStats> { None }

    /// Returns the token for [`ExecTxn::subxact_release`] / [`ExecTxn::subxact_rollback`].
    fn subxact_begin(&mut self) -> Result<usize> { Err(PgError::unimplemented("EXE-06", "subtransactions in this transaction view")) }
    /// Keep the subtransaction's writes (they become part of the enclosing level).
    fn subxact_release(&mut self, _token: usize) -> Result<()> { Err(PgError::unimplemented("EXE-06", "subtransactions in this transaction view")) }
    /// Undo the subtransaction's writes and locks; the transaction stays usable.
    fn subxact_rollback(&mut self, _token: usize) -> Result<()> { Err(PgError::unimplemented("EXE-06", "subtransactions in this transaction view")) }
}
