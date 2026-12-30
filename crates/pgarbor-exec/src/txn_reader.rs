use std::cell::Cell;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_common::{KvIter, KvRead, KvWrite, Oid, PgError, RelId, Result, RowHeader, TxnId};
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope, LockMode, UnlockResult};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::sequence::{store as seqstore, SequenceParams, SequenceState};
use pgarbor_core::ssi::{IndexItem, IndexItems};
use pgarbor_core::txn::{DatabaseSource, TxnSnapshot};
use pgarbor_core::{FrozenView, IsolationLevel, Replaced, TxnKv, WaitPolicy};

use super::{ExecTxn, LatestRead};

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

/// The view behind an implementor of the read methods.
pub(super) trait Inner<'t> {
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
