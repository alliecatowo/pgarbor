//! Public [`SsiTracker`] API, [`finish_txn`], and SSI unit tests extracted from `ssi.rs`.
use super::{
    own, IndexItem, IndexItems, Inner, KeyRange, Phase, PreparedReads, Scope,
    SireadHolder, Status, Waiter, MAX_READ_RANGES,
};
#[cfg(test)]
use super::MESSAGE;
use crate::txn::{Txn, TxnSnapshot};
use crate::types::{IsolationLevel, SessionId};
#[cfg(test)]
use pgarbor_common::{BranchId, PgError, SqlState};
use pgarbor_common::{Oid, Result, TxnId, FIRST_NORMAL_OID};
use std::collections::HashSet;
use std::ops::Bound;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Arc;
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
mod tests {
    use super::*;

    const SC: Scope = (BranchId([1; 16]), 5);

    fn t(n: u64) -> TxnId {
        TxnId(n)
    }

    fn reg(i: &mut Inner, id: u64, snap: u64, ro: bool) {
        i.register(t(id), SC, snap, ro, SessionId(1));
    }

    fn rd(i: &mut Inner, id: u64, lo: &[u8], hi: &[u8]) -> Result<()> {
        i.read(t(id), KeyRange { lo: Bound::Included(lo.to_vec()), hi: Bound::Included(hi.to_vec()) }, 0)
    }

    fn is_ssi(e: &PgError) -> bool {
        e.sqlstate == SqlState::SERIALIZATION_FAILURE
            && e.message == MESSAGE
            && e.hint.as_deref() == Some("The transaction might succeed if retried.")
            && e.detail.as_deref().is_some_and(|d| d.starts_with("Reason code: Canceled on "))
    }

    #[test]
    fn idle_reader_does_not_retain_completed_readers() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, true);
        rd(&mut i, 1, b"x", b"x").unwrap();
        for id in 2..100 {
            reg(&mut i, id, 1, true);
            rd(&mut i, id, b"x", b"x").unwrap();
            i.pre_commit(t(id), 1).unwrap();
            i.finish(t(id), true, 1);
            assert_eq!(i.xacts.len(), 1);
            assert!(i.finished.is_empty());
        }
        // A capable writer can conflict with a completed reader, so retain it until the writer finishes.
        reg(&mut i, 100, 1, false);
        reg(&mut i, 101, 1, true);
        rd(&mut i, 101, b"x", b"x").unwrap();
        i.pre_commit(t(101), 1).unwrap();
        i.finish(t(101), true, 1);
        assert!(i.xacts.contains_key(&t(101)));
        i.write(t(100), b"x").unwrap();
        assert!(i.xacts[&t(101)].outs.contains(&t(100)));
        i.finish(t(100), false, 1);
        assert_eq!(i.xacts.len(), 1);
    }

    #[test]
    fn write_skew_two_doctors_aborts_one() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"doc1", b"doc2").unwrap();
        rd(&mut i, 2, b"doc1", b"doc2").unwrap();
        i.write(t(1), b"doc1").unwrap();
        i.write(t(2), b"doc2").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        let e = i.pre_commit(t(2), 2).unwrap_err();
        assert!(is_ssi(&e), "{e:?}");
        assert_eq!(
            e.detail.as_deref(),
            Some("Reason code: Canceled on identification as a pivot, during commit attempt.")
        );
        i.finish(t(2), false, 2);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn write_skew_second_committer_fails_at_write() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"doc1", b"doc2").unwrap();
        rd(&mut i, 2, b"doc1", b"doc2").unwrap();
        i.write(t(1), b"doc1").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        let e = i.write(t(2), b"doc2").unwrap_err();
        assert!(is_ssi(&e), "{e:?}");
    }

    #[test]
    fn pivot_aborted_at_own_commit_when_not_yet_doomed() {
        // T1 -> T2 -> T3, T3 commits first; T2 (pivot) must fail.
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        reg(&mut i, 3, 1, false);
        rd(&mut i, 2, b"x", b"x").unwrap(); // T2 -> T3 (T3 writes x)
        i.write(t(3), b"x").unwrap();
        rd(&mut i, 1, b"y", b"y").unwrap(); // T1 -> T2 (T2 writes y)
        i.write(t(2), b"y").unwrap();
        i.pre_commit(t(3), 1).unwrap();
        i.finish(t(3), true, 2);
        let e = i.pre_commit(t(2), 2).unwrap_err();
        assert!(is_ssi(&e));
    }

    #[test]
    fn disjoint_ranges_never_conflict() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"a1", b"a9").unwrap();
        rd(&mut i, 2, b"b1", b"b9").unwrap();
        i.write(t(1), b"a5").unwrap();
        i.write(t(2), b"b5").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        i.pre_commit(t(2), 2).unwrap();
        i.finish(t(2), true, 3);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn adjacent_exclusive_bounds_do_not_touch() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        i.read(t(1), KeyRange { lo: Bound::Included(b"a".to_vec()), hi: Bound::Excluded(b"m".to_vec()) }, 0).unwrap();
        i.write(t(2), b"m").unwrap();
        assert!(i.xacts[&t(1)].outs.is_empty());
        i.write(t(2), b"l").unwrap();
        assert!(i.xacts[&t(1)].outs.contains(&t(2)));
    }

    #[test]
    fn empty_and_inverted_ranges_are_ignored() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        i.write(t(2), b"k").unwrap();
        rd(&mut i, 1, b"z", b"a").unwrap();
        i.read(t(1), KeyRange { lo: Bound::Excluded(b"k".to_vec()), hi: Bound::Excluded(b"k".to_vec()) }, 0).unwrap();
        assert!(i.xacts[&t(1)].outs.is_empty());
    }

    #[test]
    fn visible_committed_writer_is_not_concurrent() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        i.write(t(1), b"k").unwrap();
        reg(&mut i, 3, 2, false); // older snapshot: concurrent
        i.pre_commit(t(1), 2).unwrap();
        i.finish(t(1), true, 3);
        reg(&mut i, 2, 3, false); // snapshot includes seq 3
        rd(&mut i, 2, b"k", b"k").unwrap();
        assert!(i.xacts[&t(2)].outs.is_empty());
        rd(&mut i, 3, b"k", b"k").unwrap();
        assert!(i.xacts[&t(3)].outs.contains(&t(1)));
    }

    /// PG docs / README-SSI read-only anomaly: T2 (receipt) reads batch, T3 (close batch) commits,
    /// T1 (report, READ ONLY) snapshots after T3 and reads receipts T2 is about to add.
    #[test]
    fn read_only_anomaly_aborts_pivot() {
        let mut i = Inner::default();
        reg(&mut i, 2, 5, false);
        rd(&mut i, 2, b"batch", b"batch").unwrap();
        reg(&mut i, 3, 5, false);
        i.write(t(3), b"batch").unwrap(); // T2 -> T3
        i.pre_commit(t(3), 5).unwrap();
        i.finish(t(3), true, 6);
        i.write(t(2), b"receipt").unwrap();
        reg(&mut i, 1, 6, true); // report snapshot sees T3
        rd(&mut i, 1, b"batch", b"batch").unwrap();
        rd(&mut i, 1, b"receipt", b"receipt").unwrap(); // T1 -> T2: dangerous
        let e = i.pre_commit(t(2), 6).unwrap_err();
        assert!(is_ssi(&e));
        i.finish(t(2), false, 6);
        i.pre_commit(t(1), 6).unwrap();
        i.finish(t(1), true, 6);
    }

    #[test]
    fn read_only_before_t3_commit_is_safe() {
        let mut i = Inner::default();
        reg(&mut i, 2, 5, false);
        rd(&mut i, 2, b"batch", b"batch").unwrap();
        reg(&mut i, 1, 5, true); // report snapshots BEFORE T3 commits
        reg(&mut i, 3, 5, false);
        i.write(t(3), b"batch").unwrap();
        i.pre_commit(t(3), 5).unwrap();
        i.finish(t(3), true, 6);
        i.write(t(2), b"receipt").unwrap();
        rd(&mut i, 1, b"receipt", b"receipt").unwrap();
        i.pre_commit(t(2), 6).unwrap();
        i.finish(t(2), true, 7);
        i.pre_commit(t(1), 7).unwrap();
        i.finish(t(1), true, 7);
    }

    #[test]
    fn rolled_back_transactions_leave_no_edges() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"a", b"z").unwrap();
        i.write(t(2), b"k").unwrap();
        assert!(i.xacts[&t(1)].outs.contains(&t(2)));
        i.finish(t(2), false, 1);
        assert!(i.xacts[&t(1)].outs.is_empty());
        i.finish(t(1), true, 1);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn committed_state_is_garbage_collected() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        i.write(t(1), b"k").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        assert!(i.xacts.contains_key(&t(1))); // T2 may still not see it
        i.finish(t(2), false, 2);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn read_ranges_collapse_but_still_conflict() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        for n in 0..(MAX_READ_RANGES as u32 + 5) {
            let k = n.to_be_bytes();
            i.read(t(1), KeyRange { lo: Bound::Included(k.to_vec()), hi: Bound::Included(k.to_vec()) }, 0).unwrap();
        }
        assert!(i.xacts[&t(1)].reads.len() <= MAX_READ_RANGES);
        reg(&mut i, 2, 1, false);
        i.write(t(2), &3u32.to_be_bytes()).unwrap();
        assert!(i.xacts[&t(1)].outs.contains(&t(2)));
    }

    #[test]
    fn range_cover_ordering() {
        let a = KeyRange { lo: Bound::Unbounded, hi: Bound::Unbounded };
        let b = KeyRange { lo: Bound::Included(b"a".to_vec()), hi: Bound::Excluded(b"b".to_vec()) };
        assert!(a.covers(&b));
        assert!(!b.covers(&a));
        let c = KeyRange { lo: Bound::Excluded(b"a".to_vec()), hi: Bound::Included(b"b".to_vec()) };
        assert!(!b.covers(&c) && !c.covers(&b));
    }

    #[test]
    fn index_items_are_handed_out_to_concurrent_transactions_only() {
        let mut i = Inner::default();
        reg(&mut i, 1, 5, false);
        reg(&mut i, 2, 5, false);
        let item = |n: i32| Arc::new(n) as IndexItem;
        let seen = |items: IndexItems| {
            items.into_iter().map(|(t, v)| (t.0, v.iter().map(|x| *x.downcast_ref::<i32>().unwrap()).collect::<Vec<_>>())).collect::<Vec<_>>()
        };
        assert!(seen(i.search(t(1), 7, item(10), 0).unwrap()).is_empty());
        assert_eq!(seen(i.index_key(t(2), 7, item(20)).unwrap()), [(1, vec![10])]);
        assert!(seen(i.index_key(t(2), 8, item(21)).unwrap()).is_empty());
        assert_eq!(seen(i.search(t(1), 7, item(11), 0).unwrap()), [(2, vec![20])]);
        // Another database's index with that OID.
        i.register(t(3), (BranchId([1; 16]), 6), 5, false, SessionId(1));
        assert!(seen(i.search(t(3), 7, item(12), 0).unwrap()).is_empty());
        // 1 -> 2 and 2 -> 1: whoever is second to commit fails. An edge to one that rolled back is none.
        i.add_edge(t(1), t(2), t(1), Phase::Read).unwrap();
        i.add_edge(t(2), t(9), t(2), Phase::Read).unwrap();
        i.add_edge(t(2), t(1), t(2), Phase::Read).unwrap();
        i.pre_commit(t(1), 5).unwrap();
        i.finish(t(1), true, 6);
        assert!(is_ssi(&i.pre_commit(t(2), 6).unwrap_err()));
        // A transaction that begins after the commit sees what 1 stored, and searches nothing 1 did.
        reg(&mut i, 4, 6, false);
        assert_eq!(seen(i.search(t(4), 7, item(13), 0).unwrap()), [(2, vec![20])]);
    }

    #[test]
    fn many_reads_collapse_within_their_relation() {
        let mut i = Inner::default();
        reg(&mut i, 1, 5, false);
        let key = |relation: u32, n: u32| [relation.to_be_bytes(), n.to_be_bytes()].concat();
        rd(&mut i, 1, &key(20, 7), &key(20, 7)).unwrap();
        for n in 0..=MAX_READ_RANGES as u32 {
            rd(&mut i, 1, &key(30, n * 2), &key(30, n * 2)).unwrap();
        }
        let hit = |i: &Inner, k: Vec<u8>| i.xacts[&t(1)].reads.iter().any(|r| r.contains(&k));
        assert!(i.xacts[&t(1)].reads.len() < 5);
        assert!(hit(&i, key(20, 7)) && hit(&i, key(30, 1)) && hit(&i, key(30, 4)));
        assert!(!hit(&i, key(20, 8)) && !hit(&i, key(25, 0)));
    }
}

#[cfg(test)]
mod siread_holder_tests {
    use super::*;

    const SC: Scope = (BranchId([1; 16]), 5);

    fn row_key(relid: u32, rowid: u64) -> Vec<u8> {
        let mut key = relid.to_be_bytes().to_vec();
        key.extend_from_slice(&rowid.to_be_bytes());
        key
    }

    #[test]
    fn holders_carry_the_backend_and_go_with_the_transaction() {
        let t = SsiTracker::new();
        let point = row_key(16384, 7);
        {
            let mut g = t.lock();
            g.register(TxnId(1), SC, 0, false, SessionId(42));
            g.register(TxnId(2), SC, 0, false, SessionId(43));
            g.read(TxnId(1), KeyRange { lo: Bound::Included(point.clone()), hi: Bound::Included(point) }, 0).unwrap();
            let scan = KeyRange { lo: Bound::Included(16384u32.to_be_bytes().to_vec()), hi: Bound::Excluded(16385u32.to_be_bytes().to_vec()) };
            g.read(TxnId(2), scan, 0).unwrap();
        }
        let holders = t.siread_holders();
        assert_eq!(holders.len(), 2);
        assert_eq!((holders[0].txn, holders[0].session, holders[0].scope), (TxnId(1), SessionId(42), SC));
        assert_eq!((holders[1].txn, holders[1].session), (TxnId(2), SessionId(43)));
        assert_eq!(holders[1].reads.len(), 1);
        // A rolled back transaction releases its SIREAD ranges at once.
        t.lock().finish(TxnId(1), false, 0);
        let left = t.siread_holders();
        assert_eq!(left.iter().map(|h| h.txn).collect::<Vec<_>>(), vec![TxnId(2)]);
    }

    #[test]
    fn read_replaced_ignores_commits_in_other_scopes() {
        let mut inner = Inner::default();
        let sc_a: Scope = (BranchId([1; 16]), 5);
        let sc_b: Scope = (BranchId([2; 16]), 5);
        let key = row_key(16384, 1);

        // Reader T1 in branch A reads `key` at snapshot 1.
        inner.register(TxnId(1), sc_a, 1, false, SessionId(1));
        inner.read(TxnId(1), KeyRange { lo: Bound::Included(key.clone()), hi: Bound::Included(key.clone()) }, 1).unwrap();

        // Writer T2 in branch B writes the exact same raw key bytes and commits at seq 2.
        inner.register(TxnId(2), sc_b, 1, false, SessionId(2));
        inner.write(TxnId(2), &key).unwrap();
        inner.finish(TxnId(2), true, 2);

        // Writer T3 in branch A writes `key` — branch B's commit MUST NOT suppress the conflict!
        inner.register(TxnId(3), sc_a, 1, false, SessionId(3));
        inner.write(TxnId(3), &key).unwrap();
        assert!(inner.xacts[&TxnId(1)].outs.contains(&TxnId(3)));
        assert!(inner.xacts[&TxnId(3)].ins.contains(&TxnId(1)));
    }

    #[test]
    fn max_pred_locks_per_relation_controls_hull_collapse() {
        let tracker = SsiTracker::new();
        assert_eq!(tracker.pred_lock_limits(), (-2, 2));
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);

        // Positive setting lowers the hull-collapse threshold.
        tracker.set_pred_lock_limits(3, 4);
        assert_eq!(tracker.pred_lock_limits(), (3, 4));
        assert_eq!(tracker.hull_collapse_limit(), 3);

        let limit = tracker.hull_collapse_limit();
        let mut inner = tracker.lock();
        inner.register(TxnId(1), SC, 0, false, SessionId(1));
        for n in 0..4u64 {
            let k = row_key(16384, n * 10);
            inner
                .read_with_limit(TxnId(1), KeyRange { lo: Bound::Included(k.clone()), hi: Bound::Included(k) }, 0, limit)
                .unwrap();
        }
        assert_eq!(inner.xacts[&TxnId(1)].reads.len(), 1);
        assert!(inner.xacts[&TxnId(1)].reads[0].contains(&row_key(16384, 15)));
        drop(inner);

        // Non-positive values preserve MAX_READ_RANGES (default -2 or 0).
        tracker.set_pred_lock_limits(0, 2);
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
        tracker.set_pred_lock_limits(-2, 2);
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
        tracker.set_pred_lock_limits(10_000, 2);
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
    }

    #[test]
    fn max_pred_locks_per_transaction_scales_negative_per_rel_limit() {
        let tracker = SsiTracker::new();
        assert_eq!(tracker.max_pred_locks_per_transaction(), 64);
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);

        tracker.set_max_pred_locks_per_transaction(1);
        assert_eq!(tracker.max_pred_locks_per_transaction(), 10);
        // per_rel == -2, per_xact == 10 => 10 / 2 == 5
        assert_eq!(tracker.hull_collapse_limit(), 5);

        tracker.set_max_pred_locks_per_transaction(128);
        assert_eq!(tracker.max_pred_locks_per_transaction(), 128);
        assert_eq!(tracker.hull_collapse_limit(), 64);

        // per_rel == -100 clamps to 1
        tracker.set_pred_lock_limits(-100, 2);
        assert_eq!(tracker.hull_collapse_limit(), 1);

        // per_rel == i64::MIN does not overflow
        tracker.set_pred_lock_limits(i64::MIN, 2);
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);

        // per_rel == 0 ignores per_xact; positive per_rel takes precedence
        tracker.set_pred_lock_limits(0, 2);
        assert_eq!(tracker.hull_collapse_limit(), MAX_READ_RANGES);
        tracker.set_pred_lock_limits(7, 2);
        assert_eq!(tracker.hull_collapse_limit(), 7);
    }

    #[test]
    fn serializable_buffers_clamps_and_reports_bytes() {
        let tracker = SsiTracker::new();
        assert_eq!(tracker.serializable_buffers(), 32);
        assert_eq!(tracker.serializable_buffer_bytes(), 32 * 8192);
        tracker.set_serializable_buffers(4);
        assert_eq!(tracker.serializable_buffers(), 16);
        assert_eq!(tracker.serializable_buffer_bytes(), 16 * 8192);
        tracker.set_serializable_buffers(64);
        assert_eq!(tracker.serializable_buffers(), 64);
        assert_eq!(tracker.serializable_buffer_bytes(), 64 * 8192);
        tracker.set_serializable_buffers(500_000);
        assert_eq!(tracker.serializable_buffers(), 131_072);
    }
}
