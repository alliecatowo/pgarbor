//! `Txn`: one transaction on one branch/database (ARCHITECTURE §7, TXN-01..08). Lease CORE-04
//! (opus) for `begin`, `begin_statement`, `set_*`, `lock_key*`, `lock_relation`, `rollback`,
//! `release_all`. Accessors and `Drop` are implemented.
//!
//! Methods of `Txn` are spread over files by concern, each method declared in exactly ONE file:
//! txn.rs (lifecycle, snapshots, locks), savepoint.rs (SAVEPOINT/RELEASE/ROLLBACK TO),
//! commit.rs (COMMIT), txn_kv.rs (`kv()` view). Implementers must NOT add new methods to `Txn`;
//! put helpers in private free functions of their own file.
//!
//! # Snapshots (TXN-02, TXN-07, TXN-08)
//! A snapshot is ONE `pgarbor_storage::Snapshot` plus the branch record read from THAT snapshot's
//! directory, and the database tree `snap.tree(record.database_root(db))` of that same snapshot.
//! Never pair a root read from one storage snapshot with another snapshot (a newer root against an
//! older snapshot fails with XX001 `page_out_of_range`): always go through
//! `Engine::branch_head`, which returns the matched triple.
//! - READ COMMITTED / READ UNCOMMITTED: `begin_statement` takes a fresh head every statement.
//! - REPEATABLE READ / SERIALIZABLE: the first `begin_statement` takes it; later ones keep it.
//!   Own writes live in the overlay and are visible through `kv()` over any snapshot.
//!
//! # Branch generation guard
//! `begin` records `record.generation`. Every fresh head (`begin_statement` in RC, `lock_key`
//! outcome checks, commit) verifies the record is still Active with the same generation; otherwise
//! `error::branch_changed_under_transaction(name)` (forced reset/delete happened under us).
//!
//! # Key locks and LockOutcome (TXN-09)
//! `lock_key(key, mode, policy)`:
//! 1. Fast path: `held_keys[key]` exists with a mode at least as strong (ForUpdate > ForNoKeyUpdate
//!    > ForShare > ForKeyShare) → skip the lock manager, but still compute step 4.
//! 2. `locks.acquire(session, Transaction{txn, current_subxact}, Key{branch, db, key}, mode,
//!    policy, limits)`; `NotAvailable` → `LockOutcome::NotAvailable`.
//! 3. Record `held_keys[key] = (mode, current_subxact)`.
//! 4. Outcome: if no snapshot yet → `Unchanged`. Take `head = engine.branch_head(..)` AFTER the
//!    grant (so a just-committed holder's change is visible). If `head.snapshot.commit_seq() ==`
//!    the txn snapshot's commit seq → `Unchanged` (nothing committed since). Else compare
//!    `head.tree.get(key)` with `self.snapshot.get(key)` (snapshot tree only, NOT the overlay):
//!    equal → `Unchanged`, else `Changed(latest)`.
//!    `lock_key_for_write`: `lock_key(key, ForUpdate, Block)`; under RR/SERIALIZABLE `Changed(Some)` →
//!    `error::serialization_concurrent_update()`, `Changed(None)` →
//!    `error::serialization_concurrent_delete()`; RC returns the outcome for EvalPlanQual.
//!
//! # Write tracking
//! First successful write (TxnKv put/delete) sets `wrote = true` and the session activity
//! `backend_xid = Some(id)`.
pub use pgarbor_storage::WriteBatch;
use crate::engine::Engine;
use crate::error;
use crate::later::LaterCatalog;
use crate::locks::mode::LockMode;
use crate::locks::table::LockScope;
use crate::locks::tag::LockTag;
use crate::overlay::Overlay;
use crate::savepoint::Savepoint;
use crate::sequence::state::SequenceState;
use crate::session::SessionShared;
use crate::shared_keys;
use crate::types::{
    AcquireResult, IsolationLevel, LockOutcome, SessionId, SubXactId, TxnKind, TxnOptions, TxnState, WaitLimits, WaitPolicy,
};
use crate::versions::TxnVersions;
use pgarbor_common::{BranchId, CommitSeq, KvIter, KvRead, Oid, RelId, Result, TxnId};
use pgarbor_storage::TreeSnapshot;
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

// CONTRACT
/// A key lock this transaction holds (fast-path cache of the lock manager's state).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldKey {
    pub mode: LockMode,
    pub subxact: SubXactId,
}

// CONTRACT
/// The transaction's read snapshot.
#[derive(Clone, Debug)]
pub struct TxnSnapshot {
    /// Tree of the transaction's database as of `commit_seq`.
    pub tree: TreeSnapshot,
    /// Tree of the shared rows, from the same storage snapshot; None on the database that holds
    /// them (amendment pgarbor-core-05).
    pub shared: Option<TreeSnapshot>,
    pub commit_seq: CommitSeq,
    /// What is read as of a later commit (amendment pgarbor-core-later-catalog).
    pub later: Option<Arc<LaterCatalog>>,
    /// Atomic root-carrying pin keeping this snapshot's `PageId` roots alive under reclaim (C1).
    pub pin: Option<Arc<pgarbor_storage::gc::RootPinGuard>>,
}

/// The snapshot of a statement that waits for one it called ([`Txn::push_statement_snapshot`]).
#[derive(Debug)]
pub struct OuterSnapshot {
    txn: TxnId,
    snapshot: TxnSnapshot,
    xids: Option<XidSnapshot>,
}

impl TxnSnapshot {
    /// Committed value of `key`, from the tree that owns it.
    pub(crate) fn base_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.later.as_ref().map(|later| later.get(key)).transpose()?.flatten() {
            Some(value) => Ok(value),
            None => base_get(&self.tree, self.shared.as_ref(), key),
        }
    }

    pub(crate) fn base_scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        match &self.later {
            Some(later) => later.scan((&self.tree, self.shared.as_ref()), lower, upper),
            None => base_scan(&self.tree, self.shared.as_ref(), lower, upper),
        }
    }

    pub(crate) fn base_visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        if bounds_are_empty(lower, upper) {
            return Ok(());
        }
        if self.later.is_none()
            && (self.shared.is_none() || !bounds_overlap_shared(lower, upper))
        {
            return self.tree.visit_range(lower, upper, f);
        }
        let mut iter = self.base_scan(lower, upper)?;
        while let Some(pair) = iter.next() {
            let (k, v) = pair?;
            if !f(&k, &v)? {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn base_scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        match &self.later {
            Some(later) => later.scan_rev((&self.tree, self.shared.as_ref()), lower, upper),
            None => base_scan_rev(&self.tree, self.shared.as_ref(), lower, upper),
        }
    }
}

/// See [`Txn::with_own_writes`].
pub struct OwnView<'a> {
    view: &'a TxnSnapshot,
    overlay: &'a crate::overlay::Overlay,
}

impl KvRead for OwnView<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let at = Bound::Included(key);
        Ok(self.scan(at, at)?.next().transpose()?.map(|(_, value)| value))
    }

    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let base = self.view.base_scan(lower, upper)?;
        Ok(Box::new(crate::overlay::merge_scan(base, self.overlay, lower, upper)?))
    }

    fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        visit_snapshot_with_overlay(self.view, self.overlay, lower, upper, f)
    }

    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let base = self.view.base_scan_rev(lower, upper)?;
        crate::overlay::merge_scan_rev(base, self.overlay, lower, upper)
    }
}

/// The committed rows as of the snapshot, the catalog's too.
impl KvRead for TxnSnapshot {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.base_get(key)
    }

    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.base_scan(lower, upper)
    }

    fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.base_visit_range(lower, upper, f)
    }

    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.base_scan_rev(lower, upper)
    }
}

fn bounds_are_empty(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    match (lower, upper) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b
                || (a == b
                    && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_))))
        }
        _ => false,
    }
}

/// Shared keys live exclusively under `SpaceId::CATALOG` (`[0,0,0,1]`) and `SpaceId::BRANCH_META`
/// (`[0,0,0,3]`), so any range disjoint from `[0,0,0,1]..[0,0,0,4]` cannot touch them.
fn bounds_overlap_shared(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    const LOW: &[u8] = &[0, 0, 0, 1];
    const HIGH: &[u8] = &[0, 0, 0, 4];
    let after_high = matches!(lower, Bound::Included(k) | Bound::Excluded(k) if k >= HIGH);
    let before_low = match upper {
        Bound::Included(k) => k < LOW,
        Bound::Excluded(k) => k <= LOW,
        Bound::Unbounded => false,
    };
    !after_high && !before_low
}

fn range_may_overlap_half_open(lower: Bound<&[u8]>, upper: Bound<&[u8]>, start: &[u8], end: &[u8]) -> bool {
    if start >= end {
        return false;
    }
    let after_end = matches!(lower, Bound::Included(k) | Bound::Excluded(k) if k >= end);
    let before_start = match upper {
        Bound::Included(k) => k < start,
        Bound::Excluded(k) => k <= start,
        Bound::Unbounded => false,
    };
    !after_end && !before_start
}

fn range_may_overlap_closed(lower: Bound<&[u8]>, upper: Bound<&[u8]>, first: &[u8], last: &[u8]) -> bool {
    let after_last = match lower {
        Bound::Included(k) => k > last,
        Bound::Excluded(k) => k >= last,
        Bound::Unbounded => false,
    };
    let before_first = match upper {
        Bound::Included(k) => k < first,
        Bound::Excluded(k) => k <= first,
        Bound::Unbounded => false,
    };
    !after_last && !before_first
}

fn visit_snapshot_with_overlay(
    snap: &TxnSnapshot,
    overlay: &Overlay,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<()> {
    if bounds_are_empty(lower, upper) {
        return Ok(());
    }
    let has_rd = !overlay.range_deletes.is_empty()
        && overlay
            .range_deletes
            .iter()
            .any(|(s, e)| range_may_overlap_half_open(lower, upper, s, e));
    let has_runs = !overlay.sorted_runs.is_empty()
        && overlay.sorted_runs.iter().any(|r| {
            r.first_key()
                .zip(r.last_key())
                .is_some_and(|(first, last)| range_may_overlap_closed(lower, upper, first, last))
        });
    if has_rd || has_runs {
        let base = snap.base_scan(lower, upper)?;
        let mut iter = crate::overlay::merge_scan(base, overlay, lower, upper)?;
        while let Some(pair) = iter.next() {
            let (k, v) = pair?;
            if !f(&k, &v)? {
                break;
            }
        }
        return Ok(());
    }
    if overlay.map.is_empty() {
        return snap.base_visit_range(lower, upper, f);
    }
    let mut over_it = overlay.map.range::<[u8], _>((lower, upper)).peekable();
    if over_it.peek().is_none() {
        return snap.base_visit_range(lower, upper, f);
    }
    let mut stopped = false;
    snap.base_visit_range(lower, upper, &mut |bk, bv| {
        while let Some(&(ok, _)) = over_it.peek() {
            match ok.as_slice().cmp(bk) {
                std::cmp::Ordering::Less => {
                    if let Some((ok, ov)) = over_it.next()
                        && let Some(val) = ov
                        && !f(ok, val)?
                    {
                        stopped = true;
                        return Ok(false);
                    }
                }
                std::cmp::Ordering::Equal => {
                    if let Some((ok, ov)) = over_it.next()
                        && let Some(val) = ov
                        && !f(ok, val)?
                    {
                        stopped = true;
                        return Ok(false);
                    }
                    return Ok(true);
                }
                std::cmp::Ordering::Greater => break,
            }
        }
        if !f(bk, bv)? {
            stopped = true;
            return Ok(false);
        }
        Ok(true)
    })?;
    if !stopped {
        for (ok, ov) in over_it {
            if let Some(val) = ov
                && !f(ok, val)?
            {
                break;
            }
        }
    }
    Ok(())
}

pub(crate) fn base_scan<'a>(
    tree: &'a TreeSnapshot,
    shared: Option<&'a TreeSnapshot>,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<KvIter<'a>> {
    match shared {
        Some(shared) => shared_keys::scan(tree, shared, lower, upper),
        None => tree.scan(lower, upper),
    }
}

pub(crate) fn base_scan_rev<'a>(
    tree: &'a TreeSnapshot,
    shared: Option<&'a TreeSnapshot>,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<KvIter<'a>> {
    match shared {
        Some(shared) => shared_keys::scan_rev(tree, shared, lower, upper),
        None => tree.scan_rev(lower, upper),
    }
}

pub(crate) fn base_get(tree: &TreeSnapshot, shared: Option<&TreeSnapshot>, key: &[u8]) -> Result<Option<Vec<u8>>> {
    match shared {
        Some(shared) if shared_keys::is_shared_key(key) => shared.get(key),
        _ => tree.get(key),
    }
}

/// See [`Txn::write_if_unchanged`].
#[derive(Clone, Debug)]
pub(crate) struct GuardedWrite {
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
    pub unchanged: Vec<Vec<u8>>,
    /// What the keys of `unchanged` held, once a prepared transaction no longer has its snapshot.
    pub base: Option<Vec<Option<Vec<u8>>>>,
}

/// The parts of PG's `pg_snapshot`: ids below `xmin` are finished, ids from `xmax` on are not yet
/// visible as started, and `running` lists the other transactions in between.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XidSnapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub running: Vec<u64>,
}

impl XidSnapshot {
    /// `own` is this transaction's id if it has one, `others` the ids assigned to other sessions,
    /// `next` the first id nobody has.
    fn new(own: Option<u64>, mut others: Vec<u64>, next: u64) -> XidSnapshot {
        others.retain(|&x| x < next);
        others.sort_unstable();
        // `xmax` is one past the newest finished id, so in-flight ids at the top fall outside.
        let mut xmax = next;
        while xmax > 0 && (own == Some(xmax - 1) || others.binary_search(&(xmax - 1)).is_ok()) {
            xmax -= 1;
        }
        let xmin = others.first().copied().into_iter().chain(own).fold(xmax, u64::min);
        others.retain(|&x| x < xmax);
        XidSnapshot { xmin, xmax, running: others }
    }

    /// The same view for another transaction, which must take `own` for running.
    pub(crate) fn seen_by_others(&self, own: Option<u64>) -> XidSnapshot {
        let mut seen = self.clone();
        if let Some(own) = own.filter(|x| *x < seen.xmax && !seen.running.contains(x)) {
            seen.running.push(own);
            seen.running.sort_unstable();
        }
        seen
    }
}

#[cfg(test)]
mod xid_snapshot_tests {
    use super::XidSnapshot;

    #[test]
    fn own_and_running_ids_bound_the_snapshot() {
        assert_eq!(XidSnapshot::new(Some(9), vec![], 10), XidSnapshot { xmin: 9, xmax: 9, running: vec![] });
        assert_eq!(XidSnapshot::new(Some(9), vec![5], 12), XidSnapshot { xmin: 5, xmax: 12, running: vec![5] });
    }

    #[test]
    fn an_unassigned_transaction_bounds_nothing() {
        assert_eq!(XidSnapshot::new(None, vec![], 10), XidSnapshot { xmin: 10, xmax: 10, running: vec![] });
        assert_eq!(XidSnapshot::new(None, vec![5], 12), XidSnapshot { xmin: 5, xmax: 12, running: vec![5] });
    }
}

/// Where the tree of a new database comes from.
// CONTRACT
#[derive(Debug)]
pub enum DatabaseSource {
    /// Share the tree of another database (copy on write).
    Copy(Oid),
    /// Build an empty tree from these entries.
    Fresh(WriteBatch),
}

// CONTRACT
#[derive(Debug)]
pub(crate) enum DatabaseOp {
    Create { oid: Oid, source: DatabaseSource },
    Drop { oid: Oid },
}

/// PG `errdetail_busy_db` for database `name`.
fn database_in_use(message: String, sessions: usize, prepared: usize) -> pgarbor_common::PgError {
    let plural = |n: usize, one: &str| if n == 1 { format!("{n} {one}") } else { format!("{n} {one}s") };
    let (verb, users) = match (sessions, prepared) {
        (n, 0) => (n, plural(n, "other session")),
        (0, n) => (n, plural(n, "prepared transaction")),
        (s, p) => (s + p, format!("{} and {}", plural(s, "other session"), plural(p, "prepared transaction"))),
    };
    let verb = if verb == 1 { "is" } else { "are" };
    let detail = format!("There {verb} {users} using the database.");
    pgarbor_common::PgError::new(pgarbor_common::SqlState(*b"55006"), message).with_detail(detail)
}

/// The longest a command waits for the other users of a database to leave (PG `CountOtherDBBackends`).
pub(crate) const DATABASE_USERS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

// CONTRACT
#[derive(Debug)]
pub struct Txn {
    /// Table locks granted that the transaction did not hold before ([`Txn::relation_locks_taken`]).
    pub(crate) relation_locks_taken: u64,
    pub(crate) engine: Arc<Engine>,
    pub(crate) session: Arc<SessionShared>,
    pub(crate) id: TxnId,
    pub(crate) branch: BranchId,
    pub(crate) branch_name: String,
    pub(crate) database: Oid,
    /// `BranchRecord.generation` at begin.
    pub(crate) generation: u64,
    pub(crate) kind: TxnKind,
    pub(crate) isolation: IsolationLevel,
    pub(crate) read_only: bool,
    /// What the transaction started with, before any `SET TRANSACTION`.
    pub(crate) initial: TxnOptions,
    /// Set while a statement writes a temporary relation, which a read-only transaction allows.
    pub(crate) temp_writes: bool,
    /// Reads are not those of a SERIALIZABLE transaction ([`Txn::set_untracked_reads`]).
    pub(crate) untracked_reads: bool,
    pub(crate) deferrable: bool,
    /// Per-transaction `synchronous_commit` setting (initialized from the session setting).
    pub(crate) synchronous_commit: crate::durability::SynchronousCommit,
    /// Pending session-level `SET synchronous_commit = ...` promoted on commit (discarded on rollback).
    pub(crate) session_sync_change: Option<crate::durability::SynchronousCommit>,
    pub(crate) state: TxnState,
    /// None until the first `begin_statement` (PG "FirstSnapshotSet").
    pub(crate) snapshot: Option<TxnSnapshot>,
    /// `snapshot` is only this statement's ([`Txn::begin_passing_statement`]).
    pub(crate) passing: bool,
    /// Data snapshot a utility statement took before it waited for locks ([`Txn::pin_snapshot`]).
    pub(crate) pinned_snapshot: Option<TxnSnapshot>,
    /// Statements that took a snapshot so far.
    pub(crate) statements: u64,
    /// The statement (`statements`) that last wrote a catalog row.
    pub(crate) catalog_written_in: Option<u64>,
    /// An object a statement named before it had to start again: the name and what it was then.
    named_before_restart: Option<(String, u32)>,
    /// The running statement changes only objects that other catalog writers cannot touch.
    parallel_ddl: bool,
    pub(crate) overlay: Overlay,
    pub(crate) attempts: crate::attempt::Attempts,
    /// Writes that depend on what is committed by then ([`Txn::write_if_unchanged`]).
    pub(crate) guarded: Vec<GuardedWrite>,
    /// Other sessions do not wait for this transaction's snapshot ([`Txn::hide_snapshot`]).
    pub(crate) snapshot_hidden: bool,
    /// Suspended queries of this transaction (`session::Running::cursors`).
    pub(crate) cursors: Arc<std::sync::atomic::AtomicUsize>,
    /// Database trees to create or drop with the commit.
    pub(crate) database_ops: Vec<DatabaseOp>,
    /// Private sequence states after [`Txn::detach_sequences`].
    pub(crate) detached_sequences: Option<HashMap<RelId, SequenceState>>,
    pub(crate) savepoints: Vec<Savepoint>,
    pub(crate) new_storage: crate::savepoint::NewStorage,
    /// Tables this transaction indexed with rows its snapshot does not have ([`Txn::note_indexed_later`]).
    pub(crate) indexed_later: std::collections::BTreeSet<RelId>,
    /// Format features of the data written ([`Txn::require_feature`]).
    pub(crate) features: u64,
    /// See [`Txn::note_temp_drop`].
    pub(crate) dropped_temp: bool,
    /// See [`Txn::note_storage_change`].
    pub(crate) storage_changes: Vec<(SubXactId, RelId, crate::later::StorageChange)>,
    /// Last subxact id handed out (ids start at 1; 0 = top level).
    pub(crate) last_subxact: u32,
    pub(crate) held_keys: HashMap<Vec<u8>, HeldKey>,
    /// Keys this transaction has [announced](Txn::announce) items under.
    pub(crate) announced_keys: std::collections::HashSet<LockTag>,
    /// Unconfirmed insertions, innermost last ([`crate::speculative`]).
    pub(crate) speculative: Vec<crate::speculative::Speculation>,
    pub(crate) speculative_count: u32,
    pub(crate) limits: WaitLimits,
    pub(crate) wrote: bool,
    /// Set by `txid_current()`-style calls that assign the transaction id without a write (PG GetTopTransactionId).
    /// The SQL-visible transaction id. Unlike `id`, reserved at begin, it is allocated when first
    /// needed (PG `GetTopTransactionId`), so a snapshot taken before then sees it as not started.
    pub(crate) xid: Option<TxnId>,
    pub(crate) stable_latest_xid: std::sync::atomic::AtomicU64,
    pub(crate) xid_snapshot: Option<XidSnapshot>,
    /// Row versions written, ended and locked so far ([`crate::versions`]).
    pub(crate) versions: TxnVersions,
    pub(crate) started_unix_us: u64,
    /// Snapshots exported so far ([`Txn::export_snapshot`]).
    pub(crate) exported_snapshots: u32,
    /// The identifier under which `PREPARE TRANSACTION` stored this one: `COMMIT PREPARED` is committing it.
    pub(crate) prepared_gid: Option<String>,
    /// Set by commit/rollback; `Drop` releases locks only when false.
    pub(crate) finished: bool,
    /// Set once `finish_versions` ran so `release_all` skips a redundant second `RowMarks::prune`.
    pub(crate) versions_finished: bool,
    /// What the transaction counted for the cumulative statistics.
    pub(crate) stats: pgarbor_common::relstats::TxnStats,
}

// CONTRACT: Txn moves between threads with its session (wire: thread per connection).
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Txn>();
};

impl Txn {
    /// Start a transaction for `session` (called by `Engine::begin`).
    /// - `id = engine.next_txn_id()`; `head = engine.branch_head(session.branch, session.database_oid)`
    ///   (branch deleted → `pgarbor_branches::error::branch_deleted`), keep `generation` and name;
    ///   do NOT keep the head's snapshot (snapshots are taken by `begin_statement`).
    /// - read-only engine forces `read_only = true`.
    /// - session activity: `xact_start_us = now`, `txn = Some(id)`, `backend_xid = None`.
    /// - register `session_txn` for deadlock reports happens lazily in the lock manager.
    pub fn begin(engine: Arc<Engine>, session: Arc<SessionShared>, opts: &TxnOptions) -> Result<Txn> {
        let txn = Txn::prepare(engine, session, opts)?;
        txn.start_running();
        Ok(txn)
    }

    /// Let other sessions see this transaction as the one its session is in.
    pub(crate) fn start_running(&self) {
        self.session.update_activity(|a| {
            a.xact_start_us = Some(self.started_unix_us);
            a.txn = Some(self.id);
            a.backend_xid = None;
            a.xid_commit_seq = None;
            a.wait = None;
        });
        let cursors = Arc::clone(&self.cursors);
        *self.session.running() = Some(crate::session::Running { txn: self.id, snapshot: None, cursors });
    }

    /// The end of [`Txn::start_running`]. It comes before the locks go, so that whoever waits for this
    /// transaction either sees it over or is woken by the release of its locks.
    pub(crate) fn stop_running(&self) {
        let mut running = self.session.running();
        if running.as_ref().is_some_and(|r| r.txn == self.id) {
            *running = None;
        }
    }

    /// Tell other sessions which snapshot this transaction reads under. The oldest one counts while
    /// a cursor may still use it.
    fn publish_snapshot(&self) {
        let mut running = self.session.running();
        let Some(running) = running.as_mut().filter(|r| r.txn == self.id) else { return };
        let suspended = self.cursors.load(std::sync::atomic::Ordering::SeqCst) > 0;
        if suspended && running.snapshot.is_some() {
            return;
        }
        running.snapshot = self.snapshot.as_ref().filter(|_| !self.snapshot_hidden).map(|s| crate::session::HeldSnapshot {
            commit_seq: s.commit_seq,
            xmin: self.xid_snapshot.as_ref().map_or(0, |x| x.xmin),
            whole_transaction: !self.isolation.uses_statement_snapshot(),
        });
    }

    pub(crate) fn prepare(engine: Arc<Engine>, session: Arc<SessionShared>, opts: &TxnOptions) -> Result<Txn> {
        let (branch_name, generation) = engine.branch_info(&session.branch, session.database_oid)?;
        let id = engine.next_txn_id();
        let now = now_unix_us();
        let read_only = opts.read_only || engine.is_read_only();
        let synchronous_commit = engine.session_synchronous_commit(session.id);
        let stats = pgarbor_common::relstats::TxnStats::new(Arc::clone(&engine.stats), (session.branch, session.database_oid));
        if !session.internal || session.autovacuum {
            stats.set_backend(session.id.0);
        }
        Ok(Txn {
            stats,
            engine,
            branch: session.branch,
            branch_name,
            database: session.database_oid,
            session,
            id,
            generation,
            kind: opts.kind,
            isolation: opts.isolation,
            initial: opts.clone(),
            read_only,
            temp_writes: false,
            relation_locks_taken: 0,
            untracked_reads: false,
            deferrable: opts.deferrable,
            synchronous_commit,
            session_sync_change: None,
            state: TxnState::InProgress,
            snapshot: None,
            passing: false,
            pinned_snapshot: None,
            indexed_later: Default::default(),
            statements: 0,
            named_before_restart: None,
            catalog_written_in: None,
            parallel_ddl: false,
            database_ops: Vec::new(),
            detached_sequences: None,
            overlay: Overlay::new(),
            attempts: Default::default(),
            guarded: Vec::new(),
            snapshot_hidden: false,
            cursors: Default::default(),
            savepoints: Vec::new(),
            new_storage: Default::default(),
            features: 0,
            storage_changes: Vec::new(),
            dropped_temp: false,
            last_subxact: 0,
            held_keys: HashMap::new(),
            announced_keys: Default::default(),
            speculative: Vec::new(),
            speculative_count: 0,
            limits: WaitLimits::default(),
            wrote: false,
            xid: None,
            stable_latest_xid: std::sync::atomic::AtomicU64::new(0),
            xid_snapshot: None,
            versions: TxnVersions::default(),
            started_unix_us: now,
            exported_snapshots: 0,
            prepared_gid: None,
            finished: false,
            versions_finished: false,
        })
    }

    /// End this transaction and continue in a new one in place: `COMMIT` / `ROLLBACK` inside a
    /// procedure. `after_end` runs once the old transaction has ended (argument: it committed) and
    /// returns the new characteristics, or `None` to keep the old ones (`AND CHAIN`). The new
    /// transaction has its statement snapshot.
    pub fn end_and_restart(
        &mut self,
        commit: bool,
        after_end: &mut dyn FnMut(bool) -> Result<Option<TxnOptions>>,
    ) -> Result<()> {
        let chained = TxnOptions {
            kind: self.kind,
            isolation: self.isolation,
            read_only: self.read_only,
            deferrable: self.deferrable,
        };
        let mut next = Txn::prepare(Arc::clone(&self.engine), Arc::clone(&self.session), &chained)?;
        next.limits = self.limits;
        let old = std::mem::replace(self, next);
        let ended = if commit { old.commit().map(drop) } else { old.rollback() };
        self.start_running();
        let opts = after_end(commit && ended.is_ok());
        ended?;
        if let Some(opts) = opts? {
            self.initial = opts.clone();
            self.isolation = opts.isolation;
            self.read_only = opts.read_only || self.engine.is_read_only();
            self.deferrable = opts.deferrable;
        }
        self.begin_statement()
    }

    /// Forget a snapshot nothing has used; the next [`Txn::begin_statement`] takes another.
    pub fn release_snapshot(&mut self) {
        self.snapshot = None;
        self.publish_snapshot();
    }

    /// From now on nobody waits for this transaction's snapshot: what it does gives the same result
    /// whatever another session's index build leaves behind (PG `PROC_IN_SAFE_IC`).
    pub fn hide_snapshot(&mut self) {
        self.snapshot_hidden = true;
        self.publish_snapshot();
    }

    /// Wait for the transactions that hold a lock on one of `relids` which conflicts with `mode`, without
    /// keeping out new ones (PG `WaitForLockersMultiple`). This transaction gives up its snapshot, so
    /// that nobody waits for it meanwhile; the next [`Txn::begin_statement`] takes another.
    pub fn wait_for_lockers(&mut self, relids: &[RelId], mode: LockMode) -> Result<()> {
        self.release_snapshot();
        let mut holders = Vec::new();
        for &relid in relids {
            let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
            holders.extend(self.engine.locks().conflicting_transactions(self.session.id, &tag, mode)?);
        }
        for (session, txn) in holders {
            self.wait_for_transaction(session, txn)?;
        }
        Ok(())
    }

    /// [`Txn::wait_for_readers_as_of`]. Gives up this transaction's snapshot like [`Txn::wait_for_lockers`].
    pub fn wait_for_older_snapshots(&mut self, limit: CommitSeq) -> Result<()> {
        self.release_snapshot();
        self.wait_for_readers_as_of(limit)
    }

    /// Wait for the transactions of this database that read under a snapshot as old as `limit` (PG
    /// `WaitForOlderSnapshots`).
    pub fn wait_for_readers_as_of(&mut self, limit: CommitSeq) -> Result<()> {
        let readers: Vec<_> = self
            .engine
            .sessions()
            .on_branch(&self.branch, Some(self.session.id))
            .into_iter()
            .filter(|s| s.database_oid == self.database)
            .filter_map(|s| s.transaction_reading_as_of(limit).map(|txn| (s, txn)))
            .collect();
        for (session, txn) in readers {
            // It may have finished with the snapshot while the ones before it were waited for.
            if session.transaction_reading_as_of(limit) == Some(txn) {
                self.wait_for_transaction(session.id, txn)?;
            }
        }
        Ok(())
    }

    fn wait_for_transaction(&mut self, session: SessionId, txn: TxnId) -> Result<()> {
        let holder = self.engine.sessions().get(session).or_else(|| self.engine.prepared.session(session));
        let Some(holder) = holder else { return Ok(()) };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        self.engine.locks().wait_for_transaction(&self.session, scope, &holder, txn, &self.limits)
    }

    /// Store (`None`: delete) `key` at commit, if the keys of `unchanged` are committed then as this
    /// transaction's snapshot has them; otherwise leave it. No lock is taken, nothing waits, and this
    /// transaction does not read the write itself.
    pub fn write_if_unchanged(&mut self, key: &[u8], value: Option<&[u8]>, unchanged: &[&[u8]]) -> Result<()> {
        self.check_not_failed()?;
        self.check_writable("this command")?;
        if self.snapshot.is_none() || !self.savepoints.is_empty() {
            return Err(error::internal("a guarded write needs a snapshot and no savepoint"));
        }
        self.guarded.push(GuardedWrite {
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
            unchanged: unchanged.iter().map(|k| k.to_vec()).collect(), base: None });
        self.wrote = true;
        self.request_xid();
        Ok(())
    }

    /// The keys in `[lower, upper)` whose committed value in this transaction's snapshot is not the one
    /// `since` has.
    pub fn changed_keys(&self, since: &TxnSnapshot, lower: &[u8], upper: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
        let now = self.snapshot.as_ref().ok_or_else(|| error::internal("no snapshot: begin_statement was not called"))?;
        pgarbor_branches::changed_keys(&since.tree, &now.tree, lower, upper)
    }

    pub fn id(&self) -> TxnId {
        self.id
    }
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }
    pub fn session(&self) -> &Arc<SessionShared> {
        &self.session
    }
    pub fn branch(&self) -> BranchId {
        self.branch
    }
    pub fn branch_name(&self) -> &str {
        &self.branch_name
    }
    /// Add the data tree of database `oid` when this transaction commits.
    // CONTRACT
    pub fn create_database(&mut self, oid: Oid, source: DatabaseSource) -> Result<()> {
        self.prevent_in_subtransaction("CREATE DATABASE")?;
        if let DatabaseSource::Copy(template) = source {
            // Closed until this transaction ends, so that the copy holds no later write.
            let name = self.close_database(template).first().map(|s| s.database_name.clone());
            let (sessions, prepared) = self.wait_for_database_users(template)?;
            if sessions + prepared > 0 {
                self.reopen_database(template);
                let message = match name {
                    Some(name) => format!("source database \"{name}\" is being accessed by other users"),
                    None => "source database is being accessed by other users".to_string(),
                };
                return Err(database_in_use(message, sessions, prepared));
            }
        }
        self.database_ops.push(DatabaseOp::Create { oid, source });
        Ok(())
    }

    /// Remove the data tree of database `oid` when this transaction commits. `force` terminates
    /// the other sessions connected to it.
    // CONTRACT
    pub fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()> {
        self.prevent_in_subtransaction("DROP DATABASE")?;
        // Closed before looking, so that nobody connects between this check and the commit.
        let others = self.close_database(oid);
        if force {
            // PG `TerminateOtherDBBackends`: nothing can end a prepared transaction.
            let prepared = self.prepared_in_database(oid);
            if prepared > 0 {
                self.reopen_database(oid);
                let message = format!("database \"{name}\" is being used by prepared transactions");
                return Err(database_in_use(message, 0, prepared));
            }
            self.engine.terminate_sessions(&others);
        }
        let (sessions, prepared) = self.wait_for_database_users(oid)?;
        if sessions + prepared > 0 {
            self.reopen_database(oid);
            let message = format!("database \"{name}\" is being accessed by other users");
            return Err(database_in_use(message, sessions, prepared));
        }
        self.database_ops.push(DatabaseOp::Drop { oid });
        Ok(())
    }

    /// Prepared transactions that have still to commit into database `oid`.
    fn prepared_in_database(&self, oid: Oid) -> usize {
        let here = |p: &crate::twophase::PreparedInfo| p.branch == self.branch && p.database == oid;
        self.engine.prepared_transactions().iter().filter(|p| here(p)).count()
    }

    /// PG `CountOtherDBBackends`: wait for the other sessions and prepared transactions of the closed database
    /// `oid` to end, stopping autovacuum workers. Returns how many of each are still there after the wait.
    fn wait_for_database_users(&self, oid: Oid) -> Result<(usize, usize)> {
        let started = std::time::Instant::now();
        loop {
            self.check_interrupts()?;
            let mut others = self.engine.sessions().on_branch(&self.branch, Some(self.session.id));
            // A terminated session outside a transaction can do nothing more, though an embedded one stays
            // listed until its owner drops it. Workers are waited for.
            others.retain(|s| {
                s.database_oid == oid && (s.autovacuum || !s.interrupts.is_terminating() || s.current_txn().is_some())
            });
            let prepared = self.prepared_in_database(oid);
            let wait = self.engine.database_users_wait();
            if others.is_empty() && prepared == 0 || started.elapsed() >= wait {
                return Ok((others.len(), prepared));
            }
            let workers: Vec<_> = others.into_iter().filter(|s| s.autovacuum).collect();
            self.engine.terminate_sessions(&workers);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// 55006 when another session stays connected to database `oid`, called `name`. The database admits no
    /// new session until this transaction ends.
    pub fn require_unused_database(&self, oid: Oid, name: &str) -> Result<()> {
        self.close_database(oid);
        let (sessions, prepared) = self.wait_for_database_users(oid)?;
        if sessions + prepared == 0 {
            return Ok(());
        }
        self.reopen_database(oid);
        Err(database_in_use(format!("database \"{name}\" is being accessed by other users"), sessions, prepared))
    }

    /// The latest committed tree of another database of the branch, `None` for one without a tree (a
    /// compiled-in template).
    pub fn committed_database(&self, oid: Oid) -> Result<Option<TreeSnapshot>> {
        let head = self.engine.branch_head(&self.branch, self.database)?;
        head.record.database_root(oid).map(|root| head.snapshot.tree(root)).transpose()
    }

    /// Authenticated roles of the other sessions connected to database `oid` (who a forced drop would terminate).
    /// Closes the database to new sessions until this transaction ends, so the list stays complete.
    // CONTRACT
    pub fn other_database_session_roles(&self, oid: Oid) -> Vec<Oid> {
        self.close_database(oid).iter().map(|s| s.authenticated_role).collect()
    }

    /// The queued database operations are not undone by `ROLLBACK TO`, so none is taken inside a
    /// savepoint (xact.c PreventInTransactionBlock).
    fn prevent_in_subtransaction(&self, command: &str) -> Result<()> {
        if self.savepoints.is_empty() {
            return Ok(());
        }
        Err(error::cannot_run_in_subtransaction(command))
    }

    fn close_database(&self, oid: Oid) -> Vec<Arc<SessionShared>> {
        self.engine.sessions().close_database(self.id, self.branch, oid, self.session.id)
    }

    /// Undo one `close_database`: a failed operation gives up only the gate it took itself, so those
    /// of the operations already queued stay closed.
    fn reopen_database(&self, oid: Oid) {
        self.engine.sessions().reopen_one(self.id, self.branch, oid);
    }

    /// The cumulative statistics as this transaction counts and sees them.
    pub fn stats(&self) -> &pgarbor_common::relstats::TxnStats {
        &self.stats
    }

    /// Borrowed range visitor over this transaction's snapshot merged with its overlay.
    pub fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let snap = self.snapshot.as_ref().ok_or_else(|| error::internal("no snapshot: begin_statement was not called"))?;
        if !self.untracked_reads {
            self.engine().ssi().on_read(self, lower, upper)?;
        }
        visit_snapshot_with_overlay(snap, &self.overlay, lower, upper, f)
    }

    /// Borrowed range visitor as of `view` (or current txn view when `None`), stopping after at
    /// most `limit` pairs.
    pub fn visit_range_in(
        &self,
        view: Option<&crate::overlay::ReadView>,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        limit: usize,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        if limit == 0 || bounds_are_empty(lower, upper) {
            return Ok(());
        }
        let snap = match view {
            Some(view) => view.base.as_deref().or(self.snapshot.as_ref()),
            None => self.snapshot.as_ref(),
        }
        .ok_or_else(|| error::internal("no snapshot: begin_statement was not called"))?;
        if !self.untracked_reads {
            self.engine().ssi().on_read(self, lower, upper)?;
        }
        let overlay_clean = match view {
            None => self.overlay.is_empty(),
            Some(_) => self.overlay.writes == 0,
        };
        if overlay_clean {
            if limit == usize::MAX {
                return snap.base_visit_range(lower, upper, f);
            }
            let mut rem = limit;
            return snap.base_visit_range(lower, upper, &mut |k, v| {
                if !f(k, v)? {
                    return Ok(false);
                }
                rem -= 1;
                Ok(rem > 0)
            });
        }
        if view.is_none() {
            if limit == usize::MAX {
                return visit_snapshot_with_overlay(snap, &self.overlay, lower, upper, f);
            }
            let mut rem = limit;
            return visit_snapshot_with_overlay(snap, &self.overlay, lower, upper, &mut |k, v| {
                if !f(k, v)? {
                    return Ok(false);
                }
                rem -= 1;
                Ok(rem > 0)
            });
        }
        if let Some(view) = view {
            let base = snap.base_scan(lower, upper)?;
            for (k, v) in self.overlay.view_scan(view, base, lower, upper, limit)? {
                if !f(&k, &v)? {
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn database(&self) -> Oid {
        self.database
    }
    pub fn kind(&self) -> TxnKind {
        self.kind
    }
    pub fn isolation(&self) -> IsolationLevel {
        self.isolation
    }
    /// The characteristics the transaction started with, before any `SET TRANSACTION`.
    pub fn initial_options(&self) -> TxnOptions {
        self.initial.clone()
    }
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }
    pub fn is_deferrable(&self) -> bool {
        self.deferrable
    }
    /// Effective `synchronous_commit` mode for this transaction.
    pub fn synchronous_commit(&self) -> crate::durability::SynchronousCommit { self.synchronous_commit }
    /// Set `synchronous_commit` for this transaction only (`SET LOCAL`).
    pub fn set_synchronous_commit(&mut self, mode: crate::durability::SynchronousCommit) { self.synchronous_commit = mode; }
    /// Set `synchronous_commit` for this transaction and promote it to the session on commit.
    pub fn set_session_synchronous_commit(&mut self, mode: crate::durability::SynchronousCommit) {
        self.synchronous_commit = mode;
        self.session_sync_change = Some(mode);
    }
    pub fn state(&self) -> TxnState { self.state }
    pub fn has_written(&self) -> bool { self.wrote }
    /// PG `GetTopTransactionIdIfAny()`: set once a write or an explicit xid request assigned one.
    pub fn xid(&self) -> Option<TxnId> { self.xid }
    /// PG `GetStableLatestTransactionId()`: cached once per transaction for `age(xid)`.
    pub fn stable_latest_xid(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let cur = self.stable_latest_xid.load(Relaxed);
        if cur != 0 { return cur; }
        let v = self.xid.map_or_else(|| self.engine.peek_next_txn_id(), |x| x.0);
        self.stable_latest_xid.compare_exchange(0, v, Relaxed, Relaxed).map(|_| v).unwrap_or_else(|p| p)
    }
    /// PG clog lookup for `txid_status`: whether the transaction `id` was rolled back.
    /// Whether a session or a prepared transaction is running under the id `id`.
    pub fn is_running_xid(&self, id: u64) -> bool {
        let mut found = false;
        self.engine.for_each_transaction_session(|s| {
            if !found && s.backend_xid().is_some_and(|x| x.0 == id) {
                found = true;
            }
        });
        found
    }
    pub fn was_rolled_back(&self, id: u64) -> bool {
        self.engine.aborted.contains(id)
    }
    /// Records the top-level id of a transaction that ends without a commit (PG `TransactionIdAbort`).
    fn record_rolled_back(&self) {
        if let Some(xid) = self.xid {
            self.engine.aborted.record(xid.0); self.engine.discard_logical_txn(xid.0);
        }
    }
    /// PG `GetTopTransactionId()`: assign the top-level transaction id now, without a write.
    pub fn request_xid(&mut self) -> TxnId {
        if let Some(xid) = self.xid {
            return xid;
        }
        let engine = &self.engine;
        let mut xid = TxnId(0);
        // Allocate under the activity lock: a snapshot that reads a `next` past this id then
        // waits for the lock and finds the id running.
        self.session.update_activity(|a| {
            xid = engine.next_txn_id();
            a.backend_xid = Some(xid);
        });
        self.xid = Some(xid);
        xid
    }
    /// Whether a snapshot has been taken (PG FirstSnapshotSet).
    pub fn has_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }
    pub fn snapshot(&self) -> Option<&TxnSnapshot> {
        self.snapshot.as_ref()
    }
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }
    /// Innermost savepoint's subxact id, or TOP.
    pub fn current_subxact(&self) -> SubXactId {
        self.savepoints.last().map(|s| s.subxact).unwrap_or(SubXactId::TOP)
    }
    pub fn limits(&self) -> WaitLimits {
        self.limits
    }
    /// Set by the session before each statement from `lock_timeout`, `deadlock_timeout`,
    /// `statement_timeout`.
    pub fn set_limits(&mut self, limits: WaitLimits) {
        self.limits = limits;
    }
    /// Mark the transaction failed (an error escaped a statement inside an explicit block). For an
    /// implicit transaction the caller rolls back instead.
    pub fn mark_failed(&mut self) {
        self.state = TxnState::Failed;
        // xact.c AbortTransaction releases every lock when the top-level transaction aborts, even
        // though the block stays open until ROLLBACK. With savepoints open only the failed
        // subtransaction's locks go (at ROLLBACK TO), so leave them alone.
        if self.savepoints.is_empty() {
            crate::ssi::finish_txn(self, false);
            self.finish_versions(None);
            self.stop_running();
            let _ = self.engine.locks().release_txn(self.session.id, self.id);
        }
    }
    /// Poll interrupts (cancel / terminate / statement_timeout) — executors call this in loops.
    pub fn check_interrupts(&self) -> Result<()> {
        self.session.interrupts.check()
    }
    /// 25P02 unless InProgress. Session layer calls this before every statement other than
    /// ROLLBACK / ROLLBACK TO / COMMIT.
    pub fn check_not_failed(&self) -> Result<()> {
        match self.state {
            TxnState::Failed => Err(error::in_failed_transaction()),
            _ => Ok(()),
        }
    }
    /// Allow (or stop allowing) key-value writes in a read-only transaction, for writes to a
    /// temporary relation. Returns the previous setting.
    pub fn set_temp_writes(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.temp_writes, on)
    }
    /// Read without counting as a reader (or count again), for a scan that looks at more than the query asks
    /// for: the caller reports what the query read (`TxnKv::note_read`). Returns the previous setting.
    pub fn set_untracked_reads(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.untracked_reads, on)
    }
    /// 25006 `cannot execute <command> in a read-only transaction` when read-only.
    pub fn check_writable(&self, command: &str) -> Result<()> {
        if self.read_only {
            return Err(error::read_only_transaction(command));
        }
        Ok(())
    }

    /// PG `pg_current_snapshot`: the transaction ids in flight when the data snapshot was taken.
    pub fn xid_snapshot(&self) -> XidSnapshot {
        self.xid_snapshot.clone().unwrap_or_else(|| self.current_xids(self.engine.container().snapshot().commit_seq()))
    }

    /// The head of the branch together with the ids in flight at it (PG `GetSnapshotData` takes both
    /// under `ProcArrayLock`). A commit that lands in between may have cleared its id already, so
    /// both are taken again. `between` is where the test commits.
    fn paired_snapshot(&self, between: &mut dyn FnMut()) -> Result<(TxnSnapshot, XidSnapshot)> {
        loop {
            let head = fresh_head(self)?;
            let commit_seq = head.snapshot.commit_seq();
            between();
            let xids = self.current_xids(commit_seq);
            if self.engine.container().snapshot().commit_seq() == commit_seq {
                return Ok((
                    TxnSnapshot { tree: head.tree, shared: head.shared, commit_seq, later: None, pin: head.pin },
                    xids,
                ));
            }
        }
    }

    /// PG `RecentXmin`: the oldest transaction id in flight now, this one's included, or the next one to be
    /// assigned. New storage holds no row of an older transaction.
    pub fn recent_xmin(&self) -> u64 {
        self.current_xids(self.engine.container().snapshot().commit_seq()).xmin
    }

    /// Rows that transactions with a lower id deleted are gone for every session (PG
    /// `GetOldestNonRemovableTransactionId`). A temporary table has no other readers, and its rows are gone with
    /// the end of the transaction that deleted them.
    pub fn removable_before(&self, temporary: bool) -> u64 {
        let own = self.xid.map_or_else(|| self.engine.peek_next_txn_id(), |x| x.0);
        if temporary {
            return own;
        }
        self.needed_by_others(own.min(self.xid_snapshot().xmin))
    }

    /// [`Txn::removable_before`] for VACUUM, whose own snapshot holds nothing back (PG `PROC_IN_VACUUM`):
    /// transactions of other databases, which that snapshot counts, cost no table its room.
    pub fn vacuum_removable_before(&self, temporary: bool) -> u64 {
        if temporary {
            return self.removable_before(true);
        }
        // Read first: an importer is listed before the exporter it copies is dropped.
        let exported = self.engine.exported.horizon().unwrap_or(u64::MAX);
        self.needed_by_others(self.engine.peek_next_txn_id().min(exported))
    }

    fn needed_by_others(&self, mut newest: u64) -> u64 {
        let own_id = self.session.id;
        let branch = self.branch;
        let db = self.database;
        self.engine.for_each_transaction_session(|s| {
            // As PG `ComputeXidHorizons` passes over vacuums (`PROC_IN_VACUUM`): a worker that waits for one
            // table's lock keeps no dead rows of another.
            if s.id != own_id && s.branch == branch && s.database_oid == db && !s.autovacuum
                && let Some(xid) = s.oldest_needed_xid()
            {
                newest = newest.min(xid);
            }
        });
        newest
    }

    /// The entries of `index` of rows that transactions with a lower id deleted are marked: a scan passes over
    /// them ([`Txn::mark_dead_entries`]).
    pub fn dead_entries_marked_before(&self, index: Oid) -> u64 {
        let marks = self.engine.dead_entry_marks.lock().unwrap_or_else(|e| e.into_inner());
        marks.get(&(self.branch, self.database, index)).copied().unwrap_or(0)
    }

    /// A scan has seen every entry of `index` and marks those of rows that transactions before `xid` deleted
    /// (PG `_bt_killitems`). A mark is a hint: it takes effect at once, for every session, and is not stored.
    /// Returns whether that is later than the mark before it.
    pub fn mark_dead_entries(&self, index: Oid, xid: u64) -> bool {
        const LIMIT: usize = 1 << 16;
        let mut marks = self.engine.dead_entry_marks.lock().unwrap_or_else(|e| e.into_inner());
        if marks.len() >= LIMIT {
            marks.clear();
        }
        let mark = marks.entry((self.branch, self.database, index)).or_insert(0);
        let later = xid > *mark;
        *mark = xid.max(*mark);
        later
    }

    /// Read and change the pending list of GIN index `index`. It takes effect at once, for every session.
    pub fn pending_list<R>(&self, index: Oid, change: impl FnOnce(&mut crate::PendingList) -> R) -> R {
        let mut lists = self.engine.pending_lists.lock().unwrap_or_else(|e| e.into_inner());
        change(lists.entry((self.branch, self.database, index)).or_default())
    }

    /// The ids in flight for a reader of the data as of `seen`.
    fn current_xids(&self, seen: CommitSeq) -> XidSnapshot {
        let next = self.engine.peek_next_txn_id();
        let own_id = self.session.id;
        let mut others = Vec::new();
        self.engine.for_each_transaction_session(|s| {
            if s.id == own_id {
                return;
            }
            let (backend_xid, xid_commit_seq) = s.xid_state();
            // A commit publishes its head before it clears the id.
            let finished = xid_commit_seq.is_some_and(|seq| seq <= seen);
            if let Some(x) = backend_xid
                && !finished
                && x.0 < next
            {
                others.push(x.0);
            }
        });
        XidSnapshot::new(self.xid.map(|x| x.0), others, next)
    }

    /// Start of a statement that needs a snapshot: `check_not_failed`; RC/RU or no snapshot yet →
    /// fresh `engine.branch_head(..)` + generation guard → `snapshot = Some(TxnSnapshot{..})`;
    /// `statements += 1`. (Utility statements that need no snapshot — SET, SAVEPOINT, SHOW... —
    /// must not call this, so `SET TRANSACTION` stays legal after them.)
    pub fn begin_statement(&mut self) -> Result<()> {
        self.check_not_failed()?;
        self.end_passing_statement();
        if self.isolation.uses_statement_snapshot() || self.snapshot.is_none() {
            let mut xids = None;
            let mut take = || {
                let (snapshot, in_flight) = self.paired_snapshot(&mut || {})?;
                xids = Some(in_flight);
                Ok(snapshot)
            };
            // A statement's snapshot counts too: the statement may export it, and whoever imports it has to
            // know what changed since it was taken.
            self.engine.storage_changes.add_reader(self.id, CommitSeq(0));
            let snapshot = if self.isolation == IsolationLevel::Serializable {
                self.engine.ssi().begin(self, &mut take)?
            } else {
                take()?
            };
            self.engine.storage_changes.add_reader(self.id, snapshot.commit_seq);
            self.snapshot = Some(snapshot);
            self.xid_snapshot = xids;
            self.publish_snapshot();
        } else {
            self.renew_catalog()?;
        }
        self.versions.end_command()?;
        self.statements += 1;
        Ok(())
    }

    /// Read the catalog as of now beside the transaction's snapshot ([`crate::later`]).
    fn renew_catalog(&mut self) -> Result<()> {
        let head = match fresh_head(self) {
            // The snapshot can still be read, only writing to such a branch is an error.
            Err(e) if e == error::branch_changed_under_transaction(&self.branch_name) => return Ok(()),
            head => head?,
        };
        let seq = head.snapshot.commit_seq();
        // Rows this transaction emptied or rewrote are its own: whatever its snapshot had of them is gone.
        let own: std::collections::BTreeMap<_, _> = (self.storage_changes.iter())
            .filter(|(_, _, change)| *change == crate::later::StorageChange::Emptied)
            .map(|(_, relid, change)| (*relid, change.clone()))
            .collect();
        let Some(snapshot) = self.snapshot.as_mut() else { return Ok(()) };
        if seq == snapshot.commit_seq {
            return Ok(());
        }
        // A commit shows its head before it records what it did to storage, so the same head can have more to tell.
        let changed = self.engine.storage_changes.since(self.branch, self.database, snapshot.commit_seq);
        if snapshot.later.as_ref().is_some_and(|l| l.commit_seq() == seq && *l.changed() == changed && *l.own() == own) {
            return Ok(());
        }
        snapshot.later = Some(Arc::new(LaterCatalog::new(head.tree, head.shared, seq, changed, own)));
        Ok(())
    }

    /// The transaction's snapshot with the catalog as of that snapshot too, if a statement may see a newer
    /// one: catalog tables read as tables show that.
    pub fn snapshot_with_catalog(&self) -> Option<TxnSnapshot> {
        let snapshot = self.snapshot.as_ref().filter(|s| s.later.is_some())?;
        Some(TxnSnapshot { later: None, ..snapshot.clone() })
    }

    /// `view` ([`Txn::snapshot_with_catalog`]) with what this transaction has written itself.
    pub fn with_own_writes<'a>(&'a self, view: &'a TxnSnapshot) -> OwnView<'a> {
        OwnView { view, overlay: &self.overlay }
    }

    /// Keep what `name` meant to a statement that is about to start again, or take it back.
    pub fn set_named_before_restart(&mut self, named: Option<(String, u32)>) {
        self.named_before_restart = named;
    }

    pub fn take_named_before_restart(&mut self) -> Option<(String, u32)> {
        self.named_before_restart.take()
    }

    /// Whether rows or COPY data of the running statement have reached the client. It cannot be run again
    /// then: it keeps the locks it gets and goes on, as PostgreSQL does.
    pub fn output_left(&self) -> bool {
        self.attempts.output_left
    }

    /// Returns what it was, to restore around a statement that can be run again by itself.
    pub fn set_output_left(&mut self, left: bool) -> bool {
        std::mem::replace(&mut self.attempts.output_left, left)
    }

    /// Whether the running statement has written catalog rows: then it goes on although another transaction
    /// committed a catalog version, where a statement that has written none starts again or fails.
    pub fn catalog_written_this_statement(&self) -> bool {
        self.catalog_written_in == Some(self.statements)
    }

    /// Record a catalog row written by the running statement (see [`Txn::catalog_written_this_statement`]).
    pub fn note_catalog_write(&mut self) {
        self.catalog_written_in = Some(self.statements);
    }

    /// Whether catalog writes share the catalog lock with other transactions.
    pub fn parallel_ddl(&self) -> bool {
        self.parallel_ddl
    }

    /// Returns the previous setting.
    pub fn set_parallel_ddl(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.parallel_ddl, on)
    }

    /// The value of `key` under this transaction's writes, as its snapshot has it.
    pub fn committed_value(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.snapshot.as_ref() {
            Some(snapshot) => snapshot.base_get(key),
            None => Ok(None),
        }
    }

    /// Whether this transaction has written `key`.
    pub fn has_written_key(&self, key: &[u8]) -> bool {
        self.overlay.get(key).is_some()
    }

    /// Whether what this statement knows of the catalog, by its version `keys`, and of truncated tables is
    /// still true. For transactions that keep their snapshot.
    /// Whether `relid` has the storage this statement's snapshot reads (no TRUNCATE or rewrite committed since).
    pub fn storage_matches_head(&self, relid: RelId) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else { return true };
        let changed = self.engine.storage_changes.since(self.branch, self.database, snapshot.commit_seq);
        match &snapshot.later {
            Some(later) => later.changed().get(&relid) == changed.get(&relid),
            None => !changed.contains_key(&relid),
        }
    }

    pub fn catalog_matches_head(&self, keys: &[&[u8]]) -> Result<bool> {
        let Some(snapshot) = self.snapshot.as_ref() else { return Ok(true) };
        let changed = self.engine.storage_changes.since(self.branch, self.database, snapshot.commit_seq);
        let same = match &snapshot.later {
            Some(later) => *later.changed() == changed,
            None => changed.is_empty(),
        };
        Ok(same && self.snapshot_matches_head(Some(keys))?)
    }

    /// Start of a statement that needs no transaction snapshot (PG `LOCK TABLE`): it reads what is committed
    /// now, whatever the isolation level. [`Txn::end_passing_statement`] ends it. A transaction that has
    /// its snapshot already goes on with it.
    pub fn begin_passing_statement(&mut self) -> Result<()> {
        if self.snapshot.is_some() && !self.passing {
            return self.begin_statement();
        }
        self.check_not_failed()?;
        let head = fresh_head(self)?;
        self.snapshot = Some(TxnSnapshot {
            tree: head.tree,
            shared: head.shared,
            commit_seq: head.snapshot.commit_seq(),
            later: None,
            pin: head.pin,
        });
        self.passing = true;
        self.versions.end_command()?;
        self.statements += 1;
        Ok(())
    }

    /// The statement [`Txn::begin_passing_statement`] started is over: the transaction has no snapshot
    /// again, so the next statement takes it and `SET TRANSACTION` stays allowed.
    pub fn end_passing_statement(&mut self) {
        if std::mem::take(&mut self.passing) {
            self.snapshot = None;
        }
    }

    /// Keep the current data snapshot across restarts of this statement. PostgreSQL takes a utility
    /// statement's snapshot before the statement locks anything, so a lock wait must not move it.
    /// The first pin wins until [`Txn::unpin_snapshot`].
    pub fn pin_snapshot(&mut self) {
        if self.pinned_snapshot.is_none() {
            self.pinned_snapshot = self.snapshot.clone();
        }
    }

    /// Swap the pinned and the current data snapshot (call again to swap back). False without both.
    pub fn exchange_pinned_snapshot(&mut self) -> bool {
        match (self.snapshot.as_mut(), self.pinned_snapshot.as_mut()) {
            (Some(current), Some(pinned)) => {
                std::mem::swap(current, pinned);
                true
            }
            _ => false,
        }
    }

    pub fn unpin_snapshot(&mut self) {
        self.pinned_snapshot = None;
    }

    /// `SET TRANSACTION ISOLATION LEVEL` (variable.c check_transaction_isolation): same level → Ok;
    /// inside a savepoint → `error::isolation_in_subtransaction`; snapshot already taken →
    /// `error::isolation_after_query`; else set.
    pub fn set_isolation(&mut self, level: IsolationLevel) -> Result<()> {
        if level == self.isolation {
            return Ok(());
        }
        // variable.c checks FirstSnapshotSet before IsSubTransaction.
        if self.snapshot.is_some() {
            return Err(error::isolation_after_query());
        }
        if !self.savepoints.is_empty() {
            return Err(error::isolation_in_subtransaction());
        }
        self.isolation = level;
        Ok(())
    }

    /// `SET TRANSACTION READ ONLY|READ WRITE` (check_transaction_read_only): setting read-only is
    /// always allowed; read-write while currently read-only: inside a savepoint →
    /// `read_write_inside_read_only`, snapshot taken → `read_write_after_query`, read-only engine →
    /// 25006 `cannot set transaction read-write mode during recovery`-style: use
    /// `error::read_only_transaction("SET TRANSACTION READ WRITE")`; else set.
    pub fn set_read_only(&mut self, read_only: bool) -> Result<()> {
        if !read_only && self.read_only {
            if !self.savepoints.is_empty() {
                return Err(error::read_write_inside_read_only());
            }
            if self.snapshot.is_some() {
                return Err(error::read_write_after_query());
            }
            if self.engine.is_read_only() {
                return Err(error::read_only_transaction("SET TRANSACTION READ WRITE"));
            }
        }
        self.read_only = read_only;
        Ok(())
    }

    /// `SET TRANSACTION [NOT] DEFERRABLE` (check_transaction_deferrable): inside a savepoint →
    /// `deferrable_in_subtransaction`; snapshot taken → `deferrable_after_query`; else set
    /// (only matters for SERIALIZABLE READ ONLY, which waits for a safe snapshot; ssi.rs).
    pub fn set_deferrable(&mut self, deferrable: bool) -> Result<()> {
        if !self.savepoints.is_empty() {
            return Err(error::deferrable_in_subtransaction());
        }
        if self.snapshot.is_some() {
            return Err(error::deferrable_after_query());
        }
        self.deferrable = deferrable;
        Ok(())
    }

    /// After locking a relation, check that the statement can still use its
    /// snapshot. A rewrite needs a fresh scan. A writer only needs a current
    /// catalog binding, even when unrelated data changed on this branch: with `keys`, only a
    /// committed change of one of them counts.
    pub fn snapshot_matches_head(&self, keys: Option<&[&[u8]]>) -> Result<bool> {
        let Some(snapshot) = self.snapshot.as_ref() else { return Ok(true) };
        let cur_snap = self.engine.container().snapshot();
        if cur_snap.commit_seq() == snapshot.commit_seq {
            return Ok(true);
        }
        let head = fresh_head_on(self, cur_snap)?;
        if head.snapshot.commit_seq() == snapshot.commit_seq {
            return Ok(true);
        }
        let Some(keys) = keys else { return Ok(false) };
        for key in keys {
            if base_get(&head.tree, head.shared.as_ref(), key)? != snapshot.base_get(key)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the snapshot may move to a later commit within the current statement. In a REPEATABLE
    /// READ transaction only its first statement has shown nobody the snapshot yet.
    pub fn may_renew_snapshot(&self) -> bool {
        self.isolation.uses_statement_snapshot() || (self.isolation == IsolationLevel::RepeatableRead && self.statements <= 1)
    }

    /// Move the snapshot of a statement that locked a table before reading it to the latest commit, so
    /// that it sees the rows committed while it waited. The caller has checked that its catalog did
    /// not change, and [`Txn::may_renew_snapshot`].
    pub fn renew_statement_snapshot(&mut self) -> Result<()> {
        if self.snapshot.is_none() {
            return Ok(());
        }
        let (snapshot, xids) = self.paired_snapshot(&mut || {})?;
        self.snapshot = Some(snapshot);
        self.xid_snapshot = Some(xids);
        Ok(())
    }

    /// Start of a statement run by a routine that is not read-only: under READ COMMITTED it reads what is
    /// committed now (PG `_SPI_execute_plan` takes a snapshot for each). Returns the snapshot of the calling
    /// statement for [`Txn::pop_statement_snapshot`], `None` when that one is still the latest.
    pub fn push_statement_snapshot(&mut self) -> Result<Option<OuterSnapshot>> {
        self.check_not_failed()?;
        if !self.isolation.uses_statement_snapshot() || self.snapshot.is_none() {
            return Ok(None);
        }
        let head = fresh_head(self)?;
        let seq = head.snapshot.commit_seq();
        if self.snapshot.as_ref().is_some_and(|s| s.commit_seq == seq) {
            return Ok(None);
        }
        // What the session publishes stays the calling statement's snapshot, which is the older one.
        let (latest, xids) = self.paired_snapshot(&mut || {})?;
        let outer = self.snapshot.replace(latest);
        let outer_xids = self.xid_snapshot.replace(xids);
        Ok(outer.map(|snapshot| OuterSnapshot { txn: self.id, snapshot, xids: outer_xids }))
    }

    /// The statement [`Txn::push_statement_snapshot`] started is over. Nothing goes back once the routine has
    /// ended the transaction the snapshot belonged to.
    ///
    /// A transaction that has written one of the catalog's version `catalog_keys` goes on reading the catalog as
    /// of now: its changes were made to that one. Beside the older catalog of `outer` they would pass for the
    /// whole catalog of their version, without what others had committed in between.
    pub fn pop_statement_snapshot(&mut self, outer: OuterSnapshot, catalog_keys: &[&[u8]]) -> Result<()> {
        if outer.txn != self.id || self.snapshot.is_none() {
            return Ok(());
        }
        self.snapshot = Some(outer.snapshot);
        self.xid_snapshot = outer.xids;
        if catalog_keys.iter().any(|key| self.has_written_key(key)) {
            self.renew_catalog()?;
        }
        Ok(())
    }

    /// How many writes this transaction has made so far, rolled-back ones included.
    pub fn writes_so_far(&self) -> u64 {
        self.overlay.writes
    }

    /// Whether the rows of `relid` in this transaction's snapshot are those of the latest commit.
    pub fn relation_matches_head(&self, relid: RelId) -> Result<bool> {
        let Some(snapshot) = self.snapshot.as_ref() else { return Ok(true) };
        let head = fresh_head(self)?;
        if head.snapshot.commit_seq() == snapshot.commit_seq {
            return Ok(true);
        }
        let lower = relid.to_be_bytes();
        let next = relid.checked_add(1).map(RelId::to_be_bytes);
        let upper = || next.as_ref().map_or(Bound::Unbounded, |next| Bound::Excluded(&next[..]));
        let mut old = snapshot.tree.scan(Bound::Included(&lower[..]), upper())?;
        let mut new = head.tree.scan(Bound::Included(&lower[..]), upper())?;
        loop {
            match (old.next().transpose()?, new.next().transpose()?) {
                (None, None) => return Ok(true),
                (a, b) if a == b => {}
                _ => return Ok(false),
            }
        }
    }

    /// Point reads and scans at the latest committed data (still merged with this transaction's
    /// writes) until [`Txn::end_latest_read`] gets the returned snapshot back. For referential
    /// integrity queries, which must see rows committed after the statement or transaction
    /// snapshot. No row locks or writes may happen in between.
    pub fn begin_latest_read(&mut self) -> Result<Option<TxnSnapshot>> {
        if self.snapshot.is_none() {
            return Ok(None);
        }
        let head = fresh_head(self)?;
        let latest = TxnSnapshot {
            tree: head.tree,
            shared: head.shared,
            commit_seq: head.snapshot.commit_seq(),
            later: None,
            pin: head.pin,
        };
        Ok(self.snapshot.replace(latest))
    }

    /// Restore the snapshot [`Txn::begin_latest_read`] replaced.
    pub fn end_latest_read(&mut self, prior: TxnSnapshot) {
        self.snapshot = Some(prior);
    }

    /// Whether `key` was written for this transaction's reads alone.
    pub fn is_private(&self, key: &[u8]) -> bool {
        self.overlay.is_private(key)
    }

    /// Up to `limit` pairs of the latest committed data merged with this transaction's writes,
    /// whatever the statement snapshot is.
    pub fn scan_latest(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let head = fresh_head(self)?;
        let base = base_scan(&head.tree, head.shared.as_ref(), lower, upper)?;
        crate::overlay::merge_scan(base, &self.overlay, lower, upper)?.take(limit).collect()
    }

    /// Lock a data-tree key (module docs).
    pub fn lock_key(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LockOutcome> {
        let already_held = self.held_keys.get(key).is_some_and(|h| strength(h.mode) >= strength(mode));
        if !already_held {
            let subxact = self.current_subxact();
            let tag = self.key_tag(key);
            let scope = LockScope::Transaction { txn: self.id, subxact };
            let res = self.engine.locks().acquire(&self.session, scope, &tag, mode, policy, &self.limits)?;
            if res == AcquireResult::NotAvailable {
                return Ok(LockOutcome::NotAvailable);
            }
            let new = self.held_keys.insert(key.to_vec(), HeldKey { mode, subxact }).is_none();
            if let Some(spec) = self.speculative.last_mut().filter(|_| new) {
                spec.keys.push(key.to_vec());
                let token = spec.token.clone();
                self.engine.speculative.key_taken(tag, self.id, token);
            }
        }
        let snap_seq = match self.snapshot.as_ref() {
            Some(snap) => snap.commit_seq,
            None => return Ok(LockOutcome::Unchanged),
        };
        // Read the head AFTER the grant so a just-committed holder's change is visible.
        let cur_snap = self.engine.container().snapshot();
        if cur_snap.commit_seq() == snap_seq {
            return Ok(LockOutcome::Unchanged);
        }
        let head = fresh_head_on(self, cur_snap)?;
        let Some(snap) = self.snapshot.as_ref() else {
            return Ok(LockOutcome::Unchanged);
        };
        if head.snapshot.commit_seq() == snap.commit_seq {
            return Ok(LockOutcome::Unchanged);
        }
        let latest = base_get(&head.tree, head.shared.as_ref(), key)?;
        let mine = snap.base_get(key)?;
        if latest == mine {
            Ok(LockOutcome::Unchanged)
        } else {
            Ok(LockOutcome::Changed(latest))
        }
    }

    /// Whether this transaction already holds a lock on `key`.
    pub fn holds_key(&self, key: &[u8]) -> bool {
        self.held_keys.contains_key(key)
    }

    /// Give up the lock on `key` before the end of the transaction. Only for locks that protect
    /// nothing this transaction has read or written yet.
    pub fn release_key(&mut self, key: &[u8]) -> Result<()> {
        let Some(held) = self.held_keys.remove(key) else { return Ok(()) };
        let scope = LockScope::Transaction { txn: self.id, subxact: held.subxact };
        self.engine.locks().release_one(self.session.id, scope, &self.key_tag(key), held.mode)?;
        Ok(())
    }

    /// Wait until no other transaction holds a write lock on `key`, keeping no lock on it. False when
    /// `policy` does not block and a writer holds it.
    pub fn wait_for_key(&mut self, key: &[u8], policy: WaitPolicy) -> Result<bool> {
        if self.holds_key(key) {
            return Ok(true);
        }
        let tag = self.key_tag(key);
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        let locks = self.engine.locks();
        if locks.acquire(&self.session, scope, &tag, LockMode::ForShare, policy, &self.limits)? == AcquireResult::NotAvailable {
            return Ok(false);
        }
        locks.release_one(self.session.id, scope, &tag, LockMode::ForShare)?;
        Ok(true)
    }

    /// Before an in-place update of the catalog row stored under `key` (PG `heap_inplace_lock`): wait
    /// for a transaction that is updating or locking that row, so that its version is the one
    /// updated. An autovacuum worker does not wait; false tells it to leave the row alone.
    pub fn wait_for_inplace_update(&mut self, key: &[u8]) -> Result<bool> {
        let policy = if self.session.autovacuum { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
        self.wait_for_key(key, policy)
    }

    /// Show `value` to other transactions under `key` as this one's uncommitted `item`, until the
    /// transaction ends or the current subtransaction is rolled back.
    pub fn announce(&mut self, key: &[u8], item: u64, value: Vec<u8>) {
        let tag = self.key_tag(key);
        self.announced_keys.insert(tag.clone());
        self.engine.announcements.add(tag, self.id, self.current_subxact(), item, value);
    }

    /// What other unfinished transactions [announced](Txn::announce) under `key`, as `(item, value)`.
    pub fn announced_by_others(&self, key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        self.engine.announcements.others(&self.key_tag(key), self.id)
    }

    /// Withdraw the announcements of subtransaction `from` and later ones.
    pub(crate) fn forget_announced(&self, from: SubXactId) {
        for tag in &self.announced_keys {
            self.engine.announcements.forget(tag, self.id, from);
        }
    }

    pub(crate) fn key_tag(&self, key: &[u8]) -> LockTag {
        // A shared row is one object for every database: lock it under one tag.
        let database = if shared_keys::is_shared_key(key) { shared_keys::SHARED_DATABASE_OID } else { self.database };
        LockTag::Key { branch: self.branch, database, key: key.to_vec() }
    }

    /// Lock for UPDATE/DELETE with isolation-dependent conflict handling (module docs).
    pub fn lock_key_for_write(&mut self, key: &[u8]) -> Result<LockOutcome> {
        let outcome = self.lock_key(key, LockMode::ForUpdate, WaitPolicy::Block)?;
        if !self.isolation.uses_statement_snapshot()
            && let LockOutcome::Changed(latest) = &outcome {
                return Err(if latest.is_some() {
                    error::serialization_concurrent_update()
                } else {
                    error::serialization_concurrent_delete()
                });
            }
        Ok(outcome)
    }

    /// Table-level lock (DML takes RowExclusive/AccessShare, DDL AccessExclusive, LOCK TABLE any):
    /// `LockTag::Relation{branch, database, relid}` with scope Transaction{id, current_subxact}.
    pub fn lock_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<AcquireResult> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        let granted = self.engine.locks().acquire(&self.session, scope, &tag, mode, policy, &self.limits)?;
        self.relation_locks_taken += u64::from(granted == AcquireResult::Acquired { newly: true });
        Ok(granted)
    }

    /// How many table locks the transaction has newly taken. PostgreSQL reads what other sessions did to
    /// definitions when it takes one.
    pub fn relation_locks_taken(&self) -> u64 {
        self.relation_locks_taken
    }

    /// Give back one `lock_relation` grant taken in the current subtransaction, for a momentary
    /// lock. Locks the transaction already held stay: each acquisition is counted.
    pub fn unlock_relation(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        self.engine.locks().release_one(self.session.id, scope, &tag, mode)?;
        Ok(())
    }

    /// `lock_relation` owned by the session, so it outlives commits (PG `LockRelationIdForSession`).
    /// The caller gives it back with `unlock_relation_session`, on failure too.
    pub fn lock_relation_session(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<AcquireResult> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        self.engine.locks().acquire(&self.session, LockScope::Session, &tag, mode, policy, &self.limits)
    }

    pub fn unlock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
        self.engine.locks().release_one(self.session.id, LockScope::Session, &tag, mode)?;
        Ok(())
    }

    /// Clear unused session CACHE entries for any sequence modified in this transaction (so an
    /// aborted `ALTER SEQUENCE ... RESTART` cannot leave its uncommitted cached values behind).
    fn clear_modified_sequence_cache(&self) {
        let relids = crate::commit::sequence_relids(self.overlay.as_map().keys());
        if relids.is_empty() {
            return;
        }
        let mut seqs = self.session.sequences.lock().unwrap_or_else(|e| e.into_inner());
        for relid in relids {
            let skey = (self.database, relid);
            seqs.cached.remove(&skey);
            seqs.cached_at.remove(&skey);
        }
    }

    /// ROLLBACK (also of a Failed txn, and the implicit rollback of a failed implicit txn):
    /// `release_all()`, mark finished, session activity `xact_start_us = None`, `txn = None`,
    /// `backend_xid = None`. Sequence state is not touched (non-transactional), except clearing
    /// cached values populated from sequences modified inside this aborted transaction.
    pub fn rollback(mut self) -> Result<()> {
        crate::ssi::finish_txn(&self, false);
        self.record_rolled_back();
        self.clear_modified_sequence_cache();
        let res = self.release_all();
        self.clear_activity();
        res
    }

    /// This transaction keeps no dead row from VACUUM any more (PG `ProcArrayEndTransaction`). That comes
    /// before its counts are told: the autovacuum they call for would still find it running.
    pub(crate) fn stop_needing_rows(&self) {
        self.stop_running();
        self.session.update_activity(|a| a.backend_xid = None);
        self.engine.logical_slots().notify_writer_finished();
    }

    /// Discard the overlay and release all transaction-scope locks (`locks.release_txn`).
    /// Idempotent; sets `finished = true`. Used by rollback, commit (after durability) and Drop.
    pub fn release_all(&mut self) -> Result<()> {
        if !self.versions_finished {
            self.finish_versions(None);
        }
        self.overlay.clear();
        self.guarded.clear();
        self.savepoints.clear();
        for spec in std::mem::take(&mut self.speculative) {
            for key in &spec.keys {
                let tag = self.key_tag(key);
                self.engine.speculative.forget_key(&tag, self.id);
            }
        }
        self.held_keys.clear();
        // Before the locks go: a waiter must not see the announcements of an ended transaction.
        self.forget_announced(SubXactId::TOP);
        self.announced_keys.clear();
        self.stop_needing_rows();
        // A commit has flushed its counts already: these are those of a transaction that did not commit.
        self.stats.finish(false);
        // In this order: an importer that still finds the snapshot registers while the changes are kept.
        self.engine.exported.forget(self.id);
        self.engine.storage_changes.remove_reader(self.id);
        let res = self.engine.locks().release_txn(self.session.id, self.id);
        self.engine.sessions().reopen(self.id);
        self.finished = true;
        res
    }
}

/// Fresh branch head with the generation guard (module docs).
fn fresh_head(txn: &Txn) -> Result<crate::engine::BranchHead> {
    let head = txn.engine.branch_head(&txn.branch, txn.database)?;
    if !head.record.is_active() || head.record.generation != txn.generation {
        return Err(error::branch_changed_under_transaction(&txn.branch_name));
    }
    Ok(head)
}

fn fresh_head_on(txn: &Txn, snapshot: pgarbor_storage::Snapshot) -> Result<crate::engine::BranchHead> {
    let head = txn.engine.branch_head_on(snapshot, &txn.branch, txn.database)?;
    if !head.record.is_active() || head.record.generation != txn.generation {
        return Err(error::branch_changed_under_transaction(&txn.branch_name));
    }
    Ok(head)
}

/// Row-lock strength order: ForKeyShare < ForShare < ForNoKeyUpdate < ForUpdate. Table-level modes
/// never reach a key lock (the manager rejects them); they rank 0.
pub(crate) fn strength(mode: LockMode) -> u8 {
    match mode {
        LockMode::ForKeyShare => 1,
        LockMode::ForShare => 2,
        LockMode::ForNoKeyUpdate => 3,
        LockMode::ForUpdate => 4,
        _ => 0,
    }
}

fn now_unix_us() -> u64 {
    pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

impl Drop for Txn {
    /// A transaction dropped without commit/rollback is rolled back (connection loss, panic
    /// unwinding in the caller). Errors are ignored.
    fn drop(&mut self) {
        // One that `COMMIT PREPARED` rebuilt and could not use leaves its locks to the prepared one.
        if !self.finished && self.prepared_gid.is_none() {
            crate::ssi::finish_txn(&*self, false);
            self.record_rolled_back();
            self.clear_modified_sequence_cache();
            let _ = self.release_all();
            self.clear_activity();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strength_order() {
        assert!(strength(LockMode::ForKeyShare) < strength(LockMode::ForShare));
        assert!(strength(LockMode::ForShare) < strength(LockMode::ForNoKeyUpdate));
        assert!(strength(LockMode::ForNoKeyUpdate) < strength(LockMode::ForUpdate));
        assert_eq!(strength(LockMode::AccessShare), 0);
    }

    #[test]
    fn isolation_parse_roundtrip() {
        for l in [IsolationLevel::ReadCommitted, IsolationLevel::RepeatableRead, IsolationLevel::Serializable] {
            assert_eq!(IsolationLevel::parse(l.as_pg_str()).unwrap(), l);
        }
    }
}

#[cfg(test)]
mod paired_snapshot_tests {
    use super::*;
    use crate::options::{EngineOptions, SessionRequest};
    use pgarbor_storage::MemVfs;

    #[test]
    fn a_commit_while_the_snapshot_is_taken_is_in_the_data_and_not_in_flight() {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let engine = Engine::create("xid-test.pga".as_ref(), &opts).unwrap();
        let writer_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let reader_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut writer = engine.begin(&writer_session, &TxnOptions::default()).unwrap();
        writer.overlay.put(b"a", b"1").unwrap();
        writer.request_xid();
        let xid = writer.id.0;
        let reader = engine.begin(&reader_session, &TxnOptions::default()).unwrap();

        let mut writer = Some(writer);
        let (data, xids) = reader
            .paired_snapshot(&mut || {
                if let Some(writer) = writer.take() {
                    writer.commit().unwrap();
                }
            })
            .unwrap();

        assert!(writer.is_none());
        assert_eq!(data.commit_seq, engine.container().snapshot().commit_seq());
        assert!(xid < xids.xmax && !xids.running.contains(&xid), "{xids:?}");
    }

    /// A commit shows its head, then records its storage changes: a statement between the two saw neither
    /// a truncate, and the next one has to.
    #[test]
    fn a_change_recorded_after_its_head_was_read_still_counts() {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let engine = Engine::create("late-test.pga".as_ref(), &opts).unwrap();
        let writer_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let reader_session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let keeps = TxnOptions { isolation: IsolationLevel::RepeatableRead, ..TxnOptions::default() };
        let mut reader = engine.begin(&reader_session, &keeps).unwrap();
        reader.begin_statement().unwrap();
        let mut writer = engine.begin(&writer_session, &TxnOptions::default()).unwrap();
        writer.overlay.put(b"a", b"1").unwrap();
        writer.commit().unwrap();
        reader.begin_statement().unwrap();
        let seq = engine.container().snapshot().commit_seq();
        let change = (SubXactId::TOP, 16400, crate::later::StorageChange::Emptied);
        engine.storage_changes.publish(reader.branch, reader.database, seq, &[change], || None);
        reader.begin_statement().unwrap();
        let later = reader.snapshot.as_ref().and_then(|s| s.later.as_ref()).unwrap();
        assert_eq!(later.changed().len(), 1);
    }

    #[test]
    fn txn_visit_range_merges_overlay_and_respects_early_stop() {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        let engine = Engine::create("visit-range-test.pga".as_ref(), &opts).unwrap();
        let sess = engine.attach_session(&SessionRequest::embedded("main")).unwrap();

        let mut writer = engine.begin(&sess, &TxnOptions::default()).unwrap();
        writer.begin_statement().unwrap();
        for (k, v) in [(b"b", b"2"), (b"d", b"4"), (b"f", b"6")] {
            writer.overlay.put(k, v).unwrap();
        }
        writer.commit().unwrap();

        let mut txn = engine.begin(&sess, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        // Clean overlay fast path.
        let mut clean = Vec::new();
        txn.visit_range(Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
            clean.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            clean,
            vec![(b"b".to_vec(), b"2".to_vec()), (b"d".to_vec(), b"4".to_vec()), (b"f".to_vec(), b"6".to_vec())]
        );

        // Interleaved overlay insert before/middle/after, update, delete, and tombstone of missing key.
        txn.overlay.put(b"a", b"1").unwrap();
        txn.overlay.put(b"c", b"3").unwrap();
        txn.overlay.put(b"d", b"40").unwrap();
        txn.overlay.delete(b"b").unwrap();
        txn.overlay.delete(b"e").unwrap();
        txn.overlay.put(b"g", b"7").unwrap();

        let mut merged = Vec::new();
        txn.visit_range(Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
            merged.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            merged,
            vec![
                (b"a".to_vec(), b"1".to_vec()),
                (b"c".to_vec(), b"3".to_vec()),
                (b"d".to_vec(), b"40".to_vec()),
                (b"f".to_vec(), b"6".to_vec()),
                (b"g".to_vec(), b"7".to_vec()),
            ]
        );

        // Early stop stops immediately without yielding tail overlay keys.
        let mut early = Vec::new();
        txn.visit_range(Bound::Included(&b"a"[..]), Bound::Included(&b"g"[..]), &mut |k, v| {
            early.push((k.to_vec(), v.to_vec()));
            Ok(early.len() < 2)
        })
        .unwrap();
        assert_eq!(early, vec![(b"a".to_vec(), b"1".to_vec()), (b"c".to_vec(), b"3".to_vec())]);

        // ReadView opened before subsequent overlay write + savepoint rollback keeps exact old view.
        let view = txn.overlay.open_view();
        let mark = txn.overlay.mark();
        txn.overlay.put(b"d", b"999").unwrap();
        txn.overlay.put(b"z", b"26").unwrap();
        let mut in_view = Vec::new();
        txn.visit_range_in(Some(&view), Bound::Unbounded, Bound::Unbounded, usize::MAX, &mut |k, v| {
            in_view.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .unwrap();
        assert_eq!(in_view, merged);
        txn.overlay.rollback_to(mark).unwrap();
    }
}
