//! `Engine`: the one in-process owner of an open `.pga` (RFC 001 §8, ARCHITECTURE §7).
//! Lease CORE-01 (sonnet) for `create`, `open`, `close`, `branch_head`, `attach_session` and the
//! session-aware branch administration; accessors and simple delegations are implemented.
//!
//! An `Engine` is shared by all sessions as `Arc<Engine>` (`Send + Sync`). It owns the storage
//! `Container` (which holds the exclusive OS file lock), the `BranchManager`, the lock manager,
//! the session registry, the sequence cache, the id allocators and the SSI tracker.
//!
//! # Branch administration with live sessions (RFC 001 §8 "If a branch is reset/deleted,
//! existing sessions get documented safe behavior")
//! - `delete_branch` / `reset_branch` / `purge`-of-retained: sessions bound to the branch other
//!   than `caller` and not already terminating (`interrupts.is_terminating()`) → without `force`:
//!   `error::branch_in_use(name, n)` (55006); with `force`: for each such session
//!   `interrupts.request_terminate()` + `locks.wake(id)` and proceed IMMEDIATELY (no waiting:
//!   embedded sessions have no thread driving them to disconnect, and waiting is unnecessary for
//!   safety because `ops::advance_head` rejects Deleted records and stale generations, so no
//!   commit of a terminated session can land afterwards). Their next statement or lock wait fails
//!   with FATAL 57P01; an in-flight commit fails the generation guard (55000).
//! - After a successful delete/reset/restore: `sequences.forget_branch`, `alloc.forget_branch`.
//! - `create_branch`: ONE storage write, respecting the lock order (sequence cache before the
//!   container writer): `let mut seqs = sequences.lock_entries()` → `begin_write` → load the source
//!   record → `sequences.flush_branch(&mut seqs, &mut w, &mut src)` (persist visible sequence state into the source's
//!   trees; if it wrote anything, `ops::advance_head` for the source) → `ops::create(...)` on the
//!   directory (the child copies the source's possibly just-updated roots) → commit.
//!   For `CreateSource::Snapshot` no flush is needed.
//! - `rename_branch`: no session check; afterwards refresh `SessionShared.branch_name` of
//!   sessions on that branch.
//! - `compact`: `branches.compact` (storage holds the writer for the duration; open transactions
//!   keep reading their pre-compaction snapshots; commits after it apply to the new head).
//!
//! # branch_head (snapshot pairing rule)
//! `branch_head(branch, db)`: `snap = container.snapshot()`; `rec = directory::load_record(
//! &snap.directory(), &branch)` (absent → `branch_id_not_found`; Deleted → `branch_deleted`);
//! `root = rec.database_root(db)` (None → `error::database_not_in_branch`); `tree = snap.tree(root)`.
//! The three values ALWAYS come from the same snapshot.
use crate::shared_keys::SHARED_DATABASE_OID;
use crate::alloc::IdAllocator;
use crate::locks::LockManager;
use crate::options::{EngineOptions, SessionRequest};
use crate::sequence::store::SeqEntries;
use crate::sequence::SequenceStore;
use crate::session::{SessionHandle, SessionRegistry, SessionShared};
use crate::ssi::SsiTracker;
use crate::txn::Txn;
use crate::types::{SessionId, TxnOptions};
use crate::error;
use pgarbor_branches::{history, DetachOptions, DetachReport, NamedSnapshot};
use pgarbor_branches::{
    directory, ops, BranchManager, BranchRecord, BranchRef, CreateOptions, CreateSource, DeleteOptions, OpCtx,
    PurgeFilter, ResetOptions, ResetReport, ResetTarget,
};
use crate::rowmarks::RowMarks;
use pgarbor_common::{BranchId, KvWrite, Oid, PgError, Result, Severity, SqlState, TxnId};
use pgarbor_common::xid_horizon::{FRESH_NEXT_XID, FRESH_OLDEST_XID};
use pgarbor_storage::format::superblock::now_unix_ms;
#[cfg(not(target_arch = "wasm32"))]
use pgarbor_storage::OsVfs;
#[cfg(target_arch = "wasm32")]
use pgarbor_storage::MemVfs;
use pgarbor_storage::{CompactOptions, CompactReport, Container, Snapshot, TreeSnapshot, Vfs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// First transaction id handed out (PG FirstNormalTransactionId = 3; we start at 3 too so
/// `txid_current()` values look familiar). An existing file continues after the ids its rows carry
/// (amendment pgarbor-common-row-versions).
pub const FIRST_TXN_ID: u64 = 3;

/// Reserved backend PID for the real background checkpointer thread (distinct from
/// autovacuum launcher at `FIRST_PID - 1` and client backends starting at `FIRST_PID`).
#[cfg(not(target_arch = "wasm32"))]
const CHECKPOINTER_PID: i32 = crate::session::FIRST_PID - 2;

/// Real background checkpointer thread state owned by [`Engine`].
#[cfg(not(target_arch = "wasm32"))]
struct Checkpointer {
    running: AtomicBool,
    start_ms: AtomicU64,
    wake: Arc<AtomicBool>,
    config: Arc<crate::checkpointer_config::AtomicCheckpointerConfig>,
    log_sink: Arc<std::sync::Mutex<Option<crate::checkpointer_config::CheckpointerLogSink>>>,
    stop: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for Checkpointer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Checkpointer")
            .field("running", &self.running.load(Ordering::Acquire))
            .field("start_ms", &self.start_ms.load(Ordering::Acquire))
            .field("config", &self.config.load())
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Checkpointer {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            start_ms: AtomicU64::new(0),
            wake: Arc::new(AtomicBool::new(false)),
            config: Arc::new(crate::checkpointer_config::AtomicCheckpointerConfig::default()),
            log_sink: Arc::new(std::sync::Mutex::new(None)),
            stop: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            thread: std::sync::Mutex::new(None),
        }
    }

    fn set_settings(&self, settings: crate::checkpointer_config::CheckpointerSettings) {
        self.config.store(settings);
        let (lock, cv) = &*self.stop;
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_one();
    }

    fn settings(&self) -> crate::checkpointer_config::CheckpointerSettings {
        self.config.load()
    }

    fn set_log_sink(&self, sink: Option<crate::checkpointer_config::CheckpointerLogSink>) {
        *self.log_sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    fn start(&self, container: Container) {
        if container.is_read_only() || container.host_path().is_none() {
            return;
        }
        let mut handle = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if handle.is_some() {
            return;
        }
        let stop = Arc::clone(&self.stop);
        let wake = Arc::clone(&self.wake);
        let config = Arc::clone(&self.config);
        let log_sink = Arc::clone(&self.log_sink);
        let waker_stop = Arc::clone(&self.stop);
        let waker_flag = Arc::clone(&self.wake);
        container.set_flush_waker(Arc::new(move || {
            waker_flag.store(true, Ordering::Release);
            let (lock, cv) = &*waker_stop;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_one();
        }));
        let started_ms = now_unix_ms();
        let spawned = std::thread::Builder::new()
            .name("pgarbor-checkpointer".into())
            .spawn(move || {
                let mut last_checkpoint = std::time::Instant::now();
                let mut last_forced_checkpoint: Option<std::time::Instant> = None;
                loop {
                    let (lock, cv) = &*stop;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                    let mut explicit_wake = wake.swap(false, Ordering::AcqRel);
                    if !explicit_wake {
                        let interval = config.wakeup_interval();
                        let (next_guard, _) = cv
                            .wait_timeout(guard, interval)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next_guard;
                        if *guard {
                            break;
                        }
                        explicit_wake = wake.swap(false, Ordering::AcqRel);
                    }
                    drop(guard);
                    if container.is_poisoned() {
                        break;
                    }
                    let timeout = config.checkpoint_timeout();
                    let forced_checkpoint = explicit_wake && container.has_pending_durable();
                    let should_flush = container.has_unlogged_deferred()
                        || forced_checkpoint
                        || (container.has_pending_durable() && last_checkpoint.elapsed() >= timeout);
                    if should_flush {
                        if forced_checkpoint {
                            let now = std::time::Instant::now();
                            if let Some(prev) = last_forced_checkpoint {
                                let elapsed_secs = now.saturating_duration_since(prev).as_secs();
                                let warning_secs = config.checkpoint_warning_secs();
                                if let Some(msg) =
                                    crate::checkpointer_config::should_warn_frequent_checkpoint(
                                        elapsed_secs,
                                        warning_secs,
                                    )
                                    && let Some(sink) =
                                        log_sink.lock().unwrap_or_else(|e| e.into_inner()).clone()
                                {
                                    sink(&msg);
                                }
                            }
                            last_forced_checkpoint = Some(now);
                        }
                        let _ = container.flush_durable();
                        last_checkpoint = std::time::Instant::now();
                    }
                }
            });
        if let Ok(t) = spawned {
            self.start_ms.store(started_ms, Ordering::Release);
            self.running.store(true, Ordering::Release);
            *handle = Some(t);
        }
    }

    fn stop(&self) {
        let (lock, cv) = &*self.stop;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *stopped {
                return;
            }
            *stopped = true;
        }
        cv.notify_all();
        self.running.store(false, Ordering::Release);
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = handle.filter(|t| t.thread().id() != std::thread::current().id()) {
            let _ = t.join();
        }
    }

    fn info(&self) -> Option<(i32, u64)> {
        self.running
            .load(Ordering::Acquire)
            .then(|| (CHECKPOINTER_PID, self.start_ms.load(Ordering::Acquire)))
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug)]
struct Checkpointer {
    config: crate::checkpointer_config::AtomicCheckpointerConfig,
}

#[cfg(target_arch = "wasm32")]
impl Checkpointer {
    fn new() -> Self {
        Self { config: crate::checkpointer_config::AtomicCheckpointerConfig::default() }
    }
    fn set_settings(&self, settings: crate::checkpointer_config::CheckpointerSettings) {
        self.config.store(settings);
    }
    fn settings(&self) -> crate::checkpointer_config::CheckpointerSettings {
        self.config.load()
    }
    fn set_log_sink(&self, _sink: Option<crate::checkpointer_config::CheckpointerLogSink>) {}
    fn start(&self, _container: Container) {}
    fn stop(&self) {}
    fn info(&self) -> Option<(i32, u64)> {
        None
    }
}

/// Condvar wakeup handle for streaming logical replication walsenders.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
struct LogicalWake {
    mu: std::sync::Mutex<u64>,
    cv: std::sync::Condvar,
}

#[cfg(not(target_arch = "wasm32"))]
impl LogicalWake {
    fn new() -> Self {
        Self::default()
    }
    fn seq(&self) -> u64 {
        *self.mu.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn notify_all(&self) {
        let mut seq = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.cv.notify_all();
    }
    fn wait(&self, seen_seq: u64, timeout: std::time::Duration) -> u64 {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != seen_seq {
            return *guard;
        }
        let (guard, _) = self.cv.wait_timeout(guard, timeout).unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Default)]
struct LogicalWake;

#[cfg(target_arch = "wasm32")]
impl LogicalWake {
    fn new() -> Self {
        Self
    }
    fn seq(&self) -> u64 {
        0
    }
    fn notify_all(&self) {}
    fn wait(&self, _seen_seq: u64, _timeout: std::time::Duration) -> u64 {
        0
    }
}

/// Uncommitted logical row changes buffered for an in-flight transaction.
#[derive(Debug)]
pub(crate) struct PendingLogicalTxn {
    xid: u64,
    recorder: crate::logical_changes::LogicalChangeRecorder,
}

// CONTRACT
/// A matched (storage snapshot, branch record, database tree) triple — see module docs.
#[derive(Clone, Debug)]
pub struct BranchHead {
    pub snapshot: Snapshot,
    pub record: BranchRecord,
    pub tree: TreeSnapshot,
    /// Tree of the shared rows ([`crate::shared_keys`]); None when `tree` itself holds them.
    pub shared: Option<TreeSnapshot>,
    /// Atomic root-carrying pin keeping this head's `PageId` roots alive under reclaim (C1).
    pub pin: Option<Arc<pgarbor_storage::gc::RootPinGuard>>,
}

/// The committed rows of the database as of the head, the cluster-wide ones included.
impl pgarbor_common::KvRead for BranchHead {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        crate::txn::base_get(&self.tree, self.shared.as_ref(), key)
    }

    fn scan<'a>(&'a self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> {
        crate::txn::base_scan(&self.tree, self.shared.as_ref(), lower, upper)
    }

    fn scan_rev<'a>(&'a self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> {
        crate::txn::base_scan_rev(&self.tree, self.shared.as_ref(), lower, upper)
    }
}

// CONTRACT
/// Options for destructive branch administration through the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BranchAdminOptions {
    /// Terminate other sessions on the branch instead of failing with 55006.
    pub force: bool,
    /// The calling session (excluded from the in-use count), if the request came over SQL.
    pub caller: Option<SessionId>,
}

// CONTRACT
#[derive(Debug)]
pub struct Engine {
    pub(crate) container: Container,
    pub(crate) branches: BranchManager,
    pub(crate) options: EngineOptions,
    pub(crate) path: PathBuf,
    pub(crate) locks: LockManager,
    pub(crate) announcements: crate::announce::Announcements,
    pub(crate) speculative: crate::speculative::Speculations,
    pub(crate) storage_changes: crate::later::StorageChanges,
    pub(crate) stats: Arc<pgarbor_common::relstats::StatsStore>,
    /// See [`crate::txn::Txn::mark_dead_entries`].
    pub(crate) dead_entry_marks: std::sync::Mutex<std::collections::HashMap<(BranchId, Oid, Oid), u64>>,
    pub(crate) prepared: crate::twophase::Prepared,
    /// See [`crate::txn::Txn::pending_list`].
    pub(crate) pending_lists: std::sync::Mutex<std::collections::HashMap<(BranchId, Oid, Oid), crate::PendingList>>,
    pub(crate) exported: crate::exported::ExportedSnapshots,
    pub(crate) sessions: SessionRegistry,
    pub(crate) sequences: SequenceStore,
    pub(crate) alloc: IdAllocator,
    pub(crate) ssi: SsiTracker,
    pub(crate) marks: RowMarks,
    pub(crate) next_txn: AtomicU64,
    /// The highest attribute version given out so far, 0 when this process gave out none yet.
    pub(crate) attribute_version: AtomicU64,
    /// See [`Engine::oldest_xid`].
    oldest_xid: u64,
    pub(crate) aborted: crate::aborted::AbortedXids,
    pub(crate) group_commit: crate::group_commit::GroupCommit,
    pub(crate) reclaim: pgarbor_storage::gc::ReclaimCoordinator,
    /// True once `FEATURE_HISTORY_RECLAIM` is observed or any history/reclaim operation starts.
    /// While false, `reclaim_punch` refuses to punch holes, so `branch_head()` avoids the global
    /// `reclaim.gate` mutex, per-call `fstat()`, and `RootPinGuard` allocation.
    has_history_reclaim: AtomicBool,
    /// Commit-seq fence (`enable_seq + 1`) protecting snapshots opened before
    /// `has_history_reclaim` flipped `false -> true`. `0` means no unpinned pre-reclaim snapshots
    /// can exist; `u64::MAX` means the fence is still being recorded (fail closed).
    pre_reclaim_cutoff: AtomicU64,
    /// Per-session `synchronous_commit` mode (defaults to `On` when absent).
    has_session_sync_override: AtomicBool,
    session_sync_commit: std::sync::RwLock<std::collections::HashMap<SessionId, crate::durability::SynchronousCommit>>,
    /// Per-session `commit_delay` / `commit_siblings` tuning (defaults when absent).
    has_session_commit_tuning: AtomicBool,
    session_commit_tuning: std::sync::RwLock<std::collections::HashMap<SessionId, crate::group_commit::CommitTuning>>,
    /// Single-entry cache of the last loaded `BranchRecord` keyed by `(CommitSeq, BranchId)`.
    /// Populated via `try_write` so concurrent readers never block each other.
    branch_cache: std::sync::RwLock<Option<(pgarbor_common::CommitSeq, BranchRecord)>>,
    /// Last `Server::checkpoints` value that triggered `container.flush_durable()`.
    last_flushed_checkpoint: AtomicU64,
    /// Wait timeout for `CountOtherDBBackends` in ms (PG default: 5000).
    database_users_wait_ms: AtomicU64,
    logical_change_log: crate::logical_changes::LogicalChangeLog,
    logical_slots: crate::logical_slots::LogicalSlotManager,
    walsenders: crate::walsender::WalsenderRegistry,
    pub(crate) logical_pending: std::sync::Mutex<std::collections::HashMap<u64, PendingLogicalTxn>>,
    pub(crate) logical_committed: std::sync::Mutex<std::collections::HashMap<u64, (pgarbor_common::CommitSeq, bool)>>,
    /// Serializes `flush_logical_committed` so `commit_seq` assignment and `LogicalChangeLog::append`
    /// always occur in strictly non-decreasing commit order across concurrent callers.
    pub(crate) logical_flush_mu: std::sync::Mutex<()>,
    logical_wake: LogicalWake,
    checkpointer: Checkpointer,
    pub(crate) closed: AtomicBool,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.checkpointer.stop();
        // Flush already-committed deferred writes on drop. Do NOT call `sequences.flush_all()`
        // here: dropping without `close()` models an unclean shutdown, where persisted sequence
        // ceilings must stay intact so reopened instances skip forward instead of reissuing values.
        let _ = self.container.flush_durable();
    }
}

// CONTRACT: compile-time proof of the sharing model.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Engine>();
    assert_send_sync::<SessionShared>();
};

#[path = "engine_txn.rs"]
mod engine_txn;
#[path = "engine_logical.rs"]
mod engine_logical;
#[path = "engine_maint.rs"]
mod engine_maint;

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
