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

/// Background checkpointer wakeup interval for flushing unlogged deferred commits (`synchronous_commit=off`).
#[cfg(not(target_arch = "wasm32"))]
const CHECKPOINTER_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// Maximum age before the background checkpointer checkpoints a micro-WAL on timeout (keeps
/// APFS `F_FULLFSYNC` bursts off hot single-client WAL workloads).
#[cfg(not(target_arch = "wasm32"))]
const WAL_CHECKPOINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Reserved backend PID for the real background checkpointer thread (distinct from
/// autovacuum launcher at `FIRST_PID - 1` and client backends starting at `FIRST_PID`).
#[cfg(not(target_arch = "wasm32"))]
const CHECKPOINTER_PID: i32 = crate::session::FIRST_PID - 2;

/// Real background checkpointer thread state owned by [`Engine`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct Checkpointer {
    running: AtomicBool,
    start_ms: AtomicU64,
    wake: Arc<AtomicBool>,
    stop: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Checkpointer {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            start_ms: AtomicU64::new(0),
            wake: Arc::new(AtomicBool::new(false)),
            stop: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            thread: std::sync::Mutex::new(None),
        }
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
                loop {
                    let (lock, cv) = &*stop;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                    let mut explicit_wake = wake.swap(false, Ordering::AcqRel);
                    if !explicit_wake {
                        let (next_guard, _) = cv
                            .wait_timeout(guard, CHECKPOINTER_INTERVAL)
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
                    let should_flush = container.has_unlogged_deferred()
                        || (explicit_wake && container.has_pending_durable())
                        || (container.has_pending_durable()
                            && last_checkpoint.elapsed() >= WAL_CHECKPOINT_TIMEOUT);
                    if should_flush {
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
struct Checkpointer;

#[cfg(target_arch = "wasm32")]
impl Checkpointer {
    fn new() -> Self {
        Self
    }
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

impl Engine {
    /// Assemble an engine around an already opened container + manager (used by create/open and
    /// by tests).
    pub fn from_parts(container: Container, branches: BranchManager, options: EngineOptions) -> Engine {
        let path = container.path().to_path_buf();
        let has_history_reclaim =
            (container.superblock().feature_flags & pgarbor_storage::format::FEATURE_HISTORY_RECLAIM) != 0;
        Engine {
            container,
            branches,
            options,
            path,
            locks: LockManager::new(),
            announcements: Default::default(),
            speculative: Default::default(),
            storage_changes: Default::default(),
            stats: Default::default(),
            dead_entry_marks: Default::default(),
            pending_lists: Default::default(),
            exported: Default::default(),
            sessions: SessionRegistry::new(),
            sequences: SequenceStore::new(),
            alloc: IdAllocator::new(),
            ssi: SsiTracker::new(),
            marks: RowMarks::default(),
            next_txn: AtomicU64::new(FIRST_TXN_ID),
            attribute_version: AtomicU64::new(0),
            oldest_xid: FIRST_TXN_ID,
            aborted: crate::aborted::AbortedXids::new(),
            prepared: Default::default(),
            group_commit: crate::group_commit::GroupCommit::new(),
            reclaim: pgarbor_storage::gc::ReclaimCoordinator::new(),
            has_history_reclaim: AtomicBool::new(has_history_reclaim),
            pre_reclaim_cutoff: AtomicU64::new(if has_history_reclaim { 0 } else { u64::MAX }),
            has_session_sync_override: AtomicBool::new(false),
            session_sync_commit: std::sync::RwLock::new(std::collections::HashMap::new()),
            branch_cache: std::sync::RwLock::new(None),
            last_flushed_checkpoint: AtomicU64::new(0),
            database_users_wait_ms: AtomicU64::new(crate::txn::DATABASE_USERS_WAIT.as_millis() as u64),
            logical_change_log: crate::logical_changes::LogicalChangeLog::new(),
            logical_slots: crate::logical_slots::LogicalSlotManager::new(),
            walsenders: crate::walsender::WalsenderRegistry::new(),
            logical_pending: std::sync::Mutex::new(std::collections::HashMap::new()),
            logical_committed: std::sync::Mutex::new(std::collections::HashMap::new()),
            logical_flush_mu: std::sync::Mutex::new(()),
            logical_wake: LogicalWake::new(),
            checkpointer: Checkpointer::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Create a new `.pga`: `Container::create_with(vfs, path, &CreateOptions{page_size, db_uuid,
    /// sync, cache_pages, ..})` (vfs = `options.vfs` or `OsVfs`), then
    /// `BranchManager::new(c).initialize(&options.initial_branch)`. Errors: exists → 58P02.
    pub fn create(path: &Path, options: &EngineOptions) -> Result<Arc<Engine>> {
        let vfs = Self::vfs_of(options);
        let copts = pgarbor_storage::CreateOptions {
            page_size: options.page_size, db_uuid: options.db_uuid, sync: options.sync,
            cache_pages: options.cache_pages, micro_wal: options.micro_wal,
            wal_sync_method: options.wal_sync_method, wal_ring_bytes: options.wal_ring_bytes,
            ..Default::default()
        };
        let container = Container::create_with(vfs, path, &copts)?;
        let branches = BranchManager::new(container.clone());
        branches.initialize(&options.initial_branch)?;
        // The new file starts its transaction ids where `initdb` leaves them.
        branches.write(|dir, _| {
            directory::store_next_xid(dir, FRESH_NEXT_XID)?;
            directory::store_oldest_xid(dir, FRESH_OLDEST_XID)
        })?;
        let mut engine = Engine::from_parts(container, branches, options.clone());
        engine.next_txn = AtomicU64::new(FRESH_NEXT_XID);
        engine.oldest_xid = FRESH_OLDEST_XID;
        let engine = Arc::new(engine);
        engine.checkpointer.start(engine.container.clone());
        Ok(engine)
    }

    fn vfs_of(options: &EngineOptions) -> Arc<dyn Vfs> {
        options.vfs.clone().unwrap_or_else(|| {
            #[cfg(not(target_arch = "wasm32"))]
            {
                Arc::new(OsVfs)
            }
            // wasm32 has no OS file system: the default VFS is memory-only.
            #[cfg(target_arch = "wasm32")]
            {
                Arc::new(MemVfs::new())
            }
        })
    }

    /// Open an existing `.pga`: `Container::open_with(vfs, path, &OpenOptions{read_only, sync,
    /// cache_pages, verify, ..})`, then `BranchManager::open(c)` (initializes an empty directory
    /// left by a crashed create when writable). Errors: missing → 58P01; locked → 55006.
    pub fn open(path: &Path, options: &EngineOptions) -> Result<Arc<Engine>> {
        let vfs = Self::vfs_of(options);
        let oopts = pgarbor_storage::OpenOptions {
            read_only: options.read_only, sync: options.sync,
            cache_pages: options.cache_pages, verify: options.verify,
            micro_wal: options.micro_wal,
            wal_sync_method: options.wal_sync_method, wal_ring_bytes: options.wal_ring_bytes,
            ..Default::default()
        };
        let container = Container::open_with(vfs, path, &oopts)?;
        Self::recover_or_attach_wal(&container, path, options)?;
        let branches = BranchManager::open(container.clone())?;
        // C6: if a recorded file identity differs on a writable open (e.g. after a live `cp`),
        // run a full verification before serving writes.
        if !options.read_only {
            let snap = container.snapshot();
            let recorded = directory::file_identity(&snap.directory())?.map(|r| r.identity());
            let current = snap.pager().file().identity().ok();
            drop(snap);
            if pgarbor_storage::gc::check_file_identity_change(recorded, current) {
                let doc = branches.verify(pgarbor_storage::VerifyLevel::Full)?;
                if let Some(first) = doc.errors().next() {
                    return Err(PgError::corruption(format!(
                        "database file \"{}\" failed verification after identity change: {}",
                        path.display(),
                        first.message
                    )));
                }
            }
        }
        let next_xid = directory::next_xid(&container.snapshot().directory())?;
        let mut engine = Engine::from_parts(container, branches, options.clone());
        engine.next_txn = AtomicU64::new(next_xid.unwrap_or(FIRST_TXN_ID).max(FIRST_TXN_ID));
        engine.oldest_xid = directory::oldest_xid(&engine.container.snapshot().directory())?.unwrap_or(FIRST_TXN_ID);
        engine.restore_prepared()?;
        let engine = Arc::new(engine);
        engine.checkpointer.start(engine.container.clone());
        Ok(engine)
    }

    /// Clean shutdown: refuse new sessions (`closed = true`), stop the background checkpointer,
    /// `sequences.flush_all(self)` (skipped for read-only engines), and flush any deferred
    /// superblock commits. Does not wait for sessions; dropping the last `Arc` releases the file.
    pub fn close(&self) -> Result<()> {
        // Idempotent: only the first call flushes.
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.checkpointer.stop();
        if self.is_read_only() {
            return Ok(());
        }
        let seq_res = self.sequences.flush_all(self);
        if seq_res.is_ok() {
            let wal_res = self.container.detach_and_unlink_wal();
            seq_res?;
            wal_res
        } else {
            let _ = self.container.flush_durable();
            seq_res
        }
    }

    /// Real background checkpointer `(pid, start_unix_ms)` while running (file-backed writable
    /// containers on non-wasm32 targets only).
    pub fn checkpointer_info(&self) -> Option<(i32, u64)> {
        self.checkpointer.info()
    }

    /// Current session-level `synchronous_commit` setting (defaults to `On`).
    pub fn session_synchronous_commit(&self, id: SessionId) -> crate::durability::SynchronousCommit {
        if !self.has_session_sync_override.load(Ordering::Acquire) {
            return crate::durability::SynchronousCommit::On;
        }
        self.session_sync_commit
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied()
            .unwrap_or(crate::durability::SynchronousCommit::On)
    }

    /// Update the session-level `synchronous_commit` setting.
    pub fn set_session_synchronous_commit(&self, id: SessionId, mode: crate::durability::SynchronousCommit) {
        let mut map = self.session_sync_commit.write().unwrap_or_else(|e| e.into_inner());
        if mode == crate::durability::SynchronousCommit::On {
            map.remove(&id);
        } else {
            map.insert(id, mode);
        }
        self.has_session_sync_override.store(!map.is_empty(), Ordering::Release);
    }

    /// Remove any tracked `synchronous_commit` override when a session ends.
    pub fn clear_session_synchronous_commit(&self, id: SessionId) {
        if !self.has_session_sync_override.load(Ordering::Acquire) {
            return;
        }
        let mut map = self.session_sync_commit.write().unwrap_or_else(|e| e.into_inner());
        map.remove(&id);
        self.has_session_sync_override.store(!map.is_empty(), Ordering::Release);
    }

    /// Override the `CountOtherDBBackends` busy-wait timeout (tests only; production keeps PG's 5s default).
    #[doc(hidden)]
    pub fn set_database_users_wait(&self, wait: std::time::Duration) {
        let ms = wait.as_millis().min(u64::MAX as u128) as u64;
        self.database_users_wait_ms.store(ms, Ordering::Relaxed);
    }

    /// Current `CountOtherDBBackends` busy-wait timeout.
    #[doc(hidden)]
    pub fn database_users_wait(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.database_users_wait_ms.load(Ordering::Relaxed))
    }

    /// Flush deferred commits if a `CHECKPOINT` statement incremented `stats.server().checkpoints`,
    /// and publish any newly committed in-executor logical change records.
    pub fn flush_checkpoint_if_needed(&self) -> Result<()> {
        let cur = self.stats.server().checkpoints() as u64;
        let last = self.last_flushed_checkpoint.load(Ordering::Acquire);
        if cur != last {
            self.container.flush_durable()?;
            self.last_flushed_checkpoint.store(cur, Ordering::Release);
        }
        if self.has_logical_slots() {
            self.flush_logical_committed_checked()?;
            self.prune_logical_change_log();
        }
        Ok(())
    }

    /// Evict logical change records at or before each active slot's `restart_lsn`,
    /// or all records for scopes with no non-invalidated slots.
    pub fn prune_logical_change_log(&self) -> usize {
        let mut evicted = 0usize;
        for (branch, database) in self.logical_change_log.scopes() {
            let cutoff = self.logical_slots.min_restart_lsn(branch, database).unwrap_or(u64::MAX);
            evicted = evicted.saturating_add(self.logical_change_log.truncate_before(branch, database, cutoff));
        }
        evicted
    }

    fn invalidate_logical_branch(&self, branch: BranchId, cause: crate::logical_slots::SlotInvalidationCause) {
        if !self.logical_slots.invalidate_branch(branch, cause, &self.logical_change_log).is_empty() {
            self.logical_wake.notify_all();
        }
    }

    /// Shared per-engine logical change log used by executor capture and walsenders.
    pub fn logical_change_log(&self) -> &crate::logical_changes::LogicalChangeLog { &self.logical_change_log }
    pub fn logical_slots(&self) -> &crate::logical_slots::LogicalSlotManager { &self.logical_slots }
    pub fn walsenders(&self) -> &crate::walsender::WalsenderRegistry { &self.walsenders }
    pub fn has_logical_slots(&self) -> bool { self.logical_slots.has_slots() }
    pub fn logical_wake_seq(&self) -> u64 { self.logical_wake.seq() }
    pub fn notify_logical_waiters(&self) { self.logical_wake.notify_all(); }

    /// Wait up to `timeout` for a logical commit or shutdown notification.
    pub fn wait_for_logical_event(&self, seen_seq: u64, timeout: std::time::Duration) -> u64 {
        self.logical_wake.wait(seen_seq, timeout)
    }

    /// Record an in-executor logical change event for transaction `xid`.
    /// No-op when zero logical slots exist.
    pub fn record_logical_change(
        &self,
        _session_id: SessionId,
        branch: BranchId,
        database: Oid,
        xid: u64,
        relation: Option<crate::logical_changes::LogicalRelation>,
        kind: crate::logical_changes::LogicalChangeKind,
    ) {
        if !self.has_logical_slots() {
            return;
        }
        let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(xid).or_insert_with(|| PendingLogicalTxn {
            xid,
            recorder: crate::logical_changes::LogicalChangeRecorder::new(
                crate::logical_changes::WalLevel::Logical,
                branch,
                database,
                xid,
            ),
        });
        use crate::logical_changes::LogicalChangeKind as Lck;
        match kind {
            Lck::Insert { rel_id, new_tuple } => entry.recorder.record_insert(relation, rel_id, new_tuple),
            Lck::Update { rel_id, old_key, old_tuple, new_tuple } => {
                entry.recorder.record_update(relation, rel_id, old_key, old_tuple, new_tuple)
            }
            Lck::Delete { rel_id, old_key, old_tuple } => entry.recorder.record_delete(relation, rel_id, old_key, old_tuple),
            Lck::Truncate { rel_ids, cascade, restart_identity } => {
                entry.recorder.record_truncate(relation.into_iter().collect(), rel_ids, cascade, restart_identity)
            }
            Lck::Relation(rel) => { entry.recorder.record_relation(rel); }
            Lck::Message { transactional, prefix, content } => entry.recorder.record_message(transactional, prefix, content),
            Lck::Origin(meta) => entry.recorder.set_origin(Some(meta)),
        }
    }

    /// Discard buffered logical changes for an aborted transaction.
    pub fn discard_logical_txn(&self, xid: u64) {
        self.logical_pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid);
        self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid);
    }

    /// Record an explicitly committed transaction id and its real commit sequence for logical log flushing.
    pub fn record_logical_committed(&self, xid: u64, commit_seq: pgarbor_common::CommitSeq) {
        if !self.has_logical_slots() { self.discard_logical_txn(xid); return; }
        let pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.contains_key(&xid) { self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); return; }
        let mut c = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
        let eff = c.get(&xid).map_or(commit_seq, |&(r, _)| r); c.insert(xid, (eff, true));
    }
    /// Seal and append all buffered logical transactions that have durably committed,
    /// and discard any that rolled back. Safe to call repeatedly (idempotent).
    pub fn flush_logical_committed(&self) { let _ = self.flush_logical_committed_checked(); }
    pub(crate) fn flush_logical_committed_checked(&self) -> Result<()> {
        let _flush_guard = self.logical_flush_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut ready: Vec<(PendingLogicalTxn, pgarbor_common::CommitSeq)> = Vec::new();
        {
            let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_empty() { return Ok(()); }
            let mut explicit = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
            let aborted_xids: Vec<u64> = pending.keys().copied().filter(|&x| self.aborted.contains(x)).collect();
            for xid in aborted_xids { pending.remove(&xid); explicit.remove(&xid); }
            explicit.retain(|x, _| pending.contains_key(x));
            let min_inflight = explicit.values().filter(|&&(_, done)| !done).map(|&(s, _)| s).min();
            let mut committed_xids: Vec<_> = pending.keys().copied().filter_map(|x| {
                let &(seq, true) = explicit.get(&x)? else { return None; }; min_inflight.is_none_or(|m| seq < m).then_some((seq, x))
            }).collect();
            drop(explicit); committed_xids.sort_unstable();
            for (seq, xid) in committed_xids { if let Some(entry) = pending.remove(&xid) { ready.push((entry, seq)); } }
        }
        if ready.is_empty() { return Ok(()); }
        let commit_time_us = crate::logical_changes::unix_ms_to_pg_us(now_unix_ms());
        let (mut appended, mut first_err, mut retry) = (false, None, Vec::new());
        for (entry, seq) in ready {
            let xid = entry.xid;
            let Some(record) = entry.recorder.clone().finish_commit(seq, commit_time_us) else {
                self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); continue;
            };
            match self.logical_change_log.append(record) {
                Ok(_) => { appended = true; self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); }
                Err(e) => { retry.push(entry); if first_err.is_none() { first_err = Some(e); } }
            }
        }
        if !retry.is_empty() {
            let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
            for entry in retry { pending.entry(entry.xid).or_insert(entry); }
        }
        if appended { self.prune_logical_change_log(); self.logical_wake.notify_all(); }
        first_err.map_or(Ok(()), Err)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn options(&self) -> &EngineOptions {
        &self.options
    }
    pub fn container(&self) -> &Container {
        &self.container
    }
    /// Return the active `wal_sync_method` used for micro-WAL durability barriers.
    pub fn wal_sync_method(&self) -> pgarbor_storage::WalSyncMethod {
        self.container.wal_sync_method()
    }
    /// Update `wal_sync_method` live on the container and any attached `PGAWAL02` ring.
    pub fn set_wal_sync_method(&self, method: pgarbor_storage::WalSyncMethod) {
        self.container.set_wal_sync_method(method);
    }
    pub fn branches(&self) -> &BranchManager {
        &self.branches
    }
    pub fn stats(&self) -> &pgarbor_common::relstats::StatsStore {
        &self.stats
    }
    /// Snapshot of group-commit batching counters.
    pub fn group_commit_stats(&self) -> crate::group_commit::GroupCommitStats {
        self.group_commit.stats()
    }
    pub fn locks(&self) -> &LockManager {
        &self.locks
    }
    pub fn sessions(&self) -> &SessionRegistry {
        &self.sessions
    }
    pub fn sequences(&self) -> &SequenceStore {
        &self.sequences
    }
    pub fn ids(&self) -> &IdAllocator {
        &self.alloc
    }
    /// Who deleted, replaced or locked stored row versions.
    pub fn row_marks(&self) -> &RowMarks {
        &self.marks
    }
    pub fn ssi(&self) -> &SsiTracker {
        &self.ssi
    }
    pub fn is_read_only(&self) -> bool {
        self.options.read_only || self.container.is_read_only()
    }
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    /// The oldest transaction id of the file: what a new database's `datfrozenxid` is, and the id
    /// before which the commit log says nothing (PG `oldestClogXid`).
    pub fn oldest_xid(&self) -> u64 {
        self.oldest_xid
    }

    /// A new version for attributes of a composite type (PG `GetNextAttributeVersion`): above `above`, the
    /// durable end of the commit log and every version this file gave out, committed or not.
    pub fn next_attribute_version(&self, above: u64) -> Result<u64> {
        // No count of versions gets this far: it was written into the catalog by hand (PG `elog`).
        if above > i64::MAX as u64 {
            return Err(PgError::internal("version of attribute is not increasing"));
        }
        let stored = match self.attribute_version.load(Ordering::SeqCst) {
            0 => directory::attribute_version(&self.container.snapshot().directory())?.unwrap_or(0),
            _ => 0,
        };
        let floor = stored.max(above).max(self.container.commit_position());
        let next = |last: u64| last.max(floor) + 1;
        let last = self.attribute_version.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| Some(next(last)));
        Ok(next(last.unwrap_or_else(|last| last)))
    }

    /// Before a commit ends: keep the versions given out from being given again after a crash.
    pub(crate) fn store_attribute_version(&self, dir: &mut dyn pgarbor_common::KvWrite) -> Result<()> {
        match self.attribute_version.load(Ordering::SeqCst) {
            0 => Ok(()),
            last => directory::raise_attribute_version(dir, last),
        }
    }

    /// Next in-process transaction id.
    pub fn next_txn_id(&self) -> TxnId {
        TxnId(self.next_txn.fetch_add(1, Ordering::SeqCst))
    }
    /// The id `next_txn_id` would hand out next (PG `ReadNextFullTransactionId`); nothing is allocated.
    pub fn peek_next_txn_id(&self) -> u64 {
        self.next_txn.load(Ordering::SeqCst)
    }

    fn load_branch_record_cached(&self, snapshot: &Snapshot, branch: &BranchId) -> Result<BranchRecord> {
        let seq = snapshot.commit_seq();
        if let Some((cached_seq, rec)) = self.branch_cache.read().unwrap_or_else(|e| e.into_inner()).as_ref()
            && *cached_seq == seq
            && rec.id == *branch
        {
            return Ok(rec.clone());
        }
        let dir = snapshot.directory();
        let record = match directory::load_record(&dir, branch)? {
            Some(r) => r,
            None => return Err(pgarbor_branches::error::branch_id_not_found(branch)),
        };
        if let Ok(mut slot) = self.branch_cache.try_write() {
            let replace = slot.as_ref().is_none_or(|(cached_seq, _)| seq >= *cached_seq);
            if replace {
                *slot = Some((seq, record.clone()));
            }
        }
        Ok(record)
    }

    /// Branch metadata `(name, generation)` for `Txn::prepare` without opening database `TreeSnapshot`s.
    pub(crate) fn branch_info(&self, branch: &BranchId, database: Oid) -> Result<(String, u64)> {
        let snapshot = self.container.snapshot();
        let record = self.load_branch_record_cached(&snapshot, branch)?;
        if !record.is_active() {
            return Err(pgarbor_branches::error::branch_deleted(&record.name, &record.id));
        }
        if record.database_root(database).is_none() {
            return Err(error::database_not_in_branch(database, &record.name));
        }
        Ok((record.name, record.generation))
    }

    /// Latest committed head of one database of a branch (module docs).
    pub fn enable_history_reclaim(&self) {
        if !self.has_history_reclaim.swap(true, Ordering::SeqCst) {
            let cutoff = self.container.commit_seq().0.saturating_add(1);
            self.pre_reclaim_cutoff.store(cutoff, Ordering::SeqCst);
        }
    }

    pub fn has_active_pre_reclaim_snapshot(&self) -> bool {
        let cutoff = self.pre_reclaim_cutoff.load(Ordering::SeqCst);
        if cutoff == 0 {
            return false;
        }
        if cutoff == u64::MAX {
            // Concurrent `enable_history_reclaim` has flipped the flag but not stored `cutoff` yet.
            return self.container.pins().oldest().is_some();
        }
        if self.container.pins().oldest().is_some_and(|oldest| oldest.0 < cutoff) {
            return true;
        }
        // All pre-reclaim snapshots have exited; drop the fence so future snapshots at `cutoff - 1`
        // (with RootPinGuards) do not spuriously skip reclaim.
        let _ = self.pre_reclaim_cutoff.compare_exchange(cutoff, 0, Ordering::SeqCst, Ordering::SeqCst);
        false
    }

    /// When `FEATURE_HISTORY_RECLAIM` is active (or any reclaim operation has started), atomically
    /// reads the snapshot and pins its `PageId` roots under
    /// [`pgarbor_storage::gc::ReclaimCoordinator`] (C1). While hole punching is impossible,
    /// skips the global `reclaim.gate` mutex, `fstat()`, and root-pin allocation.
    pub fn branch_head(&self, branch: &BranchId, database: Oid) -> Result<BranchHead> {
        if !self.has_history_reclaim.load(Ordering::SeqCst) {
            let snapshot = self.container.snapshot();
            return self.branch_head_on(snapshot, branch, database);
        }
        self.branch_head_pinned(branch, database)
    }

    /// [`Engine::branch_head`] reusing an already-acquired `Snapshot` when reclaim pinning is inactive.
    pub(crate) fn branch_head_on(&self, snapshot: Snapshot, branch: &BranchId, database: Oid) -> Result<BranchHead> {
        if !self.has_history_reclaim.load(Ordering::SeqCst) {
            let has_flag = (snapshot.superblock().feature_flags
                & pgarbor_storage::format::FEATURE_HISTORY_RECLAIM)
                != 0;
            if has_flag {
                self.enable_history_reclaim();
            } else {
                let record = self.load_branch_record_cached(&snapshot, branch)?;
                if !record.is_active() {
                    return Err(pgarbor_branches::error::branch_deleted(&record.name, &record.id));
                }
                let root = record
                    .database_root(database)
                    .ok_or_else(|| error::database_not_in_branch(database, &record.name))?;
                let tree = snapshot.tree(root)?;
                let shared = match record.database_root(SHARED_DATABASE_OID) {
                    Some(shared_root) if database != SHARED_DATABASE_OID => Some(snapshot.tree(shared_root)?),
                    _ => None,
                };
                if !self.has_history_reclaim.load(Ordering::SeqCst) {
                    return Ok(BranchHead { snapshot, record, tree, shared, pin: None });
                }
            }
        }
        self.branch_head_pinned(branch, database)
    }

    fn branch_head_pinned(&self, branch: &BranchId, database: Oid) -> Result<BranchHead> {
        let extract = |snapshot: &Snapshot| -> Result<(BranchRecord, TreeSnapshot, Option<TreeSnapshot>)> {
            let dir = snapshot.directory();
            let record = match directory::load_record(&dir, branch)? {
                Some(r) => r,
                None => return Err(pgarbor_branches::error::branch_id_not_found(branch)),
            };
            if !record.is_active() {
                return Err(pgarbor_branches::error::branch_deleted(&record.name, &record.id));
            }
            let root = record
                .database_root(database)
                .ok_or_else(|| error::database_not_in_branch(database, &record.name))?;
            let tree = snapshot.tree(root)?;
            let shared = match record.database_root(SHARED_DATABASE_OID) {
                Some(shared_root) if database != SHARED_DATABASE_OID => Some(snapshot.tree(shared_root)?),
                _ => None,
            };
            Ok((record, tree, shared))
        };
        let (snapshot, pin, (record, tree, shared)) = self.reclaim.read_and_pin(&self.container, |snapshot| {
            let (record, tree, shared) = extract(snapshot)?;
            let roots = record.database_root_ids();
            Ok((roots, (record, tree, shared)))
        })?;
        Ok(BranchHead { snapshot, record, tree, shared, pin: Some(Arc::new(pin)) })
    }

    /// Bind a new session: closed engine → FATAL 57P01 `terminating connection due to
    /// administrator command`; resolve `req.branch` (active only); v1: `req.database_oid` must have
    /// a root in the branch (`database_not_in_branch`); `sessions.register(..)`.
    pub fn attach_session(self: &Arc<Self>, req: &SessionRequest) -> Result<SessionHandle> {
        self.attach_session_avoiding(req, &[])
    }

    /// [`Engine::attach_session`] that gives the session a session number in `avoid_numbers` only
    /// when no other is free.
    pub fn attach_session_avoiding(self: &Arc<Self>, req: &SessionRequest, avoid_numbers: &[i32]) -> Result<SessionHandle> {
        if self.is_closed() {
            return Err(error::terminated_by_administrator());
        }
        let rec = self.branches.get(&req.branch)?;
        if rec.database_root(req.database_oid).is_none() {
            return Err(error::database_not_in_branch(req.database_oid, &rec.name));
        }
        let shared = self.sessions.register(rec.id, &rec.name, req, self.options.max_sessions, avoid_numbers, now_unix_ms())?;
        if !req.internal {
            // The counts of a session are those of its database on its branch.
            pgarbor_common::relstats::TxnStats::new(Arc::clone(&self.stats), (rec.id, req.database_oid))
                .server()
                .session_started((rec.id, req.database_oid), shared.id.0);
        }
        let handle = SessionHandle { engine: Arc::clone(self), shared };
        // Registration waits out a drop of the database: look again (PG `InitPostgres`). Dropping
        // the handle unregisters the session.
        if self.branches.get(&BranchRef::Id(rec.id))?.database_root(req.database_oid).is_none() {
            return Err(PgError::new(SqlState::INVALID_CATALOG_NAME, format!("database \"{}\" does not exist", req.database_name))
                .with_detail("It seems to have just been dropped or renamed.")
                .with_severity(Severity::Fatal));
        }
        Ok(handle)
    }

    /// Start a transaction in `session`.
    pub fn begin(self: &Arc<Self>, session: &SessionHandle, opts: &TxnOptions) -> Result<Txn> {
        Txn::begin(Arc::clone(self), Arc::clone(&session.shared), opts)
    }

    /// Create a branch, persisting the source's sequence state first (module docs).
    pub fn create_branch(&self, name: &str, source: &CreateSource, opts: &CreateOptions) -> Result<BranchRecord> {
        let source_ref: &BranchRef = match source {
            CreateSource::Branch(b) => b,
            CreateSource::Snapshot { branch, .. } => branch,
            CreateSource::ForkPoint(b) => b,
        };
        let flush = matches!(source, CreateSource::Branch(_)).then_some(source_ref);
        let flush: Vec<&BranchRef> = flush.into_iter().collect();
        let mut seqs = self.sequences.lock_entries();
        self.write_flushed(&mut seqs, &flush, |dir, ctx| ops::create(dir, ctx, name, source, opts))
    }

    /// One directory write that first stores the visible sequence state of the `flush` branches
    /// (see `sequence::store`), so whatever `f` copies or retires holds exactly what a reader
    /// sees. `seqs` is taken BEFORE the container writer. A failing `f` discards the whole write.
    fn write_flushed<T>(
        &self,
        seqs: &mut SeqEntries,
        flush: &[&BranchRef],
        f: impl FnOnce(&mut dyn KvWrite, &OpCtx) -> Result<T>,
    ) -> Result<T> {
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        let mut flushed = Vec::new();
        for branch in flush {
            let dir = w.directory_root();
            let id = directory::resolve(&w.tree(dir), branch)?.id;
            SequenceStore::flush_branch(seqs, &mut w, &ctx, &id)?;
            flushed.push(id);
        }
        let dir = w.directory_root();
        let (value, new_dir) = {
            let mut t = w.tree(dir);
            let value = f(&mut t, &ctx)?;
            (value, t.root())
        };
        w.set_directory_root(new_dir);
        let committed = w.commit();
        // After a commit attempt the cached reservations can no longer be trusted.
        for id in &flushed {
            SequenceStore::forget_entries(seqs, id);
        }
        committed?;
        Ok(value)
    }

    /// Named snapshot of a branch head, including its visible sequence state.
    pub fn create_snapshot(&self, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
        let mut seqs = self.sequences.lock_entries();
        self.write_flushed(&mut seqs, &[branch], |dir, ctx| history::create_snapshot(dir, ctx, branch, label))
    }

    /// Store the visible sequence state of `branch` before its head is copied to another file.
    /// A nextval racing with the copy can only make the copy skip values, never repeat one.
    fn flush_for_copy(&self, branch: &BranchRef) -> Result<()> {
        if self.is_read_only() {
            return Ok(());
        }
        let mut seqs = self.sequences.lock_entries();
        let id = self.branches.get(branch)?.id;
        if !seqs.keys().any(|k| k.branch == id) {
            return Ok(());
        }
        self.write_flushed(&mut seqs, &[&BranchRef::Id(id)], |_, _| Ok(()))
    }

    /// Write a branch into a standalone file, keeping the source.
    pub fn export_branch(&self, branch: &BranchRef, dest: &Path, opts: &DetachOptions) -> Result<DetachReport> {
        self.flush_for_copy(branch)?;
        self.branches.export(branch, dest, opts)
    }

    /// Detach a branch into a standalone file.
    pub fn detach_branch(&self, branch: &BranchRef, dest: &Path, opts: &DetachOptions) -> Result<DetachReport> {
        self.flush_for_copy(branch)?;
        self.branches.detach(branch, dest, opts)
    }

    /// Other sessions on `rec`'s branch that are not already terminating.
    fn live_sessions_on(&self, rec: &BranchRecord, admin: &BranchAdminOptions) -> Vec<Arc<SessionShared>> {
        self.sessions.stop_autovacuum(&rec.id, None);
        self.sessions
            .on_branch(&rec.id, admin.caller)
            .into_iter()
            .filter(|s| !s.interrupts.is_terminating())
            .collect()
    }

    /// Non-forced: fail with 55006 when other live sessions exist.
    fn check_branch_idle(&self, rec: &BranchRecord, admin: &BranchAdminOptions) -> Result<Vec<Arc<SessionShared>>> {
        let others = self.live_sessions_on(rec, admin);
        if !others.is_empty() && !admin.force {
            return Err(error::branch_in_use(&rec.name, others.len()));
        }
        Ok(others)
    }

    /// Forced: terminate the sessions and wake their lock waits. Nothing waits for them.
    pub(crate) fn terminate_sessions(&self, sessions: &[Arc<SessionShared>]) {
        for s in sessions {
            s.interrupts.request_terminate();
            // A failed wake only delays the waiter noticing the flag until its next poll.
            let _ = self.locks.wake(s.id);
        }
    }

    fn forget_branch_caches(&self, seqs: &mut SeqEntries, id: &BranchId) {
        SequenceStore::forget_entries(seqs, id);
        self.alloc.forget_branch(id);
        self.marks.forget_branch(id);
    }

    /// Rename (module docs).
    pub fn rename_branch(&self, branch: &BranchRef, new_name: &str) -> Result<BranchRecord> {
        let rec = self.branches.rename(branch, new_name)?;
        for s in self.sessions.on_branch(&rec.id, None) {
            *s.branch_name.lock().unwrap_or_else(|e| e.into_inner()) = rec.name.clone();
        }
        Ok(rec)
    }

    /// Delete with session checks (module docs).
    pub fn delete_branch(&self, branch: &BranchRef, opts: &DeleteOptions, admin: &BranchAdminOptions) -> Result<BranchRecord> {
        let rec = self.branches.get(branch)?;
        let others = self.check_branch_idle(&rec, admin)?;
        // Terminate only after the delete succeeded, so a refused delete (e.g. the default
        // branch) does not kill anyone; commits of those sessions fail the generation guard.
        let by_id = BranchRef::Id(rec.id);
        // The guard is held until the caches are gone, so no nextval sees a half-deleted state.
        let mut seqs = self.sequences.lock_entries();
        let tomb = self.write_flushed(&mut seqs, &[&by_id], |dir, ctx| ops::delete(dir, ctx, &by_id, opts))?;
        self.terminate_sessions(&others);
        self.forget_branch_caches(&mut seqs, &rec.id);
        drop(seqs);
        self.invalidate_logical_branch(rec.id, crate::logical_slots::SlotInvalidationCause::BranchDeleted);
        Ok(tomb)
    }

    /// Reset with session checks (module docs).
    pub fn reset_branch(
        &self,
        branch: &BranchRef,
        target: &ResetTarget,
        opts: &ResetOptions,
        admin: &BranchAdminOptions,
    ) -> Result<ResetReport> {
        let rec = self.branches.get(branch)?;
        let others = self.check_branch_idle(&rec, admin)?;
        let by_id = BranchRef::Id(rec.id);
        // Flushed: this branch (for a recovery snapshot) and a live branch being reset to.
        let mut flush = vec![by_id.clone()];
        match target {
            ResetTarget::Branch(other) => flush.push(other.clone()),
            // A missing or deleted parent is reported by the reset itself.
            ResetTarget::Parent => {
                if let Some(parent) = rec.parent.map(BranchRef::Id).filter(|p| self.branches.get(p).is_ok()) {
                    flush.push(parent);
                }
            }
            ResetTarget::Snapshot(_) | ResetTarget::ForkPoint => {}
        }
        let flush: Vec<&BranchRef> = flush.iter().collect();
        let mut seqs = self.sequences.lock_entries();
        let report = self.write_flushed(&mut seqs, &flush, |dir, ctx| history::reset(dir, ctx, &by_id, target, opts))?;
        self.terminate_sessions(&others);
        self.forget_branch_caches(&mut seqs, &rec.id);
        drop(seqs);
        self.invalidate_logical_branch(rec.id, crate::logical_slots::SlotInvalidationCause::BranchReset);
        Ok(report)
    }

    /// Restore a retained deleted branch, then forget caches of that id.
    pub fn restore_branch(&self, id: &BranchId, new_name: Option<&str>) -> Result<BranchRecord> {
        let rec = self.branches.restore(id, new_name)?;
        self.forget_branch_caches(&mut self.sequences.lock_entries(), id);
        Ok(rec)
    }

    /// Purge tombstones (no session can be bound to a deleted branch, so no check is needed).
    pub fn purge_deleted(&self, filter: &PurgeFilter) -> Result<Vec<BranchId>> {
        let purged = self.branches.purge_deleted(filter)?;
        for &id in &purged {
            self.invalidate_logical_branch(id, crate::logical_slots::SlotInvalidationCause::BranchDeleted);
        }
        Ok(purged)
    }

    /// Compact the file (module docs). Excludes concurrent reclaim passes and invalidates any
    /// staged reclaim candidate set.
    pub fn compact(&self, opts: &CompactOptions) -> Result<CompactReport> {
        use pgarbor_storage::backup::{META_BACKUP_IDENTITY, SourceIdentity, WriterEntry, WriterId};
        let _maint = self.reclaim.lock_maintenance();
        self.reclaim.clear_candidates();
        let report = match self.branches.compact(opts) {
            Ok(r) => r,
            Err(e) => {
                if self.options.micro_wal && !self.is_read_only() && !self.container.has_wal() && !self.container.is_poisoned()
                    && let Ok(cur_gen) = pgarbor_storage::wal::read_directory_page_generation(&self.container.snapshot())
                {
                    let _ = self.container.create_and_attach_wal(cur_gen);
                }
                return Err(e);
            }
        };
        let snap = self.container.snapshot();
        let (db_uuid, file_id) = (snap.db_uuid(), snap.pager().file().identity().ok());
        drop(snap);
        // Bump Mfile_identity (if active), Mbackup_identity, and Mpage_generation with one counter.
        let (next_gen, _) = self.branches.write(|dir, ctx| {
            let mut ident = directory::file_identity(dir)?;
            let mut bkp = match dir.get(META_BACKUP_IDENTITY)? {
                Some(b) => serde_json::from_slice::<SourceIdentity>(&b).map_err(|e| pgarbor_storage::error::corrupt(format!("bad backup identity metadata: {e}")))?,
                None => SourceIdentity { db_uuid, page_generation: 0, writer_id: WriterId::ZERO, commit_seq: ctx.commit_seq.0, lineage: Vec::new() },
            };
            let repl_gen = match dir.get(b"Mpage_generation")? {
                Some(v) => u64::from_le_bytes(<[u8; 8]>::try_from(v.as_slice()).map_err(|_| PgError::corruption("malformed Mpage_generation"))?),
                None => 0,
            };
            let next_gen = ident.as_ref().map_or(0, |r| r.page_generation).max(bkp.page_generation).max(repl_gen)
                .checked_add(1).ok_or_else(|| PgError::internal("page generation counter overflow"))?;
            if let Some(ref mut id) = ident {
                id.page_generation = next_gen;
                if let Some((dev, ino)) = file_id { (id.dev, id.ino) = (dev, ino); }
                directory::store_file_identity(dir, id)?;
            }
            let w = WriterId::random();
            (bkp.db_uuid, bkp.page_generation, bkp.writer_id, bkp.commit_seq) = (db_uuid, next_gen, w, ctx.commit_seq.0);
            bkp.lineage = vec![WriterEntry { writer_id: w, start_commit_seq: ctx.commit_seq.0, end_commit_seq: ctx.commit_seq.0 }];
            dir.put(META_BACKUP_IDENTITY, &serde_json::to_vec(&bkp).map_err(|e| PgError::internal(format!("failed to encode backup identity: {e}")))?)?;
            dir.put(b"Mpage_generation", &next_gen.to_le_bytes())?; Ok(next_gen)
        })?;
        if self.options.micro_wal && !self.is_read_only() { self.container.create_and_attach_wal(next_gen)?; }
        Ok(report)
    }

    /// Coordinator for atomic root-carrying pins and online mark-and-sweep reclaim (C1/C5/C6).
    pub fn reclaim_coordinator(&self) -> &pgarbor_storage::gc::ReclaimCoordinator {
        &self.reclaim
    }

    /// Probe whether the underlying filesystem supports hole punching without touching live data.
    pub fn supports_punch_hole(&self) -> bool {
        pgarbor_storage::gc::probe_punch_hole(&self.container)
    }

    /// Record the current file's `(dev, ino)` identity and page generation in directory metadata.
    pub fn record_file_identity(&self) -> Result<history::FileIdentityRecord> {
        let mut w = self.container.begin_write()?;
        let (dev, ino) = self.container.snapshot().pager().file().identity()
            .map_err(|e| pgarbor_storage::error::read_failed(self.container.path(), &e))?;
        let dir = w.directory_root();
        let (rec, new_dir) = {
            let mut t = w.tree(dir);
            let prev_gen = pgarbor_storage::wal::read_page_generation_kv(&t)?;
            let rec = history::FileIdentityRecord { dev, ino, page_generation: prev_gen.max(1) };
            directory::store_file_identity(&mut t, &rec)?;
            (rec, t.root())
        };
        w.set_directory_root(new_dir);
        w.set_wal_page_generation(rec.page_generation);
        w.commit()?;
        Ok(rec)
    }

    /// Atomically snapshot a branch's current head into the `(branch, commit_seq)` history index,
    /// marking the file with `FEATURE_HISTORY_RECLAIM`.
    pub fn record_history_entry(&self, branch: &BranchId, clock_us: u64) -> Result<history::HistoryEntry> {
        self.enable_history_reclaim();
        let mut w = self.container.begin_write()?;
        let commit_seq = w.commit_seq();
        let dir = w.directory_root();
        let (entry, new_dir) = {
            let mut t = w.tree(dir);
            let rec = directory::load_record(&t, branch)?
                .ok_or_else(|| pgarbor_branches::error::branch_id_not_found(branch))?;
            if !rec.is_active() {
                return Err(pgarbor_branches::error::branch_deleted(&rec.name, &rec.id));
            }
            let entry = history::record_history_commit(
                &mut t,
                &rec.id,
                commit_seq,
                clock_us,
                rec.data_root,
                &rec.extra_databases,
            )?;
            (entry, t.root())
        };
        w.require_feature(pgarbor_storage::format::FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        w.commit()?;
        Ok(entry)
    }

    /// Create a branch at a historical timestamp or LSN under the writer lock (so concurrent
    /// history trimming cannot race between lookup and branch creation).
    pub fn create_branch_at(
        &self,
        name: &str,
        source_branch: &BranchRef,
        target: &history::HistoryTarget,
        opts: &CreateOptions,
    ) -> Result<(BranchRecord, history::HistoryEntry)> {
        self.enable_history_reclaim();
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        let dir = w.directory_root();
        let (res, new_dir) = {
            let mut t = w.tree(dir);
            let res = history::create_branch_at(&mut t, &ctx, name, source_branch, target, opts)?;
            (res, t.root())
        };
        w.require_feature(pgarbor_storage::format::FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        w.commit()?;
        Ok(res)
    }

    /// Reset a branch to a historical timestamp or LSN under the writer lock, keeping the old
    /// head when `opts.recovery_snapshot` is set.
    pub fn reset_branch_at(
        &self,
        branch: &BranchRef,
        target: &history::HistoryTarget,
        opts: &ResetOptions,
        admin: &BranchAdminOptions,
        clock_us: u64,
    ) -> Result<(ResetReport, history::HistoryEntry)> {
        let rec = self.branches.get(branch)?;
        let others = self.check_branch_idle(&rec, admin)?;
        let by_id = BranchRef::Id(rec.id);
        let mut seqs = self.sequences.lock_entries();
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        // Flush pending sequence state into the branch head before recording a recovery snapshot.
        SequenceStore::flush_branch(&seqs, &mut w, &ctx, &rec.id)?;
        let dir = w.directory_root();
        let (res, new_dir) = {
            let mut t = w.tree(dir);
            let res = history::reset_at(&mut t, &ctx, &by_id, target, opts, clock_us)?;
            (res, t.root())
        };
        self.enable_history_reclaim();
        w.require_feature(pgarbor_storage::format::FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        let committed = w.commit();
        if committed.is_err() {
            SequenceStore::forget_entries(&mut seqs, &rec.id);
            committed?;
        }
        self.terminate_sessions(&others);
        self.forget_branch_caches(&mut seqs, &rec.id);
        drop(seqs);
        self.invalidate_logical_branch(rec.id, crate::logical_slots::SlotInvalidationCause::BranchReset);
        Ok(res)
    }

    /// Apply retention policy (`history_window` 24h, `history_size` 1 GiB, strict 10-min floor).
    pub fn trim_history(
        &self,
        policy: &history::HistoryPolicy,
        now_us: u64,
        estimated_history_bytes: u64,
        disk_pressure: bool,
    ) -> Result<history::TrimHistoryReport> {
        let (rep, _) = self.branches.write(|dir, _| {
            history::trim_history(dir, policy, now_us, estimated_history_bytes, disk_pressure)
        })?;
        Ok(rep)
    }

    /// Emergency `history purge --before T` (bypasses the 10-minute floor with a warning).
    pub fn purge_history_before(
        &self,
        branch: Option<&BranchId>,
        before_time_us: u64,
        now_us: u64,
    ) -> Result<history::PurgeHistoryReport> {
        let (rep, _) = self.branches.write(|dir, _| {
            history::purge_history_before(dir, branch, before_time_us, now_us)
        })?;
        Ok(rep)
    }

    /// Run mark-and-sweep reclaim in report-only mode and verify candidates against `doctor`.
    pub fn reclaim_report(&self, now_us: u64) -> Result<pgarbor_storage::gc::ReclaimReport> {
        if self.container.has_pending_durable() {
            self.container.flush_durable()?;
        }
        self.enable_history_reclaim();
        let page_generation = directory::file_identity(&self.container.snapshot().directory())?
            .map_or(0, |r| r.page_generation);
        let cfg = pgarbor_storage::gc::ReclaimConfig {
            mode: pgarbor_storage::gc::ReclaimMode::ReportOnly,
            page_generation,
            ..Default::default()
        };
        pgarbor_storage::gc::reclaim_run(
            &self.container,
            &pgarbor_branches::BranchRootResolver,
            &self.reclaim,
            &cfg,
            now_us,
        )
    }

    /// Run mark-and-sweep reclaim in punch mode (enforces 10-min grace, file identity, page
    /// generation, `FEATURE_HISTORY_RECLAIM`, and mutual exclusion with `compact`).
    pub fn reclaim_punch(&self, now_us: u64) -> Result<pgarbor_storage::gc::ReclaimReport> {
        if self.container.has_pending_durable() {
            self.container.flush_durable()?;
        }
        self.enable_history_reclaim();
        if self.has_active_pre_reclaim_snapshot() {
            let sb = self.container.superblock();
            return Ok(pgarbor_storage::gc::ReclaimReport {
                mode: pgarbor_storage::gc::ReclaimMode::Punch,
                commit_seq: sb.commit_seq,
                page_count: sb.page_count,
                reachable_pages: 0,
                candidate_pages: 0,
                punched_pages: 0,
                punched_bytes: 0,
                grace_remaining_us: 0,
                punch_supported: true,
                skipped_reason: Some("pre-reclaim snapshot still active".to_string()),
                doctor_comparison: None,
                apparent_size_bytes: 0,
                apparent_size_warning: None,
            });
        }
        let page_generation = directory::file_identity(&self.container.snapshot().directory())?
            .map_or(0, |r| r.page_generation);
        let cfg = pgarbor_storage::gc::ReclaimConfig {
            mode: pgarbor_storage::gc::ReclaimMode::Punch,
            page_generation,
            ..Default::default()
        };
        pgarbor_storage::gc::reclaim_run(
            &self.container,
            &pgarbor_branches::BranchRootResolver,
            &self.reclaim,
            &cfg,
            now_us,
        )
    }

    /// `pg_cancel_backend(pid)`: request cancel + wake; false when no such session.
    pub fn cancel_backend(&self, pid: SessionId) -> Result<bool> {
        match self.sessions.get(pid) {
            Some(s) => {
                s.interrupts.request_cancel();
                let _ = self.locks.wake(pid);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Whether a session with this id is open.
    pub fn has_session(&self, pid: SessionId) -> bool {
        self.sessions.get(pid).is_some()
    }

    /// `pg_log_backend_memory_contexts(pid)`; false when no such session or live auxiliary process.
    pub fn request_memory_log(&self, pid: SessionId) -> bool {
        if self.sessions.get(pid).inspect(|s| s.interrupts.request_memory_log()).is_some() {
            return true;
        }
        self.checkpointer.info().is_some_and(|(cp_pid, _)| cp_pid == pid.0)
    }

    /// `pg_terminate_backend(pid)`: request terminate + wake; false when no such session.
    pub fn terminate_backend(&self, pid: SessionId) -> Result<bool> {
        match self.sessions.get(pid) {
            Some(s) => {
                s.interrupts.request_terminate();
                let _ = self.locks.wake(pid);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Wire CancelRequest (pid + secret): `sessions.cancel_with_key`, then `locks.wake` on success.
    pub fn cancel_request(&self, pid: i32, secret: &[u8]) -> Result<bool> {
        let ok = self.sessions.cancel_with_key(pid, secret)?;
        if ok {
            let _ = self.locks.wake(SessionId(pid));
        }
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_storage::{MemVfs, SyncMode};

    fn opts() -> EngineOptions {
        EngineOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..Default::default() }
    }

    fn engine() -> Arc<Engine> {
        Engine::create(Path::new("/t/test.pga"), &opts()).unwrap()
    }

    const DB: Oid = pgarbor_branches::POSTGRES_DATABASE_OID;

    #[test]
    fn create_then_open_same_vfs() {
        let o = opts();
        let p = Path::new("/t/a.pga");
        let e = Engine::create(p, &o).unwrap();
        e.create_branch("feature", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        e.close().unwrap();
        drop(e);
        let e2 = Engine::open(p, &o).unwrap();
        assert!(e2.branches().get(&BranchRef::name("main")).is_ok());
        assert!(e2.branches().get(&BranchRef::name("feature")).is_ok());
    }

    #[test]
    fn transaction_outliving_a_forced_reset_cannot_write_sequences() {
        use crate::sequence::{state::SequenceParams, store};
        let e = engine();
        let req = SessionRequest {
            branch: BranchRef::name("main"),
            database_oid: DB,
            database_name: "postgres".into(),
            user: "postgres".into(),
            authenticated_role: 10,
            application_name: String::new(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            tls: None,
            cancel_key_len: 4,
            internal: false,
            autovacuum: false,
        };
        let session = e.attach_session(&req).unwrap();
        let params = SequenceParams {
            name: "s".into(),
            increment: 1,
            min_value: 1,
            max_value: 10,
            start: 1,
            cache: 1,
            cycle: false,
        };
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        store::create(&mut txn, 16384, &params).unwrap();
        txn.commit().unwrap();
        e.create_snapshot(&BranchRef::name("main"), "new").unwrap();

        let mut stale = e.begin(&session, &TxnOptions::default()).unwrap();
        let force = BranchAdminOptions { force: true, ..Default::default() };
        let target = ResetTarget::Snapshot("new".into());
        e.reset_branch(&BranchRef::name("main"), &target, &ResetOptions::default(), &force).unwrap();
        let head = |e: &Engine| e.branches().get(&BranchRef::name("main")).unwrap().data_root;
        let before = head(&e);
        let err = store::nextval(&mut stale, 16384, &params).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(head(&e), before);
    }

    #[test]
    fn a_database_operation_alone_is_committed() {
        const OTHER: Oid = 16400;
        let e = engine();
        let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let root = |e: &Engine| e.branches().get(&BranchRef::name("main")).unwrap().database_root(OTHER);

        for source in [crate::txn::DatabaseSource::Copy(DB), crate::txn::DatabaseSource::Fresh(Default::default())] {
            let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
            txn.create_database(OTHER, source).unwrap();
            let outcome = txn.commit().unwrap();
            assert!(matches!(outcome, crate::CommitOutcome::Committed { seq: Some(_) }), "{outcome:?}");
            assert!(root(&e).is_some(), "the database was not created");

            let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
            txn.drop_database(OTHER, "other", false).unwrap();
            txn.commit().unwrap();
            assert!(root(&e).is_none(), "the database was not dropped");
        }
    }

    #[test]
    fn a_database_operation_is_refused_in_a_subtransaction() {
        const OTHER: Oid = 16400;
        let e = engine();
        let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.create_database(OTHER, crate::txn::DatabaseSource::Copy(DB)).unwrap();
        txn.commit().unwrap();
        let mut req = SessionRequest::embedded("main");
        req.database_oid = OTHER;
        req.database_name = "other".into();

        let block = TxnOptions { kind: crate::TxnKind::Explicit, ..Default::default() };
        let mut txn = e.begin(&session, &block).unwrap();
        txn.savepoint("s").unwrap();
        let err = txn.create_database(16401, crate::txn::DatabaseSource::Copy(DB)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "25001");
        assert_eq!(err.message, "CREATE DATABASE cannot run inside a subtransaction");
        let other = e.attach_session(&req).unwrap();
        let err = txn.drop_database(OTHER, "other", true).unwrap_err();
        assert_eq!(err.sqlstate.code(), "25001");
        assert_eq!(err.message, "DROP DATABASE cannot run inside a subtransaction");
        // Refused before anything happened: the session lives and the gate is open.
        assert!(!other.interrupts().is_terminating());
        drop(e.attach_session(&req).unwrap());

        // Once the savepoint is gone the transaction can queue operations again.
        txn.release_savepoint("s").unwrap();
        txn.create_database(16401, crate::txn::DatabaseSource::Fresh(Default::default())).unwrap();
        txn.rollback().unwrap();
    }

    #[test]
    fn a_failed_database_operation_keeps_the_earlier_ones_closed() {
        const OTHER: Oid = 16400;
        let e = engine();
        let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.create_database(OTHER, crate::txn::DatabaseSource::Copy(DB)).unwrap();
        txn.commit().unwrap();
        let mut req = SessionRequest::embedded("main");
        req.database_oid = OTHER;
        req.database_name = "other".into();
        let _busy = e.attach_session(&req).unwrap();

        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.create_database(16401, crate::txn::DatabaseSource::Copy(DB)).unwrap();
        let err = txn.drop_database(OTHER, "other", false).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55006");
        let err = txn.create_database(16402, crate::txn::DatabaseSource::Copy(OTHER)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55006");
        // The failed operations gave their gates back.
        drop(e.attach_session(&req).unwrap());

        let (sent, attached) = std::sync::mpsc::channel();
        let engine = Arc::clone(&e);
        let thread = std::thread::spawn(move || {
            sent.send(engine.attach_session(&SessionRequest::embedded("main")).map(drop)).unwrap();
        });
        // The template of the queued copy is still closed.
        assert!(attached.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "attached during the copy");
        txn.rollback().unwrap();
        attached.recv().unwrap().unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn a_drop_admits_no_new_session_until_it_ends() {
        const DROPPED: Oid = 16400;
        let e = engine();
        let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
        txn.create_database(DROPPED, crate::txn::DatabaseSource::Copy(DB)).unwrap();
        txn.commit().unwrap();

        for commit in [false, true] {
            let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
            txn.drop_database(DROPPED, "doomed", false).unwrap();
            let (sent, attached) = std::sync::mpsc::channel();
            let engine = Arc::clone(&e);
            let thread = std::thread::spawn(move || {
                let mut req = SessionRequest::embedded("main");
                req.database_oid = DROPPED;
                req.database_name = "doomed".into();
                sent.send(engine.attach_session(&req).map(drop)).unwrap();
            });
            assert!(attached.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "attached during the drop");
            if commit {
                txn.commit().unwrap();
                let err = attached.recv().unwrap().unwrap_err();
                assert_eq!(err.sqlstate.code(), "3D000");
                assert_eq!(err.message, "database \"doomed\" does not exist");
            } else {
                txn.rollback().unwrap();
                attached.recv().unwrap().unwrap();
            }
            thread.join().unwrap();
        }
    }

    #[test]
    fn a_copy_admits_no_new_session_to_its_template_until_it_ends() {
        let e = engine();
        let session = e.attach_session(&SessionRequest::embedded("main")).unwrap();

        for (oid, commit) in [(16400, false), (16401, true)] {
            let mut txn = e.begin(&session, &TxnOptions::default()).unwrap();
            txn.create_database(oid, crate::txn::DatabaseSource::Copy(DB)).unwrap();
            let (sent, attached) = std::sync::mpsc::channel();
            let engine = Arc::clone(&e);
            let thread = std::thread::spawn(move || {
                sent.send(engine.attach_session(&SessionRequest::embedded("main")).map(drop)).unwrap();
            });
            assert!(attached.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "attached during the copy");
            if commit {
                txn.commit().unwrap();
            } else {
                txn.rollback().unwrap();
            }
            attached.recv().unwrap().unwrap();
            thread.join().unwrap();
        }
    }

    #[test]
    fn attach_unknown_branch() {
        let e = engine();
        let err = e.attach_session(&SessionRequest::embedded("nope")).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
    }

    #[test]
    fn attach_closed_engine() {
        let e = engine();
        e.close().unwrap();
        let err = e.attach_session(&SessionRequest::embedded("main")).unwrap_err();
        assert_eq!(err.sqlstate.code(), "57P01");
    }

    #[test]
    fn delete_with_other_session_is_55006() {
        let e = engine();
        e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        let _s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
        let err = e.delete_branch(&BranchRef::name("b"), &DeleteOptions::default(), &BranchAdminOptions::default()).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55006");
        assert_eq!(err.detail.as_deref(), Some("There is 1 other session using the branch."));
    }

    #[test]
    fn caller_is_excluded_from_count() {
        let e = engine();
        e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
        e.delete_branch(&BranchRef::name("b"), &DeleteOptions::default(), &BranchAdminOptions { force: false, caller: Some(s.id()) }).unwrap();
    }

    #[test]
    fn force_delete_terminates_session() {
        let e = engine();
        e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
        e.delete_branch(&BranchRef::name("b"), &DeleteOptions::default(), &BranchAdminOptions { force: true, caller: None }).unwrap();
        let err = s.interrupts().check().unwrap_err();
        assert_eq!((err.sqlstate.code(), err.severity), ("57P01", pgarbor_common::Severity::Fatal));
    }

    #[test]
    fn terminating_sessions_are_ignored() {
        let e = engine();
        e.create_branch("c", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        e.attach_session(&SessionRequest::embedded("c")).unwrap().interrupts().request_terminate();
        e.delete_branch(&BranchRef::name("c"), &DeleteOptions::default(), &BranchAdminOptions::default()).unwrap();
    }

    #[test]
    fn fresh_branch_head_equals_parent_root() {
        let e = engine();
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        let child = e.create_branch("f", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        let (h_main, h_child) = (e.branch_head(&main.id, DB).unwrap(), e.branch_head(&child.id, DB).unwrap());
        assert_eq!((h_main.tree.root(), h_child.record.id, h_child.snapshot.commit_seq()), (h_child.tree.root(), child.id, h_child.tree.snapshot().commit_seq()));
    }

    #[test]
    fn branch_head_errors() {
        let e = engine();
        let err = e.branch_head(&BranchId([9; 16]), DB).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        let err = e.branch_head(&main.id, 12345).unwrap_err();
        assert_eq!(err.sqlstate.code(), "3D000");
    }

    #[test]
    fn rename_refreshes_session_branch_name() {
        let e = engine();
        e.create_branch("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("b")).unwrap();
        e.rename_branch(&BranchRef::name("b"), "b2").unwrap();
        assert_eq!(s.shared().branch_name(), "b2");
    }

    #[test]
    fn cancel_unknown_backend_is_false() {
        let e = engine();
        assert!(!e.cancel_backend(SessionId(424242)).unwrap());
        assert!(!e.terminate_backend(SessionId(424242)).unwrap());
        assert!(!e.cancel_request(424242, &[1, 2, 3, 4]).unwrap());
    }

    #[test]
    fn cancel_and_terminate_backend() {
        let e = engine();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        assert!(e.cancel_backend(s.id()).unwrap());
        assert_eq!(s.interrupts().check().unwrap_err().sqlstate.code(), "57014");
        assert!(e.terminate_backend(s.id()).unwrap());
        assert_eq!(s.interrupts().check().unwrap_err().sqlstate.code(), "57P01");
    }

    #[test]
    fn request_memory_log_handles_sessions_and_unknown_pids() {
        let e = engine();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        assert!(e.request_memory_log(s.id()));
        assert!(!e.request_memory_log(SessionId(424242)));
        #[cfg(not(target_arch = "wasm32"))]
        {
            // In-memory engine does not spawn a checkpointer thread.
            assert!(e.checkpointer_info().is_none());
            assert!(!e.request_memory_log(SessionId(CHECKPOINTER_PID)));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn request_memory_log_accepts_live_checkpointer_pid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cp.pga");
        let e = Engine::create(&path, &EngineOptions { sync: SyncMode::Off, ..Default::default() }).unwrap();
        let (cp_pid, _) = e.checkpointer_info().expect("file-backed engine runs checkpointer");
        assert_eq!(cp_pid, CHECKPOINTER_PID);
        assert!(e.request_memory_log(SessionId(cp_pid)));
        assert!(!e.request_memory_log(SessionId(cp_pid - 10)));
        e.close().unwrap();
        assert!(!e.request_memory_log(SessionId(cp_pid)));
    }

    #[test]
    fn branch_cache_and_session_sync_override_stay_exact() {
        let e = engine();
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        assert_eq!(e.branch_info(&main.id, DB).unwrap(), (main.name.clone(), main.generation));
        // Second call hits branch_cache on the same CommitSeq.
        let h1 = e.branch_head(&main.id, DB).unwrap();
        let h2 = e.branch_head(&main.id, DB).unwrap();
        assert_eq!(h1.record.id, h2.record.id);
        assert_eq!(h1.record.generation, h2.record.generation);

        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        assert_eq!(e.session_synchronous_commit(s.id()), crate::durability::SynchronousCommit::On);
        assert!(!e.has_session_sync_override.load(Ordering::Acquire));
        e.set_session_synchronous_commit(s.id(), crate::durability::SynchronousCommit::Off);
        assert!(e.has_session_sync_override.load(Ordering::Acquire));
        assert_eq!(e.session_synchronous_commit(s.id()), crate::durability::SynchronousCommit::Off);
        e.clear_session_synchronous_commit(s.id());
        assert!(!e.has_session_sync_override.load(Ordering::Acquire));
        assert_eq!(e.session_synchronous_commit(s.id()), crate::durability::SynchronousCommit::On);
        assert!(e.flush_checkpoint_if_needed().is_ok());
    }

    #[test]
    fn pre_reclaim_snapshot_blocks_reclaim_punch_until_dropped() {
        let e = engine();
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        let head = e.branch_head(&main.id, DB).unwrap();
        assert!(head.pin.is_none());

        let skipped = e.reclaim_punch(1_000_000).unwrap();
        assert_eq!(skipped.skipped_reason.as_deref(), Some("pre-reclaim snapshot still active"));

        drop(head);
        assert!(!e.has_active_pre_reclaim_snapshot());
    }

    #[test]
    fn flush_logical_committed_excludes_prepared_xids() {
        use crate::logical_changes::{LogicalChangeKind::Message, OriginFilter::Any};
        let e = engine();
        let main = e.branches().get(&BranchRef::name("main")).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut opts = crate::logical_slots::CreateSlotOptions::new("s1", "pgoutput");
        (opts.temporary, opts.two_phase, opts.export_snapshot) = (true, true, false);
        e.logical_slots().create_slot_with_snapshot(&e, &s, &opts, e.logical_change_log(), Some(std::time::Duration::from_secs(1))).unwrap();
        let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(b"k", b"v").unwrap();
        let xid = txn.request_xid().0;
        e.record_logical_change(s.id(), main.id, DB, xid, None, Message { transactional: true, prefix: "p".into(), content: b"hello".to_vec() });
        txn.prepare_two_phase("g_log", 10, 4).unwrap();
        e.flush_logical_committed();
        assert!(e.logical_change_log().commits_since(main.id, DB, 0, Any).is_empty(), "prepared txn must not be flushed before COMMIT PREPARED");
        e.finish_prepared("g_log", true).unwrap();
        e.flush_logical_committed();
        assert_eq!(e.logical_change_log().commits_since(main.id, DB, 0, Any).len(), 1);
    }

    #[test]
    fn compact_bumps_all_page_generation_keys_atomically() {
        use pgarbor_common::KvRead;
        let e = engine();
        let read_u64 = || e.container().snapshot().directory().get(b"Mpage_generation").unwrap().map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()));
        let read_bkp = || pgarbor_storage::backup::read_source_identity(&e.container().snapshot()).unwrap();
        e.compact(&CompactOptions::default()).unwrap();
        e.compact(&CompactOptions::default()).unwrap();
        assert_eq!((read_bkp().unwrap().page_generation, read_u64()), (2, 2));
        assert_eq!(e.record_file_identity().unwrap().page_generation, 2);
        e.compact(&CompactOptions::default()).unwrap();
        assert_eq!(directory::file_identity(&e.container().snapshot().directory()).unwrap().unwrap().page_generation, 3);
        let bkp = read_bkp().unwrap();
        assert_eq!((bkp.page_generation, bkp.db_uuid, bkp.lineage.len(), bkp.lineage[0].writer_id, read_u64()), (3, e.container().db_uuid(), 1, bkp.writer_id, 3));
        assert!(e.reset_branch_at(&BranchRef::name("main"), &history::HistoryTarget::TimeUs(1), &ResetOptions::default(), &BranchAdminOptions::default(), 1).is_err());
        assert!(!e.has_history_reclaim.load(Ordering::SeqCst));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn micro_wal_record_file_identity_reclaim_close_reopen() {
        use pgarbor_common::KvRead;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal_ident.pga");
        let wal_path = pgarbor_storage::wal::wal_path_for(&path);
        let opts = EngineOptions { sync: SyncMode::Full, micro_wal: true, ..Default::default() };
        let e = Engine::create(&path, &opts).unwrap();
        let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();

        let mut t1 = e.begin(&s, &TxnOptions::default()).unwrap();
        t1.begin_statement().unwrap();
        t1.kv("INSERT").put(b"k1", b"v1").unwrap();
        t1.commit().unwrap();
        assert!(e.container().has_pending_durable());

        let rec = e.record_file_identity().unwrap();
        assert_eq!(rec.page_generation, 1);
        assert_eq!(e.container().wal_page_generation(), 1);

        let mut t2 = e.begin(&s, &TxnOptions::default()).unwrap();
        t2.begin_statement().unwrap();
        t2.kv("INSERT").put(b"k2", b"v2").unwrap();
        t2.commit().unwrap();
        assert!(e.container().has_pending_durable());

        // reclaim_report must flush pending WAL commits before inspecting snapshot.
        let _rep = e.reclaim_report(1_000_000).unwrap();
        assert!(!e.container().has_pending_durable());

        let mut t3 = e.begin(&s, &TxnOptions::default()).unwrap();
        t3.begin_statement().unwrap();
        t3.kv("INSERT").put(b"k3", b"v3").unwrap();
        t3.commit().unwrap();
        assert!(e.container().has_pending_durable());

        // Engine::close atomically flushes, detaches, and unlinks <path>.wal.
        drop(s);
        e.close().unwrap();
        drop(e);
        assert!(!wal_path.exists());

        let e2 = Engine::open(&path, &opts).unwrap();
        assert_eq!(e2.container().wal_page_generation(), 1);
        let s2 = e2.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut r = e2.begin(&s2, &TxnOptions::default()).unwrap();
        r.begin_statement().unwrap();
        assert_eq!(r.kv("SELECT").get(b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(r.kv("SELECT").get(b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(r.kv("SELECT").get(b"k3").unwrap(), Some(b"v3".to_vec()));
        r.rollback().unwrap();
        e2.close().unwrap();
    }
}
