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
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_core::attempt::AttemptMark;
use pgarbor_core::later::StorageChange;
use pgarbor_core::ssi::{IndexItem, IndexItems};
use pgarbor_core::txn::DatabaseSource;
use std::cell::Cell;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_catalog::model::{CatalogObject, ObjKind};
use pgarbor_catalog::persist::codec::decode_object;
use pgarbor_catalog::persist::keys::CatalogKey;
use pgarbor_common::{KvIter, KvRead, KvWrite, Oid, PgError, RelId, Result, RowHeader, TxnId};
use pgarbor_core::txn::{OuterSnapshot, TxnSnapshot};
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope, LockMode, UnlockResult};
use pgarbor_core::FrozenView;
use pgarbor_core::sequence::store as seqstore;
use pgarbor_core::sequence::{SequenceParams, SequenceState};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::versions::NewRows;
use pgarbor_core::{IsolationLevel, LockOutcome, Replaced, TxnKv, WaitPolicy};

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
    fn parallel_reader(&self) -> Option<&pgarbor_core::txn::Txn> {
        None
    }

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
    fn control_data(&self) -> Result<Option<pgarbor_catalog::session::ControlData>> {
        Ok(None)
    }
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
    fn set_transaction_modes(&mut self, modes: &pgarbor_sql::ir::TxnModes, no_query_yet: bool) -> Result<()> {
        let _ = (modes, no_query_yet);
        Err(PgError::unimplemented("EXE-39", "transaction control inside procedures"))
    }
    /// Live transaction mode, or None for adapters that only expose the session setting.
    fn transaction_deferrable(&self) -> Option<bool> {
        None
    }
    /// Poll cancel / terminate / statement timeout (57014 / FATAL 57P01). Call at least once per
    /// 1024 rows in every loop that can run long.
    fn check_interrupts(&self) -> Result<()>;
    /// 25006 `cannot execute <command> in a read-only transaction` when read-only.
    fn check_writable(&self, command: &str) -> Result<()>;
    /// Permit writes in a read-only transaction while a temporary relation is written. Returns the
    /// previous setting, which the caller restores.
    fn set_temp_writes(&mut self, on: bool) -> bool {
        let _ = on;
        false
    }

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
    fn alloc_placed_slots(&mut self, relid: RelId, sizes: &[u32], _reserve: u32) -> Result<Vec<u64>> {
        Ok(self.alloc_slots(relid, sizes.len() as u64)?.collect())
    }
    /// What was written to `relid` so far (core `Txn::rows_written`); `None` if nobody counts.
    fn rows_written(&self, _relid: RelId) -> Result<Option<RowsWritten>> {
        Ok(None)
    }
    /// Whether a row of `relid` can have another slot than its row id (core `Txn::rows_moved`).
    fn rows_moved(&self, _relid: RelId) -> Result<bool> {
        Ok(true)
    }
    /// Slots for the new versions of `n` existing rows.
    fn alloc_slots(&mut self, relid: RelId, n: u64) -> Result<Range<u64>>;
    /// The slot of the new version of one existing row, whose old version is on the page with the slots
    /// `page` (core `Txn::alloc_slot_near`).
    fn alloc_slot_near(&mut self, relid: RelId, _page: Range<u64>, _size: u32, _reserve: u32) -> Result<u64> {
        Ok(self.alloc_slots(relid, 1)?.start)
    }
    /// Keep the pages of these slots from being pruned until the mark returned here is given to
    /// `unpin_pages` (core `Txn::pin_pages`).
    fn pin_pages(&mut self, _relid: RelId, _slots: [Option<u64>; 2]) -> usize {
        0
    }
    fn unpin_pages(&mut self, _mark: usize) {}
    /// VACUUM is going to look for slots without a version (core `Txn::begin_free_slots`).
    fn begin_free_slots(&mut self, _relid: RelId) -> Result<Option<FreeSlots>> {
        Ok(None)
    }
    /// See `Txn::has_restored_prepared`.
    fn has_restored_prepared(&self) -> bool {
        false
    }
    /// It found these, given as ranges (core `Txn::free_slots`).
    fn free_slots(&mut self, _relid: RelId, _end: u64, _runs: &[Range<u64>], _rooms: &[PageRoom]) {}
    /// The table is about to be written again from empty: its slots start at 1.
    fn new_storage(&mut self, _relid: RelId) {}
    /// Id of the current (sub)transaction, which stamps the rows it writes.
    fn write_xid(&mut self) -> u64 {
        self.txn_id()
    }
    /// Whether `xid` is this transaction or a subtransaction of it.
    fn is_own_xid(&self, xid: u64) -> bool {
        xid == self.txn_id()
    }
    /// Command id of a statement that writes or locks rows; every call gives a new one.
    fn next_command(&mut self) -> Result<u32> {
        Ok(0)
    }
    /// This transaction locked the row version `v`.
    fn lock_version(&mut self, _relid: RelId, _v: &RowHeader, _mode: LockMode) {}
    /// Command `cid` deletes or replaces the row version `v` under the row lock `mode`: the `xmax` of a
    /// replacement.
    fn end_version(&mut self, _relid: RelId, _v: &RowHeader, _cid: u32, _mode: LockMode) -> u64 {
        0
    }
    /// `pg_export_snapshot()`: the identifier under which other transactions can import the snapshot.
    fn export_snapshot(&mut self) -> Result<String> {
        Err(PgError::unimplemented("CORE-SNAPSHOT-EXPORT", "pg_export_snapshot without an engine"))
    }
    /// How the row version `v` was replaced, `None` if no transaction did.
    fn version_replaced(&self, _relid: RelId, _v: &RowHeader) -> Option<Replaced> {
        None
    }
    /// See `pgarbor_core::Txn::note_replaced`.
    fn note_replaced(&mut self, _relid: RelId, _rowid: u64, _old: &RowHeader) {}
    /// See `pgarbor_core::Txn::rekeyed_since_snapshot`.
    fn rekeyed_since_snapshot(&self, _relid: RelId, _rowid: u64) -> bool {
        false
    }
    /// `xmax` and `cmin`/`cmax` of the row version `v` as of now.
    fn version_state(&self, _relid: RelId, v: &RowHeader) -> (u64, u32) {
        (v.xmax, v.cid)
    }
    /// Insert a key whose uniqueness is guaranteed by construction (a heap row key built from a row
    /// id just returned by [`ExecTxn::alloc_rowids`], or a brand-new index entry of such a row's
    /// non-unique index): no key lock, no outcome check (core `TxnKv::put_fresh`).
    fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    /// Delete a key only the holder of a row it already locked writes (core `TxnKv::delete_fresh`).
    fn delete_fresh(&mut self, key: &[u8]) -> Result<()> {
        self.delete(key).map(|_| ())
    }
    /// Write an existing heap row with an explicitly selected NO KEY UPDATE mode.
    fn put_no_key_update(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.put(key, value)
    }

    /// Delete a key when the caller does not need to know whether it existed. Adapters may avoid
    /// reading/materializing the old value while preserving the write protocol.
    fn delete_without_existence_read(&mut self, key: &[u8]) -> Result<()> {
        self.delete(key).map(|_| ())
    }

    /// Whether bulk overlay operations (`delete_range`, `put_sorted_fresh`) are currently safe
    /// (no undo logging / savepoints, no open read views, no speculative token, not SERIALIZABLE).
    fn can_bulk_write(&mut self) -> bool {
        false
    }

    /// Whether bulk sorted-run inserts (`put_sorted_*`) are currently safe (implicit transaction,
    /// no open read views, no savepoints/subxacts, no speculative token, not SERIALIZABLE).
    /// Takes `&mut self` to match [`ExecTxn::can_bulk_write`] and `TxnKv::can_bulk_insert`
    /// (`Overlay::has_open_views` prunes dead weak views). Unlike `can_bulk_write`, attempt undo
    /// logging is permitted because sorted runs record an O(1) undo sentinel.
    fn can_bulk_insert(&mut self) -> bool {
        false
    }

    /// Whether any other session currently holds or waits on a key lock under any of `prefixes`.
    fn has_other_key_locks_with_prefixes(&self, _prefixes: &[&[u8]]) -> bool {
        true
    }

    /// Record a half-open `[start, end)` range deletion on the overlay.
    fn delete_range(&mut self, _start: &[u8], _end: &[u8]) -> Result<()> {
        Err(PgError::internal("delete_range unsupported in this transaction view"))
    }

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
    fn open_read_view(&mut self) -> Option<ReadView> {
        None
    }
    /// [`ExecTxn::open_read_view`] that stays on the current snapshot when later statements take
    /// newer ones.
    fn open_pinned_view(&mut self) -> Result<Option<ReadView>> {
        Ok(None)
    }
    /// `view`, opened under the current snapshot, made to stay on it as [`ExecTxn::open_pinned_view`] does.
    fn pin_view(&self, view: &ReadView) -> Result<ReadView> {
        Ok(view.clone())
    }
    /// The value of `key` counts as read although nobody fetched it (an index-only scan and its row):
    /// writers of the key conflict with a serializable transaction.
    fn note_read(&self, _key: &[u8]) -> Result<()> {
        Ok(())
    }
    /// `get` that does not see writes made after `view` was opened. For query scans only:
    /// constraint checks and row locks must keep reading the latest version.
    fn view_get(&self, _view: &ReadView, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key)
    }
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
    fn freeze(&mut self) -> Result<Option<FrozenView>> {
        Ok(None)
    }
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
    fn keep_frozen_contents(&mut self, _relation: RelId) -> Result<()> {
        Ok(())
    }

    fn is_private(&self, _key: &[u8]) -> bool {
        false
    }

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
    fn begin_latest_read(&mut self) -> Result<Option<TxnSnapshot>> {
        Ok(None)
    }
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
    fn ended_by_other(&self, _relid: RelId, _v: &RowHeader) -> bool {
        false
    }
    /// See `Txn::removable_before`.
    fn removable_before(&self, _temporary: bool) -> u64 {
        u64::MAX
    }
    /// See `Txn::vacuum_removable_before`.
    fn vacuum_removable_before(&self, temporary: bool) -> u64 {
        self.removable_before(temporary)
    }
    /// See `Txn::dead_entries_marked_before`.
    fn dead_entries_marked_before(&self, _index: Oid) -> u64 {
        0
    }
    /// See `Txn::pending_list`.
    fn pending_list(&mut self, index: Oid, change: &mut dyn FnMut(&mut pgarbor_core::PendingList));

    /// See `Txn::mark_dead_entries`.
    fn mark_dead_entries(&self, _index: Oid, _xid: u64) -> bool {
        false
    }
    /// See `Txn::set_untracked_reads`.
    fn set_untracked_reads(&mut self, _on: bool) -> bool {
        false
    }
    /// See `SsiTracker::on_search`.
    fn note_search(&self, _index: Oid, _search: IndexItem) -> Result<IndexItems> {
        Ok(Vec::new())
    }
    /// See `SsiTracker::on_index_key`.
    fn note_index_key(&self, _index: Oid, _key: IndexItem) -> Result<IndexItems> {
        Ok(Vec::new())
    }
    /// This transaction does not see what `writer` wrote.
    fn conflict_with_writer(&self, _writer: TxnId) -> Result<()> {
        Ok(())
    }
    /// Transaction `reader` does not see what this one wrote.
    fn conflict_with_reader(&self, _reader: TxnId) -> Result<()> {
        Ok(())
    }
    /// See `TxnKv::get_untracked`.
    fn get_untracked(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key)
    }
    /// The value of `key` in the transaction's snapshot, without its own writes. None without a snapshot.
    fn snapshot_get(&self, _key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Store an entry that only this transaction reads and no commit writes.
    fn put_private(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.put(key, value)
    }
    /// The statement is about to fail because of the value of `key`: a SERIALIZABLE transaction reports the
    /// serialization failure that writing the key would have been instead (PG `_bt_check_unique`).
    fn note_write(&self, _key: &[u8]) -> Result<()> {
        Ok(())
    }
    /// Show `value` to other transactions under `key` until this one ends
    /// (`pgarbor_core::Txn::announce`). A single-session implementation has nobody to tell.
    fn announce(&mut self, _key: &[u8], _item: u64, _value: Vec<u8>) {}
    /// What other unfinished transactions announced under `key`.
    fn announced_by_others(&self, _key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        Vec::new()
    }
    /// This transaction and its current subtransaction, to name a lock that stands for what the
    /// subtransaction did. A single-session implementation has nobody to tell apart.
    fn writer_id(&self) -> (u64, u32) {
        (0, 0)
    }
    /// Whether this transaction already holds a lock on `key`. A single-session implementation
    /// keeps no locks to give up.
    fn holds_key(&self, _key: &[u8]) -> bool {
        false
    }
    /// Release a lock that protects nothing read or written yet.
    fn release_key(&mut self, _key: &[u8]) -> Result<()> {
        Ok(())
    }
    /// This transaction deletes row `rowid` to store it in another partition.
    fn move_row_away(&mut self, _relid: RelId, _rowid: u64) {}
    /// Whether a transaction that this one overlapped committed the move of row `rowid` to another partition.
    fn row_moved_away(&self, _relid: RelId, _rowid: u64) -> bool {
        false
    }
    /// Begin a speculative insertion: what is written until [`ExecTxn::speculative_end`] can be taken
    /// back. A single-session implementation never has to.
    fn speculative_begin(&mut self) -> Result<()> {
        Ok(())
    }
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
    fn wait_for_speculative(&mut self, _key: &[u8]) -> Result<bool> {
        Ok(false)
    }
    /// The rows other unfinished transactions have shown behind `key`, as `(rowid, encoded row)`.
    fn rows_behind_key(&self, _key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        Vec::new()
    }
    /// Wait until no other transaction holds a write lock on `key`, keeping no lock on it. False
    /// when `policy` does not block and there is such a writer.
    fn wait_for_key(&mut self, _key: &[u8], _policy: WaitPolicy) -> Result<bool> {
        Ok(true)
    }
    /// [`wait_for_key`](Self::wait_for_key) before an in-place update of a catalog row: false for
    /// an autovacuum worker when another transaction holds the row, which then skips the update.
    fn wait_for_inplace_update(&mut self, _key: &[u8]) -> Result<bool> {
        Ok(true)
    }
    /// Table-level lock (DML: `RowExclusive`/`AccessShare`; DDL: `AccessExclusive`; LOCK TABLE: any).
    /// Returns false only for `NoWait`/`SkipLocked` when the lock is not available.
    /// How many table locks the transaction has newly taken (core `Txn::relation_locks_taken`).
    fn relation_locks_taken(&self) -> u64 {
        0
    }
    fn lock_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool>;
    /// [`ExecTxn::lock_relation`] for a statement that finds out itself, with [`ExecTxn::catalog_moved_on`], whether
    /// it still means this relation: a stale snapshot is no error here.
    fn lock_named_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> {
        self.lock_relation(relid, mode, policy)
    }
    /// Lock an index or a child of a table that is locked already, or a table a check reads. True when it waited
    /// and others have committed since the statement's snapshot.
    fn lock_more(&mut self, _relid: RelId, _mode: LockMode) -> Result<bool> {
        Ok(false)
    }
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
    fn lock_ddl_if_free(&mut self) -> Result<bool> {
        self.lock_ddl().map(|()| true)
    }
    /// Make the following [`ExecTxn::lock_ddl`] calls share the lock with other parallel DDL (or not).
    /// Returns the previous setting.
    fn set_parallel_ddl(&mut self, _on: bool) -> bool {
        false
    }
    fn parallel_ddl(&self) -> bool {
        false
    }
    /// Keep other transactions from creating a relation or type of this name until this one ends.
    fn lock_object_name(&mut self, _namespace: Oid, _name: &str) -> Result<()> {
        Ok(())
    }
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
    fn begin_table_read(&mut self, _tables: &[RelId]) -> Result<Option<TxnSnapshot>> {
        Ok(None)
    }

    // Index builds beside writers (`concurrent_index`). The defaults are for adapters whose
    // transaction is the only one.

    /// The data snapshot statements read under now, to compare with a later one.
    fn data_snapshot(&self) -> Option<TxnSnapshot> {
        None
    }
    /// Read under the latest committed data from now on (READ COMMITTED only).
    fn refresh_snapshot(&mut self) -> Result<()> {
        Ok(())
    }
    /// See `Txn::push_statement_snapshot`.
    fn push_statement_snapshot(&mut self) -> Result<Option<OuterSnapshot>> {
        Ok(None)
    }
    /// See `Txn::pop_statement_snapshot`.
    fn pop_statement_snapshot(&mut self, _outer: OuterSnapshot) -> Result<()> {
        Ok(())
    }
    /// See `Txn::output_left`.
    fn output_left(&self) -> bool {
        false
    }
    fn set_output_left(&mut self, _left: bool) -> bool {
        false
    }
    /// See `Txn::set_named_before_restart`.
    fn set_named_before_restart(&mut self, _named: Option<(String, u32)>) {}
    fn take_named_before_restart(&mut self) -> Option<(String, u32)> {
        None
    }
    /// See `Txn::writes_so_far`.
    fn writes_so_far(&self) -> u64 {
        0
    }
    /// See `Txn::hide_snapshot`.
    fn hide_snapshot(&mut self) {}
    /// See `Txn::wait_for_lockers`: the snapshot is gone afterwards, until [`ExecTxn::refresh_snapshot`].
    fn wait_for_lockers(&mut self, _relids: &[RelId], _mode: LockMode) -> Result<()> {
        Ok(())
    }
    /// Wait for the transactions that read under a snapshot as old as `limit`.
    fn wait_for_readers_as_of(&mut self, _limit: &TxnSnapshot) -> Result<()> {
        Ok(())
    }
    /// [`ExecTxn::wait_for_readers_as_of`]; the snapshot is gone afterwards, as with
    /// [`ExecTxn::wait_for_lockers`].
    fn wait_for_older_snapshots(&mut self, _limit: &TxnSnapshot) -> Result<()> {
        Ok(())
    }
    /// The keys in `[lower, upper)` whose committed value now is not the one in `since`.
    fn changed_keys(&self, _since: &TxnSnapshot, _lower: &[u8], _upper: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
        Ok(Vec::new())
    }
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
    fn mark_attempt(&mut self) -> Result<Option<AttemptMark>> {
        Ok(None)
    }
    /// Keep or abandon what was done since the mark.
    fn end_attempt(&mut self, _mark: Option<AttemptMark>, _abandoned: bool) -> Result<()> {
        Ok(())
    }

    /// Whether `relid` was truncated, rewritten or dropped after the snapshot of this statement.
    fn storage_replaced(&self, _relid: RelId) -> bool {
        false
    }

    /// Whether catalog changes committed since the statement was bound matter to writing `relid`.
    fn catalog_change_concerns(&self, _relid: RelId) -> Result<bool> {
        Ok(true)
    }

    /// Whether catalog changes were committed since the statement read the catalog: it starts again
    /// (`error::catalog_retry`).
    fn catalog_moved_on(&self) -> Result<bool> {
        Ok(false)
    }
    /// See `pgarbor_core::Txn::pin_snapshot`. A transaction without snapshots has nothing to pin.
    fn pin_snapshot(&mut self) {}
    fn exchange_pinned_snapshot(&mut self) -> bool {
        false
    }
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
    fn has_new_storage(&self, _table: RelId) -> bool {
        false
    }

    // ---- internal subtransactions (amendment exec-10) ----------------------------------------
    /// Start an internal subtransaction (PL/pgSQL exception block); legal in implicit transactions.
    /// The cumulative statistics, `None` for a view that keeps none.
    fn stats(&self) -> Option<&pgarbor_common::relstats::TxnStats> {
        None
    }

    /// Returns the token for [`ExecTxn::subxact_release`] / [`ExecTxn::subxact_rollback`].
    fn subxact_begin(&mut self) -> Result<usize> {
        Err(PgError::unimplemented("EXE-06", "subtransactions in this transaction view"))
    }
    /// Keep the subtransaction's writes (they become part of the enclosing level).
    fn subxact_release(&mut self, _token: usize) -> Result<()> {
        Err(PgError::unimplemented("EXE-06", "subtransactions in this transaction view"))
    }
    /// Undo the subtransaction's writes and locks; the transaction stays usable.
    fn subxact_rollback(&mut self, _token: usize) -> Result<()> {
        Err(PgError::unimplemented("EXE-06", "subtransactions in this transaction view"))
    }
}

/// Convenience used by scans: read the rows of `[start, end)` without holding the iterator across
/// calls (module docs of [`crate::rowstore`]).
pub fn kv_scan_vec(
    kv: &dyn KvRead,
    lower: std::ops::Bound<&[u8]>,
    upper: std::ops::Bound<&[u8]>,
    limit: usize,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let it: KvIter<'_> = kv.scan(lower, upper)?;
    let mut out = Vec::new();
    for item in it {
        out.push(item?);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// ROW EXCLUSIVE on a sequence being advanced (PG `init_sequence`), so ALTER SEQUENCE and DROP wait.
/// After a wait the caller's sequence parameters may be stale: the statement starts again. Unlike DML
/// this does not look at the catalog otherwise: `nextval` keeps working in an older snapshot.
fn lock_sequence(kv: &mut TxnKv<'_>, relid: RelId) -> Result<()> {
    kv.txn().check_not_failed()?;
    let mode = LockMode::RowExclusive;
    if kv.txn_mut().lock_relation(relid, mode, WaitPolicy::NoWait)? != pgarbor_core::AcquireResult::NotAvailable {
        return Ok(());
    }
    kv.txn_mut().lock_relation(relid, mode, WaitPolicy::Block)?;
    if kv.txn().isolation().uses_statement_snapshot() && !kv.txn().output_left() && !kv.txn().snapshot_matches_head(None)? {
        return Err(crate::error::catalog_retry());
    }
    Ok(())
}

/// Whether catalog changes committed since the statement was bound matter to writing `relid`. Other sessions
/// creating and dropping what the statement does not use must not start it again.
pub fn catalog_change_concerns(kv: &TxnKv<'_>, relid: RelId) -> Result<bool> {
    let (local, shared) = (pgarbor_catalog::ddl_lock_key(), pgarbor_catalog::shared_ddl_lock_key());
    if kv.txn().catalog_matches_head(&[&local, &shared])? {
        return Ok(false);
    }
    if !kv.txn().storage_matches_head(relid) {
        return Ok(true);
    }
    // With catalog changes of its own the transaction holds the lock: nobody else commits any.
    let basis = kv.txn().statement_basis().filter(|_| !kv.txn().holds_key(&local));
    let Some(bound) = basis.as_ref().and_then(|b| b.0.downcast_ref::<CatalogSnapshot>()) else { return Ok(true) };
    let head = pgarbor_catalog::persist::load_data(&crate::ddl_driver::LatestCatalog { txn: kv })?;
    Ok(pgarbor_catalog::invalidation::writes_differ(bound.data(), &head, relid))
}

/// Move the statement snapshot to the latest commit. If the catalog the statement was bound against
/// changed since, the statement starts again. False when the snapshot had to stay.
fn renew_snapshot(kv: &mut TxnKv<'_>) -> Result<bool> {
    if kv.txn().snapshot_matches_head(None)? {
        return Ok(true);
    }
    let (local, shared) = (pgarbor_catalog::ddl_lock_key(), pgarbor_catalog::shared_ddl_lock_key());
    if kv.txn().snapshot_matches_head(Some(&[&local, &shared]))? {
        kv.txn_mut().renew_statement_snapshot()?;
        return Ok(true);
    }
    // With the lock on this database's catalog the statement may have written rows, which a restart
    // would not undo. Only the shared catalogs can have changed then.
    if kv.txn().catalog_written_this_statement() || kv.txn().output_left() { Ok(false) } else { Err(crate::error::catalog_retry()) }
}

/// Lock a catalog version key for the rest of the transaction; a version committed after this
/// statement's snapshot makes the statement start again, unless it has already written catalog rows. Parallel DDL shares the lock, everything else takes it alone.
fn lock_catalog_version(kv: &mut TxnKv<'_>, key: &[u8], mode: LockMode) -> Result<()> {
    let written = kv.txn().catalog_written_this_statement();
    match kv.txn_mut().lock_key(key, mode, WaitPolicy::Block)? {
        LockOutcome::Unchanged => Ok(()),
        LockOutcome::Changed(_) if written => Ok(()),
        LockOutcome::Changed(_) => Err(crate::error::catalog_retry()),
        LockOutcome::NotAvailable => Err(PgError::internal("DDL lock reported NotAvailable under Block policy")),
    }
}

/// The methods that only read, shared by the transaction and by the readers of its parallel workers.
macro_rules! read_methods {
    () => {

    fn txn_id(&self) -> u64 {
        self.txn().id().0
    }
    fn xid(&self) -> Option<u64> {
        self.txn().xid().map(|x| x.0)
    }
    fn was_rolled_back(&self, id: u64) -> bool {
        self.txn().was_rolled_back(id)
    }
    fn is_running_xid(&self, id: u64) -> bool {
        self.txn().is_running_xid(id)
    }
    fn xid_snapshot(&self) -> (u64, u64, Vec<u64>) {
        let s = self.txn().xid_snapshot();
        (s.xmin, s.xmax, s.running)
    }
    fn recent_xmin(&self) -> u64 {
        self.txn().recent_xmin()
    }
    fn oldest_xid(&self) -> u64 {
        self.txn().engine().oldest_xid()
    }
    fn next_txn_id(&self) -> u64 {
        self.txn().engine().peek_next_txn_id()
    }
    fn stable_latest_xid(&self) -> u64 {
        self.txn().stable_latest_xid()
    }
    fn commit_position(&self) -> Option<u64> {
        Some(self.txn().engine().container().commit_position())
    }
    fn control_data(&self) -> Result<Option<pgarbor_catalog::session::ControlData>> {
        /// Microseconds from the Unix epoch to PostgreSQL's.
        const PG_EPOCH_US: i64 = 946_684_800_000_000;
        let txn = self.txn();
        let engine = txn.engine();
        let container = engine.container();
        let header = container.superblock();
        let written = container
            .host_path()
            .and_then(|p| std::fs::metadata(p).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_micros() as u64)
            .unwrap_or_else(|| header.created_unix_ms.saturating_mul(1000));
        let running = txn.xid_snapshot();
        let mut id = [0u8; 8];
        for (to, from) in id.iter_mut().zip(header.db_uuid.to_hyphenated().bytes().filter(u8::is_ascii_hexdigit).collect::<Vec<_>>().chunks(2)) {
            *to = std::str::from_utf8(from).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).unwrap_or(0);
        }
        Ok(Some(pgarbor_catalog::session::ControlData {
            format_version: header.format_version,
            system_identifier: i64::from_be_bytes(id),
            page_size: header.page_size,
            commit_position: container.commit_position(),
            modified: i64::try_from(written).unwrap_or(i64::MAX).saturating_sub(PG_EPOCH_US),
            next_oid: pgarbor_core::alloc::peek_next_oid(txn, &|kv| pgarbor_catalog::persist::oid_seed(kv))?,
            next_xid: engine.peek_next_txn_id(),
            oldest_xid: engine.oldest_xid(),
            oldest_active_xid: running.xmin,
        }))
    }
    fn isolation(&self) -> IsolationLevel {
        self.txn().isolation()
    }
    fn is_read_only(&self) -> bool {
        self.txn().is_read_only()
    }
    fn transaction_deferrable(&self) -> Option<bool> {
        Some(self.txn().is_deferrable())
    }
    fn check_writable(&self, command: &str) -> Result<()> {
        self.txn().check_not_failed()?;
        self.txn().check_writable(command)
    }
    fn rows_written(&self, relid: RelId) -> Result<Option<RowsWritten>> {
        self.txn().rows_written(relid).map(|(rows, versions)| Some(RowsWritten { rows, versions }))
    }
    fn rows_moved(&self, relid: RelId) -> Result<bool> {
        self.txn().rows_moved(relid)
    }
    fn is_own_xid(&self, xid: u64) -> bool {
        self.txn().is_own_xid(xid)
    }
    fn version_replaced(&self, relid: RelId, v: &RowHeader) -> Option<Replaced> {
        self.txn().version_replaced(relid, v)
    }

    fn rekeyed_since_snapshot(&self, relid: RelId, rowid: u64) -> bool {
        self.txn().rekeyed_since_snapshot(relid, rowid)
    }

    fn version_state(&self, relid: RelId, v: &RowHeader) -> (u64, u32) {
        self.txn().version_state(relid, v)
    }
    fn pin_view(&self, view: &ReadView) -> Result<ReadView> {
        self.inner().pin_view(view)
    }
    fn note_read(&self, key: &[u8]) -> Result<()> {
        self.inner().note_read(key)
    }
    fn view_get(&self, view: &ReadView, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner().get_in(view, key)
    }
    fn view_scan_vec(
        &self,
        view: &ReadView,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner().scan_in(view, lower, upper, limit)
    }
    fn visit_range_in_view(
        &self,
        view: Option<&ReadView>,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.txn().visit_range_in(view, lower, upper, limit, f)
    }
    fn view_scan_rev_vec(
        &self,
        view: &ReadView,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        // `Overlay::view_scan_rev` / `TxnKv::scan_in_rev` are not yet available, so preserve exact
        // read-view semantics (including pinned snapshots and rolled-back writes) by reversing.
        let mut items = self.inner().scan_in(view, lower, upper, usize::MAX)?;
        items.reverse();
        items.truncate(limit);
        Ok(items)
    }
    fn scan_frozen(
        &self,
        at: &FrozenView,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner().scan_frozen(at, lower, upper)
    }

    fn is_private(&self, key: &[u8]) -> bool {
        self.txn().is_private(key)
    }

    fn latest_scan_vec(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.txn().scan_latest(lower, upper, limit)
    }

    fn announced_by_others(&self, key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        self.txn().announced_by_others(key)
    }

    fn stats(&self) -> Option<&pgarbor_common::relstats::TxnStats> {
        Some(self.txn().stats())
    }

    fn writer_id(&self) -> (u64, u32) {
        (self.txn().id().0, self.txn().current_subxact().0)
    }

    fn holds_key(&self, key: &[u8]) -> bool {
        self.txn().holds_key(key)
    }

    fn row_moved_away(&self, relid: RelId, rowid: u64) -> bool {
        self.txn().row_moved_away(relid, rowid)
    }

    fn ended_by_other(&self, relid: RelId, v: &RowHeader) -> bool {
        self.txn().ended_by_other(relid, v)
    }

    fn note_write(&self, key: &[u8]) -> Result<()> {
        self.inner().note_write_attempt(key)
    }

    fn removable_before(&self, temporary: bool) -> u64 {
        self.txn().removable_before(temporary)
    }

    fn vacuum_removable_before(&self, temporary: bool) -> u64 {
        self.txn().vacuum_removable_before(temporary)
    }

    fn dead_entries_marked_before(&self, index: Oid) -> u64 {
        self.txn().dead_entries_marked_before(index)
    }

    fn pending_list(&mut self, index: Oid, change: &mut dyn FnMut(&mut pgarbor_core::PendingList)) {
        self.txn().pending_list(index, change);
    }

    fn mark_dead_entries(&self, index: Oid, xid: u64) -> bool {
        self.txn().mark_dead_entries(index, xid)
    }

    fn note_search(&self, index: Oid, search: IndexItem) -> Result<IndexItems> {
        self.txn().engine().ssi().on_search(self.txn(), index, search)
    }

    fn note_index_key(&self, index: Oid, key: IndexItem) -> Result<IndexItems> {
        self.txn().engine().ssi().on_index_key(self.txn(), index, key)
    }

    fn conflict_with_writer(&self, writer: TxnId) -> Result<()> {
        self.txn().engine().ssi().conflict_with_writer(self.txn(), writer)
    }

    fn conflict_with_reader(&self, reader: TxnId) -> Result<()> {
        self.txn().engine().ssi().conflict_with_reader(self.txn(), reader)
    }

    fn get_untracked(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner().get_untracked(key)
    }

    fn snapshot_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner().snapshot_get(key)
    }

    fn data_snapshot(&self) -> Option<TxnSnapshot> {
        self.txn().snapshot().cloned()
    }

    fn writes_so_far(&self) -> u64 {
        self.txn().writes_so_far()
    }

    fn changed_keys(&self, since: &TxnSnapshot, lower: &[u8], upper: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
        self.txn().changed_keys(since, lower, upper)
    }

    fn catalog_moved_on(&self) -> Result<bool> {
        let keys = [&pgarbor_catalog::ddl_lock_key()[..], &pgarbor_catalog::shared_ddl_lock_key()[..]];
        Ok(!self.txn().catalog_matches_head(&keys)?)
    }

    fn other_database_session_roles(&self, oid: Oid) -> Vec<Oid> {
        self.txn().other_database_session_roles(oid)
    }

    fn require_unused_database(&self, oid: Oid, name: &str) -> Result<()> {
        self.txn().require_unused_database(oid, name)
    }

    fn committed_database(&self, oid: Oid) -> Result<Option<Box<dyn KvRead>>> {
        Ok(self.txn().committed_database(oid)?.map(|tree| Box::new(tree) as Box<dyn KvRead>))
    }
    fn seq_currval(&self, relid: RelId, name: &str) -> Result<i64> {
        seqstore::currval(self.txn(), relid, name)
    }
    fn seq_lastval(&self) -> Result<(RelId, i64)> {
        seqstore::lastval(self.txn())
    }
    fn seq_state(&self, relid: RelId) -> Result<SequenceState> {
        seqstore::read_state(self.txn(), relid)
    }
    fn has_new_storage(&self, table: RelId) -> bool {
        self.txn().has_new_storage(table)
    }
    };
}

impl ExecTxn for TxnKv<'_> {
    read_methods!();

    fn set_named_before_restart(&mut self, named: Option<(String, u32)>) {
        self.txn_mut().set_named_before_restart(named)
    }

    fn take_named_before_restart(&mut self) -> Option<(String, u32)> {
        self.txn_mut().take_named_before_restart()
    }

    fn output_left(&self) -> bool {
        self.txn().output_left()
    }

    fn set_output_left(&mut self, left: bool) -> bool {
        self.txn_mut().set_output_left(left)
    }

    fn check_interrupts(&self) -> Result<()> {
        self.txn().check_interrupts()
    }

    fn parallel_reader(&self) -> Option<&pgarbor_core::txn::Txn> {
        Some(self.txn())
    }

    fn put_no_key_update(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        TxnKv::put_no_key_update(self, key, value)
    }
    fn request_xid(&mut self) -> u64 {
        self.txn_mut().request_xid().0
    }
    fn note_long_values(&mut self) {
        self.txn_mut().require_feature(pgarbor_core::FEATURE_LONG_VALUES);
    }
    fn note_builtin_family_members(&mut self) {
        self.txn_mut().require_feature(pgarbor_core::FEATURE_BUILTIN_FAMILY_MEMBERS);
    }
    fn note_composite_versions(&mut self) {
        self.txn_mut().require_feature(pgarbor_core::FEATURE_COMPOSITE_VERSIONS);
    }
    fn end_and_restart(
        &mut self,
        commit: bool,
        after_end: &mut dyn FnMut(bool) -> Result<Option<pgarbor_core::types::TxnOptions>>,
    ) -> Result<()> {
        self.txn_mut().end_and_restart(commit, after_end)
    }
    fn set_transaction_modes(&mut self, modes: &pgarbor_sql::ir::TxnModes, no_query_yet: bool) -> Result<()> {
        use pgarbor_sql::ir::IsolationLevel as Sql;
        let txn = self.txn_mut();
        if no_query_yet {
            txn.release_snapshot();
        }
        let set = (|| {
            if let Some(level) = modes.isolation {
                txn.set_isolation(match level {
                    Sql::ReadUncommitted => IsolationLevel::ReadUncommitted,
                    Sql::ReadCommitted => IsolationLevel::ReadCommitted,
                    Sql::RepeatableRead => IsolationLevel::RepeatableRead,
                    Sql::Serializable => IsolationLevel::Serializable,
                })?;
            }
            if let Some(read_only) = modes.read_only {
                txn.set_read_only(read_only)?;
            }
            modes.deferrable.map_or(Ok(()), |deferrable| txn.set_deferrable(deferrable))
        })();
        txn.begin_statement()?;
        set
    }
    fn set_temp_writes(&mut self, on: bool) -> bool {
        self.txn_mut().set_temp_writes(on)
    }

    fn alloc_rowids(&mut self, relid: RelId, n: u64) -> Result<Range<u64>> {
        pgarbor_core::alloc::next_rowids(self.txn(), relid, n)
    }
    fn alloc_rows(&mut self, relid: RelId, sizes: &[u32], reserve: u32) -> Result<NewRows> {
        self.txn_mut().alloc_rows(relid, sizes, reserve)
    }
    fn alloc_placed_slots(&mut self, relid: RelId, sizes: &[u32], reserve: u32) -> Result<Vec<u64>> {
        self.txn_mut().alloc_placed_slots(relid, sizes, reserve)
    }
    fn alloc_slot_near(&mut self, relid: RelId, page: Range<u64>, size: u32, reserve: u32) -> Result<u64> {
        self.txn_mut().alloc_slot_near(relid, page, size, reserve)
    }
    fn pin_pages(&mut self, relid: RelId, slots: [Option<u64>; 2]) -> usize {
        self.txn_mut().pin_pages(relid, slots)
    }
    fn unpin_pages(&mut self, mark: usize) {
        self.txn_mut().unpin_pages(mark);
    }
    fn begin_free_slots(&mut self, relid: RelId) -> Result<Option<FreeSlots>> {
        self.txn_mut().begin_free_slots(relid).map(Some)
    }

    fn has_restored_prepared(&self) -> bool {
        self.txn().has_restored_prepared()
    }
    fn free_slots(&mut self, relid: RelId, end: u64, runs: &[Range<u64>], rooms: &[PageRoom]) {
        self.txn_mut().free_slots(relid, end, runs, rooms);
    }
    fn alloc_slots(&mut self, relid: RelId, n: u64) -> Result<Range<u64>> {
        self.txn_mut().alloc_slots(relid, n)
    }
    fn new_storage(&mut self, relid: RelId) {
        self.txn_mut().new_storage(relid);
    }
    fn write_xid(&mut self) -> u64 {
        self.txn_mut().write_xid()
    }
    fn next_command(&mut self) -> Result<u32> {
        self.txn_mut().next_command()
    }
    fn lock_version(&mut self, relid: RelId, v: &RowHeader, mode: LockMode) {
        self.txn_mut().lock_version(relid, v, mode);
    }
    fn end_version(&mut self, relid: RelId, v: &RowHeader, cid: u32, mode: LockMode) -> u64 {
        self.txn_mut().end_version(relid, v, cid, mode)
    }
    fn export_snapshot(&mut self) -> Result<String> {
        self.txn_mut().export_snapshot()
    }

    fn note_replaced(&mut self, relid: RelId, rowid: u64, old: &RowHeader) {
        self.txn_mut().note_replaced(relid, rowid, old);
    }
    fn delete_fresh(&mut self, key: &[u8]) -> Result<()> {
        TxnKv::delete_fresh(self, key)
    }
    fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        TxnKv::put_fresh(self, key, value)
    }
    fn delete_without_existence_read(&mut self, key: &[u8]) -> Result<()> {
        TxnKv::delete_without_existence_read(self, key)
    }
    fn can_bulk_write(&mut self) -> bool {
        TxnKv::can_bulk_write(self)
    }
    fn can_bulk_insert(&mut self) -> bool {
        TxnKv::can_bulk_insert(self)
    }
    fn has_other_key_locks_with_prefixes(&self, prefixes: &[&[u8]]) -> bool {
        TxnKv::has_other_key_locks_with_prefixes(self, prefixes)
    }
    fn delete_range(&mut self, start: &[u8], end: &[u8]) -> Result<()> {
        TxnKv::delete_range(self, start, end)
    }
    fn put_sorted_fresh(&mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        TxnKv::put_sorted_fresh(self, entries)
    }
    fn put_sorted_fixed(&mut self, key_len: usize, val_len: usize, bytes: Vec<u8>) -> Result<()> {
        TxnKv::put_sorted_fixed(self, key_len, val_len, bytes)
    }
    fn put_sorted_packed(
        &mut self,
        key_offsets: Vec<u32>,
        val_offsets: Vec<u32>,
        keys: Vec<u8>,
        vals: Vec<u8>,
    ) -> Result<()> {
        TxnKv::put_sorted_packed(self, key_offsets, val_offsets, keys, vals)
    }
    fn visit_prefix_raw(
        &self,
        start: &[u8],
        end: &[u8],
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<bool> {
        TxnKv::visit_prefix_raw(self, start, end, f)
    }
    fn count_prefix_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        TxnKv::count_prefix_range(self, start, end)
    }
    fn reserve_sequence_batch(
        &mut self,
        relid: RelId,
        params: &SequenceParams,
        count: usize,
    ) -> Result<Option<Vec<i64>>> {
        TxnKv::reserve_sequence_batch(self, relid, params, count)
    }

    fn open_read_view(&mut self) -> Option<ReadView> {
        Some(TxnKv::open_read_view(self))
    }
    fn open_pinned_view(&mut self) -> Result<Option<ReadView>> {
        TxnKv::open_pinned_view(self).map(Some)
    }
    fn freeze(&mut self) -> Result<Option<FrozenView>> {
        TxnKv::freeze(self).map(Some)
    }

    fn begin_latest_read(&mut self) -> Result<Option<TxnSnapshot>> {
        self.txn_mut().begin_latest_read()
    }
    fn end_latest_read(&mut self, prior: TxnSnapshot) {
        self.txn_mut().end_latest_read(prior)
    }

    fn announce(&mut self, key: &[u8], item: u64, value: Vec<u8>) {
        self.txn_mut().announce(key, item, value)
    }

    fn release_key(&mut self, key: &[u8]) -> Result<()> {
        self.txn_mut().release_key(key)
    }

    fn move_row_away(&mut self, relid: RelId, rowid: u64) {
        self.txn_mut().move_row_away(relid, rowid)
    }

    fn wait_for_key(&mut self, key: &[u8], policy: WaitPolicy) -> Result<bool> {
        self.txn_mut().wait_for_key(key, policy)
    }

    fn wait_for_inplace_update(&mut self, key: &[u8]) -> Result<bool> {
        self.txn_mut().wait_for_inplace_update(key)
    }

    fn speculative_begin(&mut self) -> Result<()> {
        self.txn_mut().speculative_begin()
    }

    fn speculative_end(&mut self, keep: bool) -> Result<()> {
        self.txn_mut().speculative_end(keep)
    }

    fn speculative_row(&mut self, key: &[u8], rowid: u64, row: Vec<u8>) {
        self.txn_mut().speculative_row(key, rowid, row)
    }

    fn wait_for_speculative(&mut self, key: &[u8]) -> Result<bool> {
        self.txn_mut().wait_for_speculative(key)
    }

    fn rows_behind_key(&self, key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        self.txn().rows_behind_key(key)
    }

    fn lock_current(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LatestRead> {
        self.txn().check_not_failed()?;
        let outcome = self.txn_mut().lock_key(key, mode, policy)?;
        let latest = match outcome {
            LockOutcome::NotAvailable => return Ok(LatestRead::NotAvailable),
            LockOutcome::Unchanged => {
                let value = TxnKv::get_untracked(self, key)?;
                return Ok(LatestRead::Locked { value, changed: false });
            }
            LockOutcome::Changed(latest) => latest,
        };
        Ok(match self.txn().overlay().get(key) {
            Some(mine) => LatestRead::Locked { value: mine.map(|v| v.to_vec()), changed: false },
            None => LatestRead::Locked { value: latest, changed: true },
        })
    }

    fn set_untracked_reads(&mut self, on: bool) -> bool {
        self.txn_mut().set_untracked_reads(on)
    }

    fn put_private(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        TxnKv::put_private(self, key, value)
    }

    fn unlock_relation(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        self.txn_mut().unlock_relation(relid, mode)
    }

    fn relation_locks_taken(&self) -> u64 {
        self.txn().relation_locks_taken()
    }

    fn note_schema_lock(&mut self, relid: RelId, mode: LockMode) {
        self.txn_mut().note_schema_lock(relid, mode)
    }

    fn lock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        self.txn_mut().lock_relation_session(relid, mode, WaitPolicy::Block)?;
        Ok(())
    }

    fn unlock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        self.txn_mut().unlock_relation_session(relid, mode)
    }

    fn lock_more(&mut self, relid: RelId, mode: LockMode) -> Result<bool> {
        if self.txn_mut().lock_relation(relid, mode, WaitPolicy::NoWait)? != pgarbor_core::AcquireResult::NotAvailable {
            return Ok(false);
        }
        self.txn_mut().lock_relation(relid, mode, WaitPolicy::Block)?;
        Ok(self.txn().isolation().uses_statement_snapshot() && !self.txn().snapshot_matches_head(None)?)
    }

    fn lock_named_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> {
        self.txn().check_not_failed()?;
        Ok(self.txn_mut().lock_relation(relid, mode, policy)? != pgarbor_core::AcquireResult::NotAvailable)
    }

    fn lock_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> {
        self.txn().check_not_failed()?;
        // Ask without waiting first: what a statement must redo depends on whether it waited.
        let mut waited = false;
        let mut res = self.txn_mut().lock_relation(relid, mode, WaitPolicy::NoWait)?;
        if res == pgarbor_core::AcquireResult::NotAvailable && policy == WaitPolicy::Block {
            res = self.txn_mut().lock_relation(relid, mode, policy)?;
            waited = true;
        }
        if res == pgarbor_core::AcquireResult::NotAvailable {
            return Ok(false);
        }
        // PG takes a statement snapshot after its table locks. A READ COMMITTED statement that
        // waited for one starts again so it sees what the lock holder committed (DDL, TRUNCATE).
        // Transaction snapshots keep their view of the rows, but not of the catalog.
        // (Other modes belong to utility statements, whose snapshot PG takes before they lock.)
        let stale_reader = waited
            && matches!(mode, LockMode::AccessShare | LockMode::RowShare | LockMode::RowExclusive)
            && self.txn().isolation().uses_statement_snapshot()
            && !self.txn().snapshot_matches_head(None)?;
        let keeps_snapshot = !self.txn().isolation().uses_statement_snapshot();
        // After a wait the holder's own changes are what a transaction snapshot must be bound against again.
        let stale_writer = if waited && keeps_snapshot {
            !self.txn().catalog_matches_head(&[&pgarbor_catalog::ddl_lock_key(), &pgarbor_catalog::shared_ddl_lock_key()])?
        } else {
            mode == LockMode::RowExclusive && catalog_change_concerns(self, relid)?
        };
        // The attempt is undone, so what it wrote, the catalog too, does not keep it from being run again.
        // Only output that has left does.
        if (stale_reader || stale_writer) && !self.txn().output_left() {
            return Err(crate::error::catalog_retry());
        }
        let utility = matches!(
            mode,
            LockMode::ShareUpdateExclusive
                | LockMode::Share
                | LockMode::ShareRowExclusive
                | LockMode::Exclusive
                | LockMode::AccessExclusive
        );
        if utility && policy != WaitPolicy::SkipLocked && self.txn().may_renew_snapshot() {
            renew_snapshot(self)?;
        }
        Ok(true)
    }


    fn storage_replaced(&self, relid: RelId) -> bool {
        !self.txn().storage_matches_head(relid)
    }

    fn catalog_change_concerns(&self, relid: RelId) -> Result<bool> {
        catalog_change_concerns(self, relid)
    }

    fn mark_attempt(&mut self) -> Result<Option<AttemptMark>> {
        self.txn_mut().mark_attempt().map(Some)
    }
    fn end_attempt(&mut self, mark: Option<AttemptMark>, abandoned: bool) -> Result<()> {
        match mark {
            Some(mark) if abandoned => self.txn_mut().abandon_attempt(mark),
            Some(mark) => self.txn_mut().keep_attempt(mark),
            None => Ok(()),
        }
    }

    fn pin_snapshot(&mut self) {
        self.txn_mut().pin_snapshot();
    }

    fn exchange_pinned_snapshot(&mut self) -> bool {
        self.txn_mut().exchange_pinned_snapshot()
    }

    fn unpin_snapshot(&mut self) {
        self.txn_mut().unpin_snapshot();
    }

    fn ensure_rewrite_snapshot(&mut self, tables: &[RelId]) -> Result<()> {
        if self.txn().may_renew_snapshot() && renew_snapshot(self)? {
            return Ok(());
        }
        for table in tables {
            if !self.txn().relation_matches_head(*table)? {
                // A restart would not undo what the statement has written to the catalog.
                return Err(match self.txn().catalog_written_this_statement() {
                    true => PgError::new(pgarbor_common::SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"),
                    false => crate::error::catalog_retry(),
                });
            }
        }
        Ok(())
    }

    fn begin_table_read(&mut self, tables: &[RelId]) -> Result<Option<TxnSnapshot>> {
        if self.txn().may_renew_snapshot() && renew_snapshot(self)? {
            return Ok(None);
        }
        let mut stale = false;
        for table in tables {
            if !self.txn().relation_matches_head(*table)? {
                self.txn_mut().note_indexed_later(*table);
                stale = true;
            }
        }
        if stale { self.txn_mut().begin_latest_read() } else { Ok(None) }
    }

    fn refresh_snapshot(&mut self) -> Result<()> {
        self.txn_mut().begin_statement()
    }

    fn push_statement_snapshot(&mut self) -> Result<Option<OuterSnapshot>> {
        self.txn_mut().push_statement_snapshot()
    }

    fn pop_statement_snapshot(&mut self, outer: OuterSnapshot) -> Result<()> {
        let keys = [&pgarbor_catalog::ddl_lock_key()[..], &pgarbor_catalog::shared_ddl_lock_key()[..]];
        self.txn_mut().pop_statement_snapshot(outer, &keys)
    }

    fn hide_snapshot(&mut self) {
        self.txn_mut().hide_snapshot();
    }

    fn wait_for_lockers(&mut self, relids: &[RelId], mode: LockMode) -> Result<()> {
        self.txn_mut().wait_for_lockers(relids, mode)
    }

    fn wait_for_readers_as_of(&mut self, limit: &TxnSnapshot) -> Result<()> {
        self.txn_mut().wait_for_readers_as_of(limit.commit_seq)
    }

    fn wait_for_older_snapshots(&mut self, limit: &TxnSnapshot) -> Result<()> {
        self.txn_mut().wait_for_older_snapshots(limit.commit_seq)
    }

    fn write_if_unchanged(&mut self, key: &[u8], value: Option<&[u8]>, unchanged: &[&[u8]]) -> Result<()> {
        self.txn_mut().write_if_unchanged(key, value, unchanged)
    }

    fn set_parallel_ddl(&mut self, on: bool) -> bool {
        self.txn_mut().set_parallel_ddl(on)
    }

    fn parallel_ddl(&self) -> bool {
        self.txn().parallel_ddl()
    }

    fn lock_object_name(&mut self, namespace: Oid, name: &str) -> Result<()> {
        self.txn().check_not_failed()?;
        let mut key = b"cat:name:".to_vec();
        key.extend_from_slice(&namespace.to_be_bytes());
        key.extend_from_slice(name.as_bytes());
        self.txn_mut().lock_key(&key, LockMode::ForUpdate, WaitPolicy::Block)?;
        Ok(())
    }

    fn lock_ddl(&mut self) -> Result<()> {
        self.txn().check_not_failed()?;
        let mode = if self.txn().parallel_ddl() { LockMode::ForShare } else { LockMode::ForUpdate };
        let key = pgarbor_catalog::ddl_lock_key();
        // The holder of the catalog lock may go on to lock a table this statement has locked. Sleeping
        // with the table lock would deadlock the two, where PostgreSQL, without a catalog lock, has
        // neither wait for the other.
        if !self.txn().holds_key(&key) && self.txn().can_yield_schema_locks() {
            let written = self.txn().catalog_written_this_statement();
            match self.txn_mut().lock_key(&key, mode, WaitPolicy::SkipLocked)? {
                LockOutcome::Unchanged => return Ok(()),
                LockOutcome::Changed(_) if written => return Ok(()),
                LockOutcome::Changed(_) => return Err(crate::error::catalog_retry()),
                LockOutcome::NotAvailable => {
                    self.txn_mut().yield_schema_locks()?;
                    // In `mode`, not just until no writer is left: parallel DDL shares the lock.
                    self.txn_mut().lock_key(&key, mode, WaitPolicy::Block)?;
                    self.txn_mut().release_key(&key)?;
                    return Err(crate::error::catalog_retry());
                }
            }
        }
        lock_catalog_version(self, &key, mode)
    }

    fn lock_ddl_if_free(&mut self) -> Result<bool> {
        self.txn().check_not_failed()?;
        let written = self.txn().catalog_written_this_statement();
        let mode = if self.txn().parallel_ddl() { LockMode::ForShare } else { LockMode::ForUpdate };
        match self.txn_mut().lock_key(&pgarbor_catalog::ddl_lock_key(), mode, WaitPolicy::SkipLocked)? {
            LockOutcome::Unchanged => Ok(true),
            LockOutcome::Changed(_) if written => Ok(true),
            LockOutcome::Changed(_) => Err(crate::error::catalog_retry()),
            LockOutcome::NotAvailable => Ok(false),
        }
    }

    fn try_lock_ddl(&mut self, shared_catalogs: bool) -> Result<bool> {
        self.txn().check_not_failed()?;
        // A transaction that will not write keeps nobody's schema change waiting.
        if self.catalog_moved_on()? {
            return Ok(false);
        }
        let mode = if self.txn().parallel_ddl() { LockMode::ForShare } else { LockMode::ForUpdate };
        let key = pgarbor_catalog::ddl_lock_key();
        if self.txn_mut().lock_key(&key, mode, WaitPolicy::SkipLocked)? != LockOutcome::Unchanged {
            return Ok(false);
        }
        if !shared_catalogs {
            return Ok(true);
        }
        let key = pgarbor_catalog::shared_ddl_lock_key();
        Ok(self.txn_mut().lock_key(&key, LockMode::ForUpdate, WaitPolicy::SkipLocked)? == LockOutcome::Unchanged)
    }

    fn create_database(&mut self, oid: Oid, source: DatabaseSource) -> Result<()> {
        self.txn_mut().create_database(oid, source)
    }

    fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()> {
        self.txn_mut().drop_database(oid, name, force)
    }

    fn lock_shared_ddl(&mut self) -> Result<()> {
        self.txn().check_not_failed()?;
        lock_catalog_version(self, &pgarbor_catalog::shared_ddl_lock_key(), LockMode::ForUpdate)
    }

    fn advisory_lock(&mut self, key: AdvisoryKey, mode: AdvisoryMode, scope: AdvisoryScope, wait: bool) -> Result<bool> {
        pgarbor_core::locks::advisory::lock(self.txn(), key, mode, scope, wait)
    }
    fn advisory_unlock(&mut self, key: AdvisoryKey, mode: AdvisoryMode) -> Result<UnlockResult> {
        pgarbor_core::locks::advisory::unlock(self.txn(), key, mode)
    }
    fn advisory_unlock_all(&mut self) -> Result<()> {
        pgarbor_core::locks::advisory::unlock_all(self.txn())
    }

    fn alloc_oid(&mut self, seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
        pgarbor_core::alloc::next_oid(self.txn(), seed)
    }
    fn next_attribute_version(&mut self, above: u64) -> Result<u64> {
        self.txn().engine().next_attribute_version(above)
    }
    fn seq_nextval(&mut self, relid: RelId, params: &SequenceParams) -> Result<i64> {
        lock_sequence(self, relid)?;
        seqstore::nextval(self.txn_mut(), relid, params)
    }
    fn seq_setval(&mut self, relid: RelId, params: &SequenceParams, value: i64, is_called: bool) -> Result<i64> {
        lock_sequence(self, relid)?;
        seqstore::setval(self.txn_mut(), relid, params, value, is_called)
    }
    fn seq_create(&mut self, relid: RelId, params: &SequenceParams) -> Result<()> {
        seqstore::create(self.txn_mut(), relid, params)
    }
    fn seq_restart(&mut self, relid: RelId, value: i64) -> Result<()> {
        seqstore::restart(self.txn_mut(), relid, value)
    }
    fn seq_drop(&mut self, relid: RelId) -> Result<()> {
        seqstore::drop(self.txn_mut(), relid)
    }
    fn note_temp_drop(&mut self) {
        self.txn_mut().note_temp_drop();
    }
    fn keep_frozen_contents(&mut self, relation: RelId) -> Result<()> {
        self.txn_mut().keep_frozen_contents(relation)
    }
    fn note_storage_change(&mut self, relation: RelId, change: StorageChange) {
        self.txn_mut().note_storage_change(relation, change);
    }
    fn note_new_storage(&mut self, table: RelId, created: bool) {
        self.txn_mut().note_new_storage(table, created);
    }
    fn subxact_begin(&mut self) -> Result<usize> {
        self.txn_mut().begin_subxact()
    }
    fn subxact_release(&mut self, token: usize) -> Result<()> {
        self.txn_mut().release_subxact(token)
    }
    fn subxact_rollback(&mut self, token: usize) -> Result<()> {
        self.txn_mut().rollback_subxact(token)
    }
}

/// The view behind an implementor of the read methods.
trait Inner<'t> {
    type Held: std::ops::Deref<Target = pgarbor_core::txn::Txn>;
    fn inner(&self) -> &TxnKv<'t, Self::Held>;
}

impl<'t> Inner<'t> for TxnKv<'t> {
    type Held = &'t mut pgarbor_core::txn::Txn;
    fn inner(&self) -> &TxnKv<'t> {
        self
    }
}

impl<'t> Inner<'t> for Reader<'t> {
    type Held = &'t pgarbor_core::txn::Txn;
    fn inner(&self) -> &TxnKv<'t, Self::Held> {
        &self.kv
    }
}

fn read_only_worker() -> PgError {
    PgError::new(pgarbor_common::SqlState(*b"25000"), "cannot write during a parallel operation")
}

/// A parallel worker's view of its leader's transaction.
impl KvWrite for Reader<'_> {
    fn put(&mut self, _key: &[u8], _value: &[u8]) -> Result<()> {
        Err(read_only_worker())
    }
    fn delete(&mut self, _key: &[u8]) -> Result<bool> {
        Err(read_only_worker())
    }
}

impl KvRead for Reader<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.kv.get(key)
    }
    fn committed_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.kv.committed_get(key)
    }
    fn scan<'a>(&'a self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.kv.scan(lower, upper)
    }
    fn visit_range(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.kv.txn().visit_range(lower, upper, f)
    }
    fn scan_rev<'a>(&'a self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.kv.scan_rev(lower, upper)
    }
}

impl ExecTxn for Reader<'_> {
    read_methods!();
    fn check_interrupts(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            self.stopped.set(true);
            return Err(pgarbor_core::error::query_canceled());
        }
        self.txn().check_interrupts().inspect_err(|_| self.stop.store(true, Ordering::Relaxed))
    }
    // A worker writes nothing, so a subtransaction of its own has nothing to keep or undo.
    fn subxact_begin(&mut self) -> Result<usize> {
        Ok(0)
    }
    fn subxact_release(&mut self, _token: usize) -> Result<()> {
        Ok(())
    }
    fn subxact_rollback(&mut self, _token: usize) -> Result<()> {
        Ok(())
    }

    fn alloc_rowids(&mut self, _relid: RelId, _n: u64) -> Result<Range<u64>> {
        Err(read_only_worker())
    }
    fn alloc_slots(&mut self, _relid: RelId, _n: u64) -> Result<Range<u64>> {
        Err(read_only_worker())
    }
    fn put_fresh(&mut self, _key: &[u8], _value: &[u8]) -> Result<()> {
        Err(read_only_worker())
    }
    fn lock_current(&mut self, _key: &[u8], _mode: LockMode, _policy: WaitPolicy) -> Result<LatestRead> {
        Err(read_only_worker())
    }
    fn lock_relation(&mut self, _relid: RelId, _mode: LockMode, _policy: WaitPolicy) -> Result<bool> {
        // The leader holds the lock, which its workers share (PG group locking).
        Ok(true)
    }
    fn unlock_relation(&mut self, _relid: RelId, _mode: LockMode) -> Result<()> {
        // The leader holds the lock, which its workers share (PG group locking).
        Ok(())
    }
    fn lock_relation_session(&mut self, _relid: RelId, _mode: LockMode) -> Result<()> {
        Err(read_only_worker())
    }
    fn unlock_relation_session(&mut self, _relid: RelId, _mode: LockMode) -> Result<()> {
        Err(read_only_worker())
    }
    fn try_lock_ddl(&mut self, _shared_catalogs: bool) -> Result<bool> {
        Err(read_only_worker())
    }
    fn lock_ddl(&mut self) -> Result<()> {
        Err(read_only_worker())
    }
    fn lock_shared_ddl(&mut self) -> Result<()> {
        Err(read_only_worker())
    }
    fn create_database(&mut self, _oid: Oid, _source: DatabaseSource) -> Result<()> {
        Err(read_only_worker())
    }
    fn drop_database(&mut self, _oid: Oid, _name: &str, _force: bool) -> Result<()> {
        Err(read_only_worker())
    }
    fn ensure_rewrite_snapshot(&mut self, _tables: &[RelId]) -> Result<()> {
        Err(read_only_worker())
    }
    fn advisory_lock(&mut self, key: AdvisoryKey, mode: AdvisoryMode, scope: AdvisoryScope, wait: bool) -> Result<bool> {
        let taken = pgarbor_core::locks::advisory::lock(self.txn(), key, mode, scope, wait)?;
        if taken && self.worker {
            self.held.push((key, mode, scope));
        }
        Ok(taken)
    }
    fn advisory_unlock(&mut self, key: AdvisoryKey, mode: AdvisoryMode) -> Result<UnlockResult> {
        if !self.worker {
            return pgarbor_core::locks::advisory::unlock(self.txn(), key, mode);
        }
        // A worker can give up only what it took itself.
        let own = (key, mode, AdvisoryScope::Session);
        let Some(found) = self.held.iter().rposition(|held| *held == own) else {
            return Ok(pgarbor_core::locks::advisory::not_owned(mode));
        };
        self.held.remove(found);
        pgarbor_core::locks::advisory::unlock(self.txn(), key, mode)
    }
    fn advisory_unlock_all(&mut self) -> Result<()> {
        if !self.worker {
            return pgarbor_core::locks::advisory::unlock_all(self.txn());
        }
        let mut found = 0;
        while found < self.held.len() {
            match self.held[found] {
                (key, mode, AdvisoryScope::Session) => {
                    pgarbor_core::locks::advisory::unlock(self.txn(), key, mode)?;
                    self.held.remove(found);
                }
                _ => found += 1,
            }
        }
        Ok(())
    }
    fn alloc_oid(&mut self, _seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
        Err(read_only_worker())
    }
    fn next_attribute_version(&mut self, _above: u64) -> Result<u64> {
        Err(read_only_worker())
    }
    fn seq_nextval(&mut self, _relid: RelId, _params: &SequenceParams) -> Result<i64> {
        Err(read_only_worker())
    }
    fn seq_setval(&mut self, _relid: RelId, _params: &SequenceParams, _value: i64, _is_called: bool) -> Result<i64> {
        Err(read_only_worker())
    }
    fn seq_create(&mut self, _relid: RelId, _params: &SequenceParams) -> Result<()> {
        Err(read_only_worker())
    }
    fn seq_restart(&mut self, _relid: RelId, _value: i64) -> Result<()> {
        Err(read_only_worker())
    }
    fn seq_drop(&mut self, _relid: RelId) -> Result<()> {
        Err(read_only_worker())
    }
}

/// What a parallel worker reads its leader's transaction through.
pub(crate) struct Reader<'t> {
    kv: TxnKv<'t, &'t pgarbor_core::txn::Txn>,
    /// Set for all participants when one of them fails or is interrupted.
    stop: &'t AtomicBool,
    /// This participant gave up because of `stop`: its error is not the statement's.
    stopped: &'t Cell<bool>,
    /// Whether this is a worker and not the leader's own share of the work.
    worker: bool,
    /// The advisory locks a worker has taken. It holds them in its leader's name, as PG's lock group does, and gives
    /// them up when it ends.
    held: Vec<(AdvisoryKey, AdvisoryMode, AdvisoryScope)>,
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        for (key, mode, scope) in std::mem::take(&mut self.held) {
            // Nothing is left to do for a lock that is gone already.
            let _ = pgarbor_core::locks::advisory::release(self.kv.txn(), key, mode, scope);
        }
    }
}

impl<'t> Reader<'t> {
    pub(crate) fn new(txn: &'t pgarbor_core::txn::Txn, stop: &'t AtomicBool, stopped: &'t Cell<bool>, worker: bool) -> Reader<'t> {
        Reader { kv: txn.reader(), stop, stopped, worker, held: Vec::new() }
    }
    fn txn(&self) -> &pgarbor_core::txn::Txn {
        self.kv.txn()
    }
}

/// `CatalogStore` (= `KvWrite + OidSource`) over an [`ExecTxn`]: what `CatalogTxn::begin` needs
/// (catalog amendment 02). OIDs come from [`ExecTxn::alloc_oid`] seeded by
/// `pgarbor_catalog::persist::oid_seed`.
// CONTRACT
pub struct ExecCatalogStore<'a> {
    pub txn: &'a mut dyn ExecTxn,
    /// This store holds the lock of the shared catalogs.
    shared_locked: bool,
    /// This store has written a row.
    wrote: bool,
}

impl<'a> ExecCatalogStore<'a> {
    pub fn new(txn: &'a mut dyn ExecTxn) -> ExecCatalogStore<'a> {
        ExecCatalogStore { txn, shared_locked: false, wrote: false }
    }

    /// Take the shared-catalog lock before the first shared row is written. A statement that must
    /// start again does so only while it has written nothing: the retry does not undo rows. One that
    /// writes local rows first locks up front (`ddl_driver::run_shared_ddl`).
    fn before_write(&mut self, key: &[u8]) -> Result<()> {
        if pgarbor_common::shared_keys::is_shared_key(key) {
            self.take_shared_lock()?;
        }
        self.wrote = true;
        Ok(())
    }

    fn take_shared_lock(&mut self) -> Result<()> {
        if self.shared_locked {
            return Ok(());
        }
        self.txn.lock_shared_ddl().map_err(|e| {
            if self.wrote && crate::error::is_catalog_retry(&e) {
                PgError::internal("tuple concurrently updated")
            } else {
                e
            }
        })?;
        self.shared_locked = true;
        Ok(())
    }
}

impl KvRead for ExecCatalogStore<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // ANALYZE writes statistics without the lock of the schema: the row can be newer than the snapshot.
        if pgarbor_common::stats_keys::is_stats_row_key(key) {
            let at = std::ops::Bound::Included(key);
            return Ok(self.txn.latest_scan_vec(at, at, 1)?.pop().map(|(_, value)| value));
        }
        self.txn.get(key)
    }
    fn committed_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.txn.committed_get(key)
    }
    fn scan<'b>(&'b self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<KvIter<'b>> {
        self.txn.scan(lower, upper)
    }
    fn visit_range(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.txn.visit_range(lower, upper, f)
    }
    fn scan_rev<'b>(&'b self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<KvIter<'b>> {
        self.txn.scan_rev(lower, upper)
    }
}

/// `relname` and `relnamespace` of the record of a relation.
fn class_name(object: &CatalogObject) -> Option<(&str, Oid)> {
    match object {
        CatalogObject::Relation(r) => Some((&r.name, r.namespace)),
        CatalogObject::Index(i) => Some((&i.name, i.namespace)),
        CatalogObject::Sequence(s) => Some((&s.name, s.namespace)),
        _ => None,
    }
}

impl KvWrite for ExecCatalogStore<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.before_write(key)?;
        // Whoever writes statistics holds the lock of the table; the row itself is not locked, so one that
        // changed since the snapshot is no serialization failure.
        if pgarbor_common::stats_keys::is_stats_key(key) {
            return self.txn.put_fresh(key, value);
        }
        // The record of a relation is its `pg_class` row: a change that leaves its OID, name and schema,
        // the columns of the unique indexes, does not wait for FOR KEY SHARE (PG `heap_update`).
        match pgarbor_catalog::persist::keys::decode_key(key) {
            Ok(CatalogKey::Object(kind @ (ObjKind::Relation | ObjKind::Index | ObjKind::Sequence), _)) => {
                if let Some(old) = self.txn.get(key)? {
                    let old = decode_object(kind, key, &old)?;
                    let new = decode_object(kind, key, value)?;
                    if class_name(&old) != class_name(&new) {
                        return self.txn.put(key, value);
                    }
                }
                self.txn.put_no_key_update(key, value)
            }
            _ => self.txn.put(key, value),
        }
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.before_write(key)?;
        if pgarbor_common::stats_keys::is_stats_row_key(key) {
            let existed = self.get(key)?.is_some();
            self.txn.delete_fresh(key)?;
            return Ok(existed);
        }
        self.txn.delete(key)
    }
}

impl pgarbor_catalog::OidSource for ExecCatalogStore<'_> {
    fn lock_shared(&mut self) -> Result<()> {
        self.take_shared_lock()
    }
    fn next_oid(&mut self) -> Result<Oid> {
        self.txn.alloc_oid(&|kv| pgarbor_catalog::persist::oid_seed(kv))
    }
    fn next_attribute_version(&mut self, above: u64) -> Result<u64> {
        self.txn.next_attribute_version(above)
    }
}
