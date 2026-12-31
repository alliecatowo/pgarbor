//! `TxnKv`: the transaction's `KvRead + KvWrite` view (overlay over snapshot) that pgarbor-exec and
//! pgarbor-catalog read and write through (ARCHITECTURE §4, §7; TXN-03). Lease CORE-06.
//!
//! Reads: overlay entry wins (`Some(None)` = deleted → absent); else the snapshot tree. Requires a
//! snapshot (`Txn::begin_statement` first) — otherwise XX000 `no snapshot: begin_statement was not
//! called`. Scans merge with `overlay::merge_scan`.
//!
//! Writes (`put`/`delete`), in order:
//! 1. `txn.check_not_failed()`; read-only → `error::read_only_transaction(self.command)`.
//! 2. Key lock: `txn.lock_key(key, ForNoKeyUpdate if self.no_key_update else ForUpdate, Block)`;
//!    under RR/SERIALIZABLE a `Changed` outcome raises 40001 (update/delete wording per
//!    `Txn::lock_key_for_write`); under RC the write proceeds (callers that need EvalPlanQual call
//!    `lock_key` first and decide). Keys in space 2 (sequences) skip locking (non-transactional
//!    state, see sequence/store.rs).
//! 3. `overlay.put/delete`; `txn.wrote = true`; session `backend_xid = Some(txn.id)` on first write.
//!    `delete` returns whether the key was visible in the merged view before deleting.
//!
//! `put_fresh`: insert of a key whose uniqueness is guaranteed by construction (a table row key
//! built from a rowid just returned by `alloc::next_rowid` for this txn) — skips step 2 (no lock
//! entry, no outcome check), keeping bulk INSERT memory O(rows written), not O(rows * lock state).
use crate::error;
use crate::locks::mode::LockMode;
use crate::overlay::ReadView;
use crate::txn::{Txn, TxnSnapshot};
use crate::types::{LockOutcome, WaitPolicy};
use pgarbor_common::{KvIter, KvRead, KvWrite, Result, SpaceId};
use std::ops::Bound;

#[path = "txn_kv_bulk.rs"]
mod bulk;

// CONTRACT
pub struct TxnKv<'t, B = &'t mut Txn> {
    pub(crate) txn: B,
    pub(crate) borrowed: std::marker::PhantomData<&'t Txn>,
    /// Command name for 25006 messages (`INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`, ...).
    pub(crate) command: &'static str,
    /// Use ForNoKeyUpdate instead of ForUpdate for implicit write locks (UPDATE not touching key
    /// columns, PG semantics so FK checks' KEY SHARE locks do not block it).
    pub(crate) no_key_update: bool,
}

/// What one statement could read at one instant: its snapshot plus the transaction's own
/// writes so far. It stays readable after later statements take newer snapshots.
#[derive(Clone, Debug)]
pub struct FrozenView {
    base: TxnSnapshot,
    own: ReadView,
}

impl Txn {
    /// A view that only reads, of a transaction that several threads share.
    pub fn reader(&self) -> TxnKv<'_, &Txn> {
        TxnKv { txn: self, borrowed: std::marker::PhantomData, command: "SELECT", no_key_update: false }
    }

    /// The read/write view for one statement. `command` names the statement for read-only errors.
    pub fn kv(&mut self, command: &'static str) -> TxnKv<'_> {
        TxnKv { txn: self, borrowed: std::marker::PhantomData, command, no_key_update: false }
    }
}

impl<'t> TxnKv<'t> {
    pub fn txn_mut(&mut self) -> &mut Txn {
        self.txn
    }
    pub fn set_no_key_update(&mut self, on: bool) {
        self.no_key_update = on;
    }

    /// Open a statement read view: [`TxnKv::get_in`] / [`TxnKv::scan_in`] through it do not see
    /// writes made from now on.
    pub fn open_read_view(&mut self) -> ReadView {
        self.txn.overlay.open_view()
    }

    /// [`TxnKv::open_read_view`] that also keeps the current snapshot's tree, so that later
    /// statements' newer snapshots do not show through it (a suspended portal's view).
    pub fn open_pinned_view(&mut self) -> Result<ReadView> {
        let view = self.txn.overlay.open_view();
        self.pin_view(&view)
    }

    /// Keep what can be read now readable for the rest of the transaction.
    pub fn freeze(&mut self) -> Result<FrozenView> {
        let base = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?.clone();
        Ok(FrozenView { base, own: self.txn.overlay.open_view() })
    }

    /// An explicitly non-key-changing row update. Restore the ordinary write mode on return.
    pub fn put_no_key_update(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let previous = std::mem::replace(&mut self.no_key_update, true);
        let result = self.put(key, value);
        self.no_key_update = previous;
        result
    }

    /// Unlocked insert of a freshly allocated row key (module docs).
    pub fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.prepare_write(key, false)?;
        ssi_write(&*self.txn, key)?;
        self.txn.overlay.put(key, value)?;
        self.note_write(key);
        Ok(())
    }

    /// Delete a key that belongs to a row this transaction holds, so that nobody else writes it: no lock,
    /// like [`TxnKv::put_fresh`].
    pub fn delete_fresh(&mut self, key: &[u8]) -> Result<()> {
        self.prepare_write(key, false)?;
        ssi_write(&*self.txn, key)?;
        self.txn.overlay.delete(key)?;
        self.note_write(key);
        Ok(())
    }

    /// Delete a key without materializing its previous value when the caller does not need the
    /// existence result. The normal write protocol (including TXN-09's fresh-head outcome check),
    /// serializable write tracking, and overlay bookkeeping still apply.
    pub fn delete_without_existence_read(&mut self, key: &[u8]) -> Result<()> {
        self.prepare_write(key, true)?;
        self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        ssi_write(&*self.txn, key)?;
        self.txn.overlay.delete(key)?;
        self.note_write(key);
        Ok(())
    }

    /// Steps 1-2 of the write protocol: state/read-only checks and (optionally) the implicit key lock.
    fn prepare_write(&mut self, key: &[u8], lock: bool) -> Result<Option<LockOutcome>> {
        self.txn.check_not_failed()?;
        if self.txn.read_only && !self.txn.temp_writes {
            return Err(error::read_only_transaction(self.command));
        }
        if !lock || key.starts_with(&SpaceId::SEQUENCES.prefix()) {
            return Ok(None);
        }
        // Parallel DDL shares the lock of the catalog version key and writes it without upgrading: the
        // last commit wins, and `CatalogVersion::over` keeps the versions of the writers apart.
        if self.txn.parallel_ddl() && key.ends_with(b"cat:version") && self.txn.holds_key(key) {
            return Ok(None);
        }
        let mode = if self.no_key_update { LockMode::ForNoKeyUpdate } else { LockMode::ForUpdate };
        let outcome = self.txn.lock_key(key, mode, WaitPolicy::Block)?;
        if !self.txn.isolation.uses_statement_snapshot() {
            match outcome {
                LockOutcome::Changed(Some(_)) => return Err(error::serialization_concurrent_update()),
                LockOutcome::Changed(None) => return Err(error::serialization_concurrent_delete()),
                LockOutcome::Unchanged | LockOutcome::NotAvailable => {}
            }
        }
        Ok(Some(outcome))
    }

    /// Bookkeeping after a successful overlay write.
    fn note_write(&mut self, key: &[u8]) {
        if key.starts_with(&SpaceId::CATALOG.prefix()) {
            self.txn.versions.use_command();
            // Statistics are no change of the schema: the statement can still be started again.
            if !pgarbor_common::stats_keys::is_stats_row_key(key) {
                self.txn.note_catalog_write();
            }
        }
        self.txn.wrote = true;
        self.txn.request_xid();
    }
}

/// What a transaction view can do with a shared borrow: parallel workers read through one.
impl<B: std::ops::Deref<Target = Txn>> TxnKv<'_, B> {
    pub fn txn(&self) -> &Txn {
        &self.txn
    }

    /// `view`, opened under the current snapshot, made to keep that snapshot's tree too.
    pub fn pin_view(&self, view: &ReadView) -> Result<ReadView> {
        if view.is_pinned() {
            return Ok(view.clone());
        }
        let base = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?.clone();
        let mut pinned = view.clone();
        pinned.base = Some(std::sync::Arc::new(base));
        pinned.mark = Some(std::sync::Arc::new(crate::session::CursorMark::new(&self.txn.cursors)));
        Ok(pinned)
    }

    /// `get` as of `view`.
    pub fn get_in(&self, view: &ReadView, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let snap = view.base.as_deref().or(self.txn.snapshot.as_ref()).ok_or_else(no_snapshot)?;
        ssi_read(&self.txn, Bound::Included(key), Bound::Included(key))?;
        match self.txn.overlay.view_get(view, key) {
            Some(entry) => Ok(entry),
            None => snap.base_get(key),
        }
    }

    /// The first `limit` pairs of `scan` as of `view`.
    pub fn scan_in(
        &self,
        view: &ReadView,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let snap = view.base.as_deref().or(self.txn.snapshot.as_ref()).ok_or_else(no_snapshot)?;
        ssi_read(&self.txn, lower, upper)?;
        let base = snap.base_scan(lower, upper)?;
        self.txn.overlay.view_scan(view, base, lower, upper, limit)
    }

    /// The pairs of `scan` as they were when `at` was taken.
    pub fn scan_frozen(
        &self,
        at: &FrozenView,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        ssi_read(&self.txn, lower, upper)?;
        let base = at.base.base_scan(lower, upper)?;
        self.txn.overlay.view_scan(&at.own, base, lower, upper, usize::MAX)
    }
}

type RawRangeVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;

fn no_snapshot() -> pgarbor_common::PgError {
    error::internal("no snapshot: begin_statement was not called")
}

/// SSI read hook (ssi.rs): records the SIREAD range of a SERIALIZABLE transaction; no-op otherwise.
fn ssi_read(txn: &Txn, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<()> {
    if txn.untracked_reads {
        return Ok(());
    }
    txn.engine().ssi().on_read(txn, lower, upper)
}

/// SSI write hook (ssi.rs), called before the overlay write.
fn ssi_write(txn: &Txn, key: &[u8]) -> Result<()> {
    txn.engine().ssi().on_write(txn, key)
}

impl TxnKv<'_> {

    /// Store an entry that only this transaction reads ([`crate::overlay::Overlay::put_private`]).
    pub fn put_private(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.prepare_write(key, false)?;
        self.txn.overlay.put_private(key, value)
    }
}

impl<B: std::ops::Deref<Target = Txn>> TxnKv<'_, B> {
    /// The query used what it knows of `key` without reading it: a SERIALIZABLE transaction conflicts with
    /// writers of the key as if it had.
    pub fn note_read(&self, key: &[u8]) -> Result<()> {
        ssi_read(&self.txn, Bound::Included(key), Bound::Included(key))
    }

    /// `get` for upkeep and constraint checks, which PostgreSQL does under a dirty snapshot: a SERIALIZABLE
    /// transaction does not count as a reader of the key.
    pub fn get_untracked(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let snap = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        match self.txn.overlay.get(key) {
            Some(entry) => Ok(entry.map(|v| v.to_vec())),
            None => snap.base_get(key),
        }
    }

    /// The value of `key` in the snapshot, without this transaction's writes.
    pub fn snapshot_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?.base_get(key)
    }

    /// The command fails because of the committed value of `key`: a SERIALIZABLE transaction conflicts with
    /// readers of the key as if it had written it.
    pub fn note_write_attempt(&self, key: &[u8]) -> Result<()> {
        ssi_write(&self.txn, key)
    }
}

impl<B: std::ops::Deref<Target = Txn>> KvRead for TxnKv<'_, B> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        ssi_read(&self.txn, Bound::Included(key), Bound::Included(key))?;
        self.get_untracked(key)
    }
    fn committed_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.txn.committed_value(key)
    }
    fn has_uncommitted(&self, key: &[u8]) -> bool {
        self.txn.has_written_key(key)
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let snap = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        ssi_read(&self.txn, lower, upper)?;
        let base = snap.base_scan(lower, upper)?;
        crate::overlay::merge_scan(base, &self.txn.overlay, lower, upper)
    }
    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let snap = self.txn.snapshot.as_ref().ok_or_else(no_snapshot)?;
        ssi_read(&self.txn, lower, upper)?;
        let base = snap.scan_rev(lower, upper)?;
        crate::overlay::merge_scan_rev(base, &self.txn.overlay, lower, upper)
    }
}

impl KvWrite for TxnKv<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.prepare_write(key, true)?;
        ssi_write(self.txn, key)?;
        self.txn.overlay.put(key, value)?;
        self.note_write(key);
        Ok(())
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        let outcome = self.prepare_write(key, true)?;
        let mut existed = self.get_untracked(key)?.is_some();
        // A row committed after the statement snapshot (READ COMMITTED, e.g. found by a
        // referential action) is there to delete although the snapshot does not have it.
        if let Some(LockOutcome::Changed(latest)) = outcome
            && self.txn.overlay.get(key).is_none()
        {
            existed = latest.is_some();
        }
        ssi_write(&*self.txn, key)?;
        self.txn.overlay.delete(key)?;
        self.note_write(key);
        Ok(existed)
    }
}

#[cfg(test)]
mod tests {
    // A `Txn` needs a live `Engine`; behavioral tests (read-only put -> 25006, get before
    // begin_statement -> XX000, own writes visible in get/scan) live in tests/core-07.rs.
    use super::*;

    #[test]
    fn sequence_prefix_detection() {
        let mut k = SpaceId::SEQUENCES.prefix().to_vec();
        k.extend_from_slice(b"x");
        assert!(k.starts_with(&SpaceId::SEQUENCES.prefix()));
        assert!(!SpaceId::CATALOG.prefix().starts_with(&SpaceId::SEQUENCES.prefix()));
    }

    #[test]
    fn can_bulk_insert_allows_attempt_logging_while_can_bulk_write_stays_strict() {
        let vfs: std::sync::Arc<dyn pgarbor_storage::Vfs> = std::sync::Arc::new(pgarbor_storage::MemVfs::new());
        let engine = crate::engine::Engine::create(
            std::path::Path::new("/t/bulk_flags.pga"),
            &crate::options::EngineOptions {
                vfs: Some(vfs),
                sync: pgarbor_storage::SyncMode::Off,
                ..Default::default()
            },
        )
        .expect("engine");
        let session = engine
            .attach_session(&crate::options::SessionRequest::embedded("main"))
            .expect("session");
        let mut txn = engine
            .begin(
                &session,
                &crate::types::TxnOptions {
                    kind: crate::types::TxnKind::Implicit,
                    isolation: crate::types::IsolationLevel::ReadCommitted,
                    ..Default::default()
                },
            )
            .expect("begin");
        txn.begin_statement().expect("begin_statement");
        assert!(txn.kv("INSERT").can_bulk_write());
        assert!(txn.kv("INSERT").can_bulk_insert());

        txn.overlay.set_logging(true).expect("set_logging");
        assert!(!txn.kv("DELETE").can_bulk_write());
        assert!(txn.kv("INSERT").can_bulk_insert());
        txn.rollback().expect("rollback implicit");

        let mut explicit = engine
            .begin(
                &session,
                &crate::types::TxnOptions {
                    kind: crate::types::TxnKind::Explicit,
                    isolation: crate::types::IsolationLevel::ReadCommitted,
                    ..Default::default()
                },
            )
            .expect("begin explicit");
        explicit.begin_statement().expect("begin_statement");
        assert!(!explicit.kv("INSERT").can_bulk_insert());
        assert!(!explicit.kv("DELETE").can_bulk_write());
        explicit.savepoint("sp1").expect("savepoint");
        assert!(!explicit.kv("INSERT").can_bulk_insert());
        assert!(!explicit.kv("DELETE").can_bulk_write());
    }
}
