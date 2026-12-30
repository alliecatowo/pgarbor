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

type RangeVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;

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
        f: RangeVisitor<'_>,
    ) -> Result<()> {
        if bounds_are_empty(lower, upper) {
            return Ok(());
        }
        if self.later.is_none()
            && (self.shared.is_none() || !bounds_overlap_shared(lower, upper))
        {
            return self.tree.visit_range(lower, upper, f);
        }
        let iter = self.base_scan(lower, upper)?;
        for pair in iter {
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
    f: RangeVisitor<'_>,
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
        let iter = crate::overlay::merge_scan(base, overlay, lower, upper)?;
        for pair in iter {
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

#[path = "txn_write.rs"]
mod txn_write;
#[path = "txn_locks.rs"]
mod txn_locks;
#[path = "txn_seq.rs"]
mod txn_seq;

pub(crate) use txn_seq::strength;
use txn_seq::{fresh_head, now_unix_us};

#[cfg(test)]
#[path = "txn_tests.rs"]
mod tests;
