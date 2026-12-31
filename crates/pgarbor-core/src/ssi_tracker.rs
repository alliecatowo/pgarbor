//! Public [`SsiTracker`] API, [`finish_txn`], and SSI unit tests extracted from `ssi.rs`.
use super::{
    own, IndexItem, IndexItems, Inner, KeyRange, Phase, PreparedReads, Scope,
    SireadHolder, Status, Waiter, MAX_READ_RANGES,
};
use crate::txn::{Txn, TxnSnapshot};
use crate::types::{IsolationLevel, SessionId};
use pgarbor_common::{Oid, Result, TxnId, FIRST_NORMAL_OID};
use std::collections::HashSet;
use std::ops::Bound;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

// CONTRACT
#[derive(Debug)]
pub struct SsiTracker {
    inner: Mutex<Inner>,
    /// Signalled when a transaction a DEFERRABLE one may be waiting for finishes.
    finished_cv: Condvar,
    /// `max_pred_locks_per_relation` SIGHUP GUC (PG default `-2`).
    max_pred_locks_per_relation: AtomicI64,
    /// `max_pred_locks_per_page` SIGHUP GUC (PG default `2`).
    max_pred_locks_per_page: AtomicI64,
    /// `max_pred_locks_per_transaction` Postmaster GUC (PG default `64`).
    max_pred_locks_per_transaction: AtomicI64,
    /// `serializable_buffers` Postmaster GUC in 8 KiB pages (PG default `32`, range `16..=131_072`).
    serializable_buffers: AtomicU64,
}

const DEFAULT_SERIALIZABLE_BUFFERS: u64 = 32;
const SERIALIZABLE_PAGE_SIZE: u64 = 8192;
const MIN_SERIALIZABLE_BUFFERS: u64 = 16;
const MAX_SERIALIZABLE_BUFFERS: u64 = 131_072;

impl Default for SsiTracker {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            finished_cv: Condvar::new(),
            max_pred_locks_per_relation: AtomicI64::new(-2),
            max_pred_locks_per_page: AtomicI64::new(2),
            max_pred_locks_per_transaction: AtomicI64::new(64),
            serializable_buffers: AtomicU64::new(DEFAULT_SERIALIZABLE_BUFFERS),
        }
    }
}

impl SsiTracker {
    pub fn new() -> SsiTracker {
        SsiTracker::default()
    }

    /// Update predicate-lock limits (`max_pred_locks_per_relation`, `max_pred_locks_per_page`).
    pub fn set_pred_lock_limits(&self, per_rel: i64, per_page: i64) {
        self.max_pred_locks_per_relation.store(per_rel, Ordering::Release);
        self.max_pred_locks_per_page.store(per_page, Ordering::Release);
    }

    /// Current `(max_pred_locks_per_relation, max_pred_locks_per_page)` limits.
    pub fn pred_lock_limits(&self) -> (i64, i64) {
        (
            self.max_pred_locks_per_relation.load(Ordering::Acquire),
            self.max_pred_locks_per_page.load(Ordering::Acquire),
        )
    }

    /// Set `max_pred_locks_per_transaction` (PG Postmaster GUC, default `64`, minimum `10`).
    pub fn set_max_pred_locks_per_transaction(&self, limit: i64) {
        self.max_pred_locks_per_transaction.store(limit.max(10), Ordering::Release);
    }

    /// Current `max_pred_locks_per_transaction` setting.
    pub fn max_pred_locks_per_transaction(&self) -> i64 {
        self.max_pred_locks_per_transaction.load(Ordering::Acquire)
    }

    /// Set `serializable_buffers` in 8 KiB pages (PG Postmaster GUC, default `32`, range `16..=131_072`).
    pub fn set_serializable_buffers(&self, pages: u64) {
        self.serializable_buffers.store(
            pages.clamp(MIN_SERIALIZABLE_BUFFERS, MAX_SERIALIZABLE_BUFFERS),
            Ordering::Release,
        );
    }

    /// Current `serializable_buffers` setting in 8 KiB pages.
    pub fn serializable_buffers(&self) -> u64 {
        self.serializable_buffers.load(Ordering::Acquire)
    }

    /// Total `serializable_buffers` pool size in bytes.
    pub fn serializable_buffer_bytes(&self) -> u64 {
        self.serializable_buffers().saturating_mul(SERIALIZABLE_PAGE_SIZE)
    }

    /// Effective per-relation read-range hull-collapse threshold.
    /// Positive `max_pred_locks_per_relation` clamps to `1..=MAX_READ_RANGES`.
    /// Negative `max_pred_locks_per_relation` derives `per_xact / (-per_rel)` when
    /// `max_pred_locks_per_transaction != 64`; default `(-2, 64)` and `0` preserve `MAX_READ_RANGES`.
    pub fn hull_collapse_limit(&self) -> usize {
        let per_rel = self.max_pred_locks_per_relation.load(Ordering::Acquire);
        if per_rel > 0 {
            return usize::try_from(per_rel).unwrap_or(MAX_READ_RANGES).clamp(1, MAX_READ_RANGES);
        }
        let per_xact = self.max_pred_locks_per_transaction.load(Ordering::Acquire);
        if per_rel < 0 && per_xact != 64 {
            return per_rel
                .checked_neg()
                .and_then(|denom| per_xact.checked_div(denom))
                .unwrap_or(MAX_READ_RANGES as i64)
                .clamp(1, MAX_READ_RANGES as i64) as usize;
        }
        MAX_READ_RANGES
    }

    /// True: all hooks are implemented (module docs). The hooks are no-ops for non-SERIALIZABLE
    /// transactions, so callers may invoke them unconditionally once wired.
    pub fn is_active(&self) -> bool {
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn applies(txn: &Txn) -> bool {
        txn.isolation() == IsolationLevel::Serializable
    }

    fn seq_now(txn: &Txn) -> u64 {
        txn.engine().container().commit_seq().0
    }

    /// Take the first snapshot of a SERIALIZABLE transaction through `take` and start tracking it,
    /// or wait for a safe one (module docs) when it is READ ONLY DEFERRABLE.
    pub(crate) fn begin(&self, txn: &Txn, mut take: impl FnMut() -> Result<TxnSnapshot>) -> Result<TxnSnapshot> {
        let (id, scope) = (txn.id(), (txn.branch(), txn.database()));
        loop {
            let mut g = self.lock();
            let snapshot = take()?;
            let snap_seq = snapshot.commit_seq.0;
            if !(txn.is_read_only() && txn.is_deferrable()) {
                g.register(id, scope, snap_seq, txn.is_read_only(), txn.session.id);
                return Ok(snapshot);
            }
            let pending: HashSet<TxnId> = g
                .xacts
                .iter()
                .filter(|(_, x)| x.scope == scope && x.status != Status::Committed && !x.read_only)
                .map(|(other, _)| *other)
                .collect();
            g.waiters.insert(id, Waiter { snap_seq, pending, safe: true });
            loop {
                match g.waiters.get(&id) {
                    Some(w) if w.safe && !w.pending.is_empty() => {
                        txn.session().update_activity(|a| {
                            a.wait = Some(crate::session::WaitEvent { event_type: "IPC", event: "SafeSnapshot" });
                        });
                    }
                    w => {
                        let safe = w.is_some_and(|w| w.safe);
                        g.waiters.remove(&id);
                        txn.session().update_activity(|a| a.wait = None);
                        if safe {
                            return Ok(snapshot);
                        }
                        break;
                    }
                }
                if let Err(e) = txn.check_interrupts() {
                    g.waiters.remove(&id);
                    txn.session().update_activity(|a| a.wait = None);
                    return Err(e);
                }
                // Timed, to notice cancellation.
                g = self.finished_cv.wait_timeout(g, Duration::from_millis(10)).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }

    /// The transactions a READ ONLY DEFERRABLE one waits for before it takes its snapshot as safe (PG
    /// `GetSafeSnapshotBlockingPids`); empty when `waiter` does not wait.
    pub fn safe_snapshot_blockers(&self, waiter: TxnId) -> Vec<TxnId> {
        self.lock().waiters.get(&waiter).map_or_else(Vec::new, |w| w.pending.iter().copied().collect())
    }

    /// The SIREAD ranges of every transaction the tracker still retains, by transaction id.
    pub(crate) fn siread_holders(&self) -> Vec<SireadHolder> {
        let mut holders: Vec<SireadHolder> = self
            .lock()
            .xacts
            .iter()
            .filter(|(_, x)| !x.reads.is_empty())
            .map(|(id, x)| SireadHolder { scope: x.scope, session: x.session, txn: *id, reads: x.reads.clone() })
            .collect();
        holders.sort_by_key(|h| h.txn);
        holders
    }

    /// Record a SIREAD range for a SERIALIZABLE txn.
    pub fn on_read(&self, txn: &Txn, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<()> {
        let system = matches!(upper, Bound::Included(k) | Bound::Excluded(k) if k <= FIRST_NORMAL_OID.to_be_bytes().as_slice());
        if !Self::applies(txn) || system {
            return Ok(());
        }
        let seen = txn.snapshot().map_or(0, |s| s.commit_seq.0);
        let limit = self.hull_collapse_limit();
        self.lock().read_with_limit(txn.id(), KeyRange { lo: own(lower), hi: own(upper) }, seen, limit)
    }

    /// Record a write and create rw-conflict edges.
    pub fn on_write(&self, txn: &Txn, key: &[u8]) -> Result<()> {
        if !Self::applies(txn) || key < FIRST_NORMAL_OID.to_be_bytes().as_slice() {
            return Ok(());
        }
        self.lock().write(txn.id(), key)
    }

    /// `txn` searches `index`, whose entries have no order. Returns the keys other transactions stored there
    /// that it does not see: the caller reports with [`SsiTracker::conflict_with_writer`] whose key the search
    /// would have found.
    pub fn on_search(&self, txn: &Txn, index: Oid, search: IndexItem) -> Result<IndexItems> {
        if !Self::applies(txn) {
            return Ok(Vec::new());
        }
        let seen = txn.snapshot().map_or(0, |s| s.commit_seq.0);
        self.lock().search(txn.id(), index, search, seen)
    }

    /// `txn` stores a key in such an index. Returns the searches of other transactions that do not see it, for
    /// [`SsiTracker::conflict_with_reader`].
    pub fn on_index_key(&self, txn: &Txn, index: Oid, key: IndexItem) -> Result<IndexItems> {
        if !Self::applies(txn) {
            return Ok(Vec::new());
        }
        self.lock().index_key(txn.id(), index, key)
    }

    pub fn conflict_with_writer(&self, txn: &Txn, writer: TxnId) -> Result<()> {
        self.lock().add_edge(txn.id(), writer, txn.id(), Phase::Read)
    }

    pub fn conflict_with_reader(&self, txn: &Txn, reader: TxnId) -> Result<()> {
        self.lock().add_edge(reader, txn.id(), txn.id(), Phase::Write)
    }

    /// What the record of a prepared transaction stores of its conflicts.
    pub(crate) fn prepared_reads(&self, id: TxnId) -> PreparedReads {
        let inner = self.lock();
        let Some(x) = inner.xacts.get(&id) else { return PreparedReads::default() };
        let mut searched: Vec<Oid> = x.searches.keys().copied().collect();
        let mut keyed: Vec<Oid> = x.index_keys.keys().copied().collect();
        searched.sort_unstable();
        keyed.sort_unstable();
        PreparedReads { reads: x.reads.clone(), writes: x.writes.clone(), searched, keyed }
    }

    /// Track a prepared transaction again after a restart. Who it had conflicts with is lost, so as in
    /// PG `predicatelock_twophase_recover` it counts as having one out: whoever reads what it wrote fails.
    pub(crate) fn restore(&self, id: TxnId, scope: Scope, snap_seq: u64, state: PreparedReads) {
        let mut inner = self.lock();
        inner.register(id, scope, snap_seq, false, SessionId(-1));
        if let Some(x) = inner.xacts.get_mut(&id) {
            x.status = Status::Committing;
            x.reads = state.reads;
            x.writes = state.writes;
            x.searched_before = state.searched;
            x.keyed_before = state.keyed;
            // A transaction that committed before all others.
            x.gone_out = Some((0, 0));
        }
    }

    /// Dangerous-structure check at commit.
    pub fn pre_commit(&self, txn: &Txn) -> Result<()> {
        if !Self::applies(txn) {
            return Ok(());
        }
        let seq = Self::seq_now(txn);
        self.lock().pre_commit(txn.id(), seq)
    }

    /// Transaction finished (commit or abort): release / age out its SIREAD state.
    pub fn on_finish(&self, txn: &Txn, committed: bool) -> Result<()> {
        if !Self::applies(txn) {
            return Ok(());
        }
        let seq = Self::seq_now(txn);
        self.lock().finish(txn.id(), committed, seq);
        self.finished_cv.notify_all();
        Ok(())
    }
}

/// Commit (`committed`, called after durability) or rollback hook of the transaction `txn`. A free
/// function so `Txn` gains no methods; a no-op unless the transaction is SERIALIZABLE.
pub(crate) fn finish_txn(txn: &Txn, committed: bool) {
    let _ = txn.engine().ssi().on_finish(txn, committed);
}

#[cfg(test)]
#[path = "ssi_tracker_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ssi_tracker_siread_tests.rs"]
mod siread_holder_tests;
