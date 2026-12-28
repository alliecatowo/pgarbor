//! Sessions ("backends"): registry, branch binding, cancel/terminate plumbing and activity state
//! for `pg_stat_activity` (TXN-01, TXN-12). Lease CORE-02 for the registry; `Interrupts`,
//! `Activity` and accessors are implemented.
//!
//! A session is created by `Engine::attach_session` and lives as long as its `SessionHandle`
//! (the pgarbor crate's `Session` owns one). It is bound to exactly one branch (by id — renames
//! are harmless) and one logical database for its lifetime. Dropping the handle unregisters the
//! session, releases its session-level advisory locks and wakes anything waiting on it.
use crate::engine::Engine;
use crate::error;
use crate::sequence::SessionSequences;
use crate::session_numbers::SessionNumbers;
use crate::types::{SessionId, TxnState};
use pgarbor_common::{BranchId, CommitSeq, Oid, PgError, Result, Severity, SqlState, TxnId};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, Weak};
use pgarbor_common::time::Instant;

/// Lock-free atomic mirrors of hot `Activity` fields (`txn`, `backend_xid`, `xid_commit_seq`, `state`).
/// Stored inline inside `Interrupts` (which is already private-field) so external struct literals
/// of `SessionShared` (such as `tests/core-09.rs`) keep compiling without modification.
#[derive(Debug, Default)]
struct ActivityMirror {
    /// Lock-free mirror of `activity.txn` (`0` = `None`).
    txn_xid: AtomicU64,
    /// Lock-free mirror of `activity.backend_xid` (`0` = `None`).
    backend_xid: AtomicU64,
    /// Lock-free mirror of `activity.xid_commit_seq` (`0` = `None`, `s + 1` = `Some(CommitSeq(s))`).
    xid_commit_seq: AtomicU64,
    /// Seqlock generation protecting consistent reads of `(backend_xid, xid_commit_seq)`.
    xid_seq: AtomicU64,
    /// Lock-free mirror of `activity.state`.
    state: AtomicU8,
}

// CONTRACT
/// Asynchronous interrupt flags of one session (PG `ProcessInterrupts`). Set from other threads
/// (wire CancelRequest, `pg_cancel_backend`, `pg_terminate_backend`, forced branch delete/reset),
/// polled by the session's own thread at safe points (`check`), including inside lock waits.
#[derive(Debug, Default)]
pub struct Interrupts {
    cancel: AtomicBool,
    terminate: AtomicBool,
    log_memory: AtomicBool,
    deadline: Mutex<Option<Instant>>,
    parent: Mutex<Option<Weak<SessionShared>>>,
    activity_mirror: ActivityMirror,
}

impl Interrupts {
    pub fn new() -> Interrupts {
        Interrupts::default()
    }
    pub fn request_memory_log(&self) {
        self.log_memory.store(true, Ordering::SeqCst);
    }
    /// True once for each request.
    pub fn take_memory_log(&self) -> bool {
        self.log_memory.swap(false, Ordering::SeqCst)
    }
    /// A short-lived internal session also observes its calling statement's interrupts.
    pub fn set_parent(&self, parent: &Arc<SessionShared>) {
        *self.parent.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(parent));
    }
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    pub fn request_terminate(&self) {
        self.terminate.store(true, Ordering::SeqCst);
    }
    pub fn is_terminating(&self) -> bool {
        self.terminate.load(Ordering::SeqCst)
    }
    /// The session is ending: the signal that ends it has done its work and must not stop the cleanup.
    pub fn begin_exit(&self) {
        self.terminate.store(false, Ordering::SeqCst);
        self.cancel.store(false, Ordering::SeqCst);
        self.end_statement();
    }
    /// Start of each statement: clear a stale cancel (PG ignores a cancel that arrives while idle)
    /// and arm `statement_timeout` (`None` = no timeout).
    pub fn begin_statement(&self, deadline: Option<Instant>) {
        self.cancel.store(false, Ordering::SeqCst);
        *self.deadline.lock().unwrap_or_else(|e| e.into_inner()) = deadline;
    }
    /// End of statement: disarm the timeout.
    pub fn end_statement(&self) {
        *self.deadline.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    pub fn deadline(&self) -> Option<Instant> {
        *self.deadline.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Priority: terminate → FATAL 57P01; cancel → 57014 `canceling statement due to user request`
    /// (and clears the flag, like PG's QueryCancelPending); deadline passed → 57014
    /// `canceling statement due to statement timeout` (disarms it).
    pub fn check(&self) -> Result<()> {
        let mut parent = self.parent.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(Weak::upgrade);
        if parent.is_some() {
            let mut seen = HashSet::from([self as *const Interrupts]);
            let mut ancestors = Vec::new();
            while let Some(shared) = parent {
                if !seen.insert(&shared.interrupts as *const Interrupts) {
                    break;
                }
                parent = shared.interrupts.parent.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(Weak::upgrade);
                ancestors.push(shared);
            }
            for ancestor in ancestors.iter().rev() {
                ancestor.interrupts.check_local()?;
            }
        }
        self.check_local()
    }

    fn check_local(&self) -> Result<()> {
        if self.terminate.load(Ordering::SeqCst) {
            return Err(error::terminated_by_administrator());
        }
        if self.cancel.swap(false, Ordering::SeqCst) {
            return Err(error::query_canceled());
        }
        let mut d = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = *d
            && Instant::now() >= t {
                *d = None;
                return Err(error::statement_timeout());
            }
        Ok(())
    }
}

// CONTRACT
/// `pg_stat_activity.state` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum BackendState {
    Idle,
    Active,
    IdleInTransaction,
    IdleInTransactionAborted,
}

impl BackendState {
    /// `idle`, `active`, `idle in transaction`, `idle in transaction (aborted)`.
    pub fn as_pg_str(self) -> &'static str {
        match self {
            BackendState::Idle => "idle",
            BackendState::Active => "active",
            BackendState::IdleInTransaction => "idle in transaction",
            BackendState::IdleInTransactionAborted => "idle in transaction (aborted)",
        }
    }
    /// State after a statement finished, given the transaction state.
    pub fn after_statement(txn: TxnState) -> BackendState {
        match txn {
            TxnState::Idle => BackendState::Idle,
            TxnState::InProgress => BackendState::IdleInTransaction,
            TxnState::Failed => BackendState::IdleInTransactionAborted,
        }
    }
}

fn encode_backend_state(state: BackendState) -> u8 {
    match state {
        BackendState::Idle => 0,
        BackendState::Active => 1,
        BackendState::IdleInTransaction => 2,
        BackendState::IdleInTransactionAborted => 3,
    }
}

fn decode_backend_state(v: u8) -> BackendState {
    match v {
        1 => BackendState::Active,
        2 => BackendState::IdleInTransaction,
        3 => BackendState::IdleInTransactionAborted,
        _ => BackendState::Idle,
    }
}

// CONTRACT
/// `pg_stat_activity.wait_event_type` / `wait_event` while blocked on a lock: type `Lock`, event
/// `relation` | `tuple` | `transactionid` | `advisory` | `object` (key waits report
/// `transactionid`, as PG row-lock waits do).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WaitEvent {
    pub event_type: &'static str,
    pub event: &'static str,
}

// CONTRACT
/// Mutable activity snapshot (all times unix ms).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activity {
    pub state: BackendState,
    pub query: String,
    /// Unix microseconds: `statement_timestamp()` and `now()` are read back from these.
    pub query_start_us: Option<u64>,
    /// The identifier of the current or last statement, while identifiers are computed.
    pub query_id: Option<i64>,
    pub xact_start_us: Option<u64>,
    pub state_change_ms: u64,
    /// Set once the current transaction has written (PG assigns an xid on first write).
    pub backend_xid: Option<TxnId>,
    /// Set while the transaction is committing: the sequence number its head is published under.
    pub xid_commit_seq: Option<CommitSeq>,
    /// Current transaction (for virtualtransaction / pg_locks), if any.
    pub txn: Option<TxnId>,
    pub wait: Option<WaitEvent>,
    /// The COPY this backend is running, for `pg_stat_progress_copy`; `None` outside a COPY.
    pub copy: Option<CopyProgress>,
}

/// Progress of a running COPY (`pg_stat_progress_copy`). The executor updates it as rows go in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyProgress {
    /// The table the command copies into or out of.
    pub relid: pgarbor_common::Oid,
    /// `COPY FROM` (true) or `COPY TO` (false).
    pub from: bool,
    /// The input is a file (`FILE`) rather than the client's stream (`PIPE`).
    pub from_file: bool,
    /// Bytes read from the input so far, and the size of a file input (0 for a stream).
    pub bytes_processed: u64,
    pub bytes_total: u64,
    pub tuples_processed: u64,
    /// Rows left out by a `WHERE` clause.
    pub tuples_excluded: u64,
    /// Rows skipped by `ON_ERROR ignore`.
    pub tuples_skipped: u64,
}

// CONTRACT
/// Shared per-session state (one `Arc` held by the registry, the handle and every `Txn`).
#[derive(Debug)]
pub struct SessionShared {
    pub id: SessionId,
    /// PostgreSQL's `ProcNumber` (see `session_numbers`); -1 for a prepared transaction's stand-in.
    pub number: i32,
    pub branch: BranchId,
    /// Branch name at attach time (refreshed by `Engine::rename_branch`; display only).
    pub branch_name: Mutex<String>,
    pub database_oid: Oid,
    pub database_name: String,
    pub user: String,
    /// `SessionRequest::authenticated_role`.
    pub authenticated_role: Oid,
    /// `SessionRequest::internal`.
    pub internal: bool,
    /// `SessionRequest::autovacuum`.
    pub autovacuum: bool,
    /// What an autovacuum worker is doing, which `pg_stat_activity` shows as its query.
    pub autovacuum_task: Mutex<String>,
    pub application_name: Mutex<String>,
    pub client_addr: Option<String>,
    pub client_port: Option<i32>,
    /// The address this session was reached on (None = embedded or Unix socket).
    pub server_addr: Option<String>,
    pub server_port: Option<i32>,
    pub tls: Option<pgarbor_common::serverstats::TlsStats>,
    pub backend_start_ms: u64,
    /// Secret for CancelRequest (length per `SessionRequest::cancel_key_len`).
    pub cancel_key: Vec<u8>,
    pub interrupts: Interrupts,
    /// What the session keeps as a client of other servers (dblink's connections).
    pub client_state: Mutex<Option<Box<dyn std::any::Any + Send>>>,
    pub activity: Mutex<Activity>,
    /// currval/lastval and CACHE>1 ranges (sequence/store.rs).
    pub sequences: Mutex<SessionSequences>,
    /// What other sessions can wait for (`Txn::wait_for_lockers`, `Txn::wait_for_older_snapshots`).
    pub running: Mutex<Option<Running>>,
    /// File work of this session that no statistics have taken over yet.
    pub io: Mutex<pgarbor_common::iocounts::IoCounts>,
}

/// The transaction a session is in.
#[derive(Debug)]
pub struct Running {
    pub txn: TxnId,
    pub snapshot: Option<HeldSnapshot>,
    /// Suspended queries that still read under a snapshot.
    pub cursors: Arc<AtomicUsize>,
}

/// The oldest data snapshot a transaction reads under.
#[derive(Clone, Copy, Debug)]
pub struct HeldSnapshot {
    pub commit_seq: CommitSeq,
    /// Transactions with a lower id were over when it was taken ([`crate::txn::XidSnapshot::xmin`]).
    pub xmin: u64,
    /// Kept to the end of the transaction, not only by statements (REPEATABLE READ and SERIALIZABLE).
    pub whole_transaction: bool,
}

/// Counts a suspended query among [`Running::cursors`] for as long as it lives.
#[derive(Debug)]
pub(crate) struct CursorMark(Arc<AtomicUsize>);

impl CursorMark {
    pub fn new(cursors: &Arc<AtomicUsize>) -> CursorMark {
        cursors.fetch_add(1, Ordering::SeqCst);
        CursorMark(Arc::clone(cursors))
    }
}

impl Drop for CursorMark {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SessionShared {
    /// The stand-in for the session of a prepared transaction, which holds its locks and shows it as
    /// running. It is not registered: no client, no activity row, no signals. Its id is negative.
    pub(crate) fn detached(id: SessionId, branch: BranchId, branch_name: &str, database_oid: Oid) -> Arc<SessionShared> {
        Arc::new(SessionShared {
            id,
            number: -1,
            branch,
            branch_name: Mutex::new(branch_name.to_string()),
            database_oid,
            database_name: String::new(),
            user: String::new(),
            authenticated_role: 0,
            internal: true,
            autovacuum: false,
            autovacuum_task: Mutex::default(),
            application_name: Mutex::new(String::new()),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            tls: None,
            backend_start_ms: 0,
            cancel_key: Vec::new(),
            interrupts: Interrupts::new(),
            client_state: Mutex::new(None),
            activity: Mutex::new(Activity {
                state: BackendState::Idle,
                query: String::new(),
                query_start_us: None,
                query_id: None,
                xact_start_us: None,
                state_change_ms: 0,
                backend_xid: None,
                xid_commit_seq: None,
                txn: None,
                wait: None,
                copy: None,
            }),
            sequences: Mutex::new(SessionSequences::default()),
            running: Mutex::new(None),
            io: Mutex::default(),
        })
    }

    pub fn activity(&self) -> Activity {
        self.activity.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    /// Read `activity.xact_start_us` without cloning `activity.query`.
    #[inline]
    pub fn xact_start_us(&self) -> Option<u64> {
        self.activity.lock().unwrap_or_else(|e| e.into_inner()).xact_start_us
    }
    /// Read `activity.query_start_us` without cloning `activity.query`.
    #[inline]
    pub fn query_start_us(&self) -> Option<u64> {
        self.activity.lock().unwrap_or_else(|e| e.into_inner()).query_start_us
    }
    /// Read `(activity.xact_start_us, activity.query_start_us)` without cloning `activity.query`.
    #[inline]
    pub fn activity_timestamps(&self) -> (Option<u64>, Option<u64>) {
        let a = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        (a.xact_start_us, a.query_start_us)
    }
    /// Lock-free read of the current transaction id (`activity.txn`).
    #[inline]
    pub fn current_txn(&self) -> Option<TxnId> {
        match self.interrupts.activity_mirror.txn_xid.load(Ordering::Acquire) {
            0 => None,
            id => Some(TxnId(id)),
        }
    }
    /// Lock-free read of the assigned write transaction id (`activity.backend_xid`).
    #[inline]
    pub fn backend_xid(&self) -> Option<TxnId> {
        match self.interrupts.activity_mirror.backend_xid.load(Ordering::Acquire) {
            0 => None,
            id => Some(TxnId(id)),
        }
    }
    /// Lock-free read of `activity.state`.
    #[inline]
    pub fn backend_state(&self) -> BackendState {
        decode_backend_state(self.interrupts.activity_mirror.state.load(Ordering::Acquire))
    }
    /// Consistent lock-free read of `(activity.backend_xid, activity.xid_commit_seq)` via seqlock.
    pub fn xid_state(&self) -> (Option<TxnId>, Option<CommitSeq>) {
        let m = &self.interrupts.activity_mirror;
        for _ in 0..8 {
            let seq1 = m.xid_seq.load(Ordering::Acquire);
            if seq1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let xid = m.backend_xid.load(Ordering::Acquire);
            let commit_seq = m.xid_commit_seq.load(Ordering::Acquire);
            std::sync::atomic::fence(Ordering::Acquire);
            let seq2 = m.xid_seq.load(Ordering::Relaxed);
            if seq1 == seq2 {
                let xid = (xid != 0).then_some(TxnId(xid));
                let commit_seq = (commit_seq != 0).then(|| CommitSeq(commit_seq - 1));
                return (xid, commit_seq);
            }
        }
        let a = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        (a.backend_xid, a.xid_commit_seq)
    }
    /// Update activity in place.
    pub fn update_activity(&self, f: impl FnOnce(&mut Activity)) {
        let active = {
            let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
            let (before, since) = (activity.state, activity.state_change_ms);
            let (old_txn, old_xid, old_seq) = (activity.txn, activity.backend_xid, activity.xid_commit_seq);
            f(&mut activity);
            let m = &self.interrupts.activity_mirror;
            if activity.txn != old_txn {
                m.txn_xid.store(activity.txn.map_or(0, |t| t.0), Ordering::Release);
            }
            if activity.state != before {
                m.state.store(encode_backend_state(activity.state), Ordering::Release);
            }
            if activity.backend_xid != old_xid || activity.xid_commit_seq != old_seq {
                let seq = m.xid_seq.load(Ordering::Relaxed);
                m.xid_seq.store(seq.wrapping_add(1), Ordering::Release);
                m.backend_xid.store(activity.backend_xid.map_or(0, |t| t.0), Ordering::Release);
                m.xid_commit_seq.store(
                    activity.xid_commit_seq.map_or(0, |s| s.0.saturating_add(1)),
                    Ordering::Release,
                );
                m.xid_seq.store(seq.wrapping_add(2), Ordering::Release);
            }
            // What `pg_stat_database` sums: the time in the state the session leaves.
            if before != activity.state {
                let us = activity.state_change_ms.saturating_sub(since).saturating_mul(1000);
                pgarbor_common::iocounts::note(|c| match before {
                    BackendState::Active => c.active_us += us,
                    BackendState::IdleInTransaction | BackendState::IdleInTransactionAborted => c.idle_in_xact_us += us,
                    BackendState::Idle => {}
                });
                // Sessions may share a thread: what this one did stays with it until it runs again.
                let mut kept = self.io.lock().unwrap_or_else(|e| e.into_inner());
                if before == BackendState::Active {
                    *kept = kept.plus(pgarbor_common::iocounts::take());
                } else if activity.state == BackendState::Active {
                    pgarbor_common::iocounts::give_back(std::mem::take(&mut *kept));
                }
            }
            activity.state == BackendState::Active
        };
        // A statement's snapshot ends with the statement, unless a cursor still reads under it.
        if !active && let Some(running) = self.running().as_mut() {
            let kept = |s: &HeldSnapshot| s.whole_transaction || running.cursors.load(Ordering::SeqCst) > 0;
            running.snapshot = running.snapshot.filter(kept);
        }
    }

    pub(crate) fn running(&self) -> MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The transaction this session is in, until it starts to give its locks back.
    pub fn running_transaction(&self) -> Option<TxnId> {
        self.running().as_ref().map(|r| r.txn)
    }

    /// The transaction this session is in, if it reads under a snapshot taken at `limit` or before.
    pub fn transaction_reading_as_of(&self, limit: CommitSeq) -> Option<TxnId> {
        self.snapshot_in_use().filter(|(_, s)| s.commit_seq <= limit).map(|(txn, _)| txn)
    }

    /// The transaction this session is in and the oldest snapshot it still reads under.
    fn snapshot_in_use(&self) -> Option<(TxnId, HeldSnapshot)> {
        let (txn, snapshot, cursors) = {
            let running = self.running();
            let r = running.as_ref()?;
            (r.txn, r.snapshot?, r.cursors.load(Ordering::SeqCst))
        };
        let in_use = snapshot.whole_transaction || cursors > 0 || self.backend_state() == BackendState::Active;
        in_use.then_some((txn, snapshot))
    }

    /// What transactions with this id or a higher one deleted, this session may still see or, when it is one of
    /// them, take back. `None` when it holds nothing back.
    pub(crate) fn oldest_needed_xid(&self) -> Option<u64> {
        let own = self.backend_xid().map(|x| x.0);
        own.into_iter().chain(self.snapshot_in_use().map(|(_, s)| s.xmin)).min()
    }
    pub fn branch_name(&self) -> String {
        self.branch_name.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

// CONTRACT
/// All live sessions of an engine.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    pub(crate) sessions: RwLock<HashMap<SessionId, Arc<SessionShared>>>,
    /// Next pid candidate.
    pub(crate) next_pid: Mutex<i32>,
    /// Session numbers. Locked after `sessions`.
    numbers: Mutex<SessionNumbers>,
    /// Databases being dropped or copied from, which admit no session until that transaction ends
    /// (PG's lock on the database object). Locked before `sessions`.
    closed: Mutex<Vec<(TxnId, BranchId, Oid)>>,
    reopened: Condvar,
}

impl SessionRegistry {
    pub fn new() -> SessionRegistry {
        SessionRegistry {
            sessions: RwLock::new(HashMap::new()),
            next_pid: Mutex::new(FIRST_PID),
            numbers: Mutex::default(),
            closed: Mutex::new(Vec::new()),
            reopened: Condvar::new(),
        }
    }

    /// Register a session bound to `branch` (already resolved by the engine).
    /// - more than `max_sessions` live sessions → FATAL 53300 `sorry, too many clients already`;
    /// - pid: take `next_pid`, skip pids in use, wrap from `i32::MAX` back to `FIRST_PID`;
    /// - cancel key: `key_len` bytes (clamped to 4..=256) from `random_bytes`;
    /// - activity: state Idle, empty query, `state_change_ms = backend_start_ms = now`;
    /// - waits while the database is closed by a drop or a copy. The caller then checks that it still
    ///   exists.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        branch: BranchId,
        branch_name: &str,
        req: &crate::options::SessionRequest,
        max_sessions: usize,
        avoid_numbers: &[i32],
        now_ms: u64,
    ) -> Result<Arc<SessionShared>> {
        let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        while closed.iter().any(|(_, b, db)| *b == branch && *db == req.database_oid) {
            closed = self.reopened.wait(closed).unwrap_or_else(|e| e.into_inner());
        }
        // `closed` stays locked until the session is listed, so a drop or copy either sees it or blocks it.
        let mut sessions = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        if !req.autovacuum && sessions.values().filter(|s| !s.autovacuum).count() >= max_sessions {
            return Err(PgError::new(SqlState::TOO_MANY_CONNECTIONS, "sorry, too many clients already")
                .with_severity(Severity::Fatal));
        }
        let id = {
            let mut next = self.next_pid.lock().unwrap_or_else(|e| e.into_inner());
            let mut candidate = (*next).max(FIRST_PID);
            // Ids in use are bounded by max_sessions, so a free pid is found well before a full
            // lap; the bound only guards against a corrupted `next_pid`.
            let lap = (i32::MAX as i64 - FIRST_PID as i64 + 1) as u64;
            let mut attempts: u64 = 0;
            let found = loop {
                if attempts >= lap {
                    return Err(PgError::internal("no free backend pid"));
                }
                attempts += 1;
                let pid = SessionId(candidate);
                candidate = if candidate == i32::MAX { FIRST_PID } else { candidate + 1 };
                if !sessions.contains_key(&pid) {
                    break pid;
                }
            };
            *next = candidate;
            found
        };
        let cancel_key = random_bytes(req.cancel_key_len.clamp(4, 256))?;
        // Fewer than `max_sessions` sessions are live, so one of as many numbers is free.
        let limit = i32::try_from(max_sessions).unwrap_or(i32::MAX);
        let number = self.numbers.lock().unwrap_or_else(|e| e.into_inner()).take(limit, avoid_numbers)
            .ok_or_else(|| PgError::internal("no free session number"))?;
        let shared = Arc::new(SessionShared {
            id,
            number,
            branch,
            branch_name: Mutex::new(branch_name.to_string()),
            database_oid: req.database_oid,
            database_name: req.database_name.clone(),
            user: req.user.clone(),
            authenticated_role: req.authenticated_role,
            internal: req.internal,
            autovacuum: req.autovacuum,
            autovacuum_task: Mutex::default(),
            application_name: Mutex::new(req.application_name.clone()),
            client_addr: req.client_addr.clone(),
            client_port: req.client_port,
            server_addr: req.server_addr.clone(),
            server_port: req.server_port,
            tls: req.tls.clone(),
            backend_start_ms: now_ms,
            cancel_key,
            interrupts: Interrupts::new(),
            client_state: Mutex::new(None),
            activity: Mutex::new(Activity {
                state: BackendState::Idle,
                query: String::new(),
                query_start_us: None,
                query_id: None,
                xact_start_us: None,
                state_change_ms: now_ms,
                backend_xid: None,
                xid_commit_seq: None,
                txn: None,
                wait: None,
                copy: None,
            }),
            sequences: Mutex::new(SessionSequences::default()),
            running: Mutex::new(None),
            io: Mutex::default(),
        });
        sessions.insert(id, Arc::clone(&shared));
        Ok(shared)
    }

    /// Admit no new session to `database` of `branch` until `reopen(owner)`, and return the
    /// sessions connected to it other than `except`.
    pub(crate) fn close_database(&self, owner: TxnId, branch: BranchId, database: Oid, except: SessionId) -> Vec<Arc<SessionShared>> {
        self.closed.lock().unwrap_or_else(|e| e.into_inner()).push((owner, branch, database));
        // After the gate, so that no worker connects behind the ones that are stopped.
        self.stop_autovacuum(&branch, Some(database));
        let mut others = self.on_branch(&branch, Some(except));
        others.retain(|s| s.database_oid == database);
        others
    }

    /// Take back one `close_database` of `owner`. The database stays closed while another one holds.
    pub(crate) fn reopen_one(&self, owner: TxnId, branch: BranchId, database: Oid) {
        let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = closed.iter().rposition(|gate| *gate == (owner, branch, database)) {
            closed.remove(at);
            self.reopened.notify_all();
        }
    }

    /// Admit sessions again to the databases `owner` closed.
    pub(crate) fn reopen(&self, owner: TxnId) {
        let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        let before = closed.len();
        closed.retain(|(txn, _, _)| *txn != owner);
        if closed.len() != before {
            self.reopened.notify_all();
        }
    }

    /// Remove a session; returns whether it was registered.
    pub fn unregister(&self, id: SessionId) -> Result<bool> {
        let mut sessions = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        let removed = sessions.remove(&id);
        if let Some(session) = &removed {
            self.numbers.lock().unwrap_or_else(|e| e.into_inner()).give_back(session.number);
        }
        Ok(removed.is_some())
    }

    /// The live session with PostgreSQL's `ProcNumber` `number`.
    pub fn by_number(&self, number: i32) -> Option<Arc<SessionShared>> {
        self.sessions.read().unwrap_or_else(|e| e.into_inner()).values().find(|s| s.number == number).cloned()
    }

    pub fn get(&self, id: SessionId) -> Option<Arc<SessionShared>> {
        self.sessions.read().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
    }

    /// All sessions, sorted by pid.
    pub fn all(&self) -> Vec<Arc<SessionShared>> {
        let mut v: Vec<_> = self.sessions.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        v.sort_by_key(|s| s.id);
        v
    }

    /// Sessions bound to `branch`, excluding `except` (the caller's own session). Includes
    /// terminating sessions; callers counting "in use" filter `!interrupts.is_terminating()`.
    pub fn on_branch(&self, branch: &BranchId, except: Option<SessionId>) -> Vec<Arc<SessionShared>> {
        self.all().into_iter().filter(|s| s.branch == *branch && Some(s.id) != except).collect()
    }

    /// Wire CancelRequest: if a session with `pid` exists AND `secret` equals its cancel key
    /// (constant-time comparison: fold XOR over all bytes, lengths must match), request cancel and
    /// return true. Wrong key or unknown pid → false, silently (PG logs only).
    pub fn cancel_with_key(&self, pid: i32, secret: &[u8]) -> Result<bool> {
        let sessions = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        let Some(session) = sessions.get(&SessionId(pid)) else {
            return Ok(false);
        };
        if !constant_time_eq(&session.cancel_key, secret) {
            return Ok(false);
        }
        session.interrupts.request_cancel();
        Ok(true)
    }
}

/// Equal lengths and no differing byte; the scan never exits early on a mismatch.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// First backend pid handed out.
pub const FIRST_PID: i32 = 1000;

/// `n` random bytes from the operating system (PG `pg_strong_random`).
pub fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut out = vec![0; n];
    getrandom::fill(&mut out).map_err(|_| PgError::internal("could not generate random values"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::SessionRequest;

    fn branch() -> BranchId {
        BranchId([7u8; 16])
    }

    fn req() -> SessionRequest {
        SessionRequest::embedded("main")
    }

    #[test]
    fn pids_unique_start_at_1000_and_wrap() {
        let reg = SessionRegistry::new();
        let a = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        let b = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        let c = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        assert_eq!(a.id, SessionId(FIRST_PID));
        assert_eq!(b.id, SessionId(FIRST_PID + 1));
        assert_eq!(c.id, SessionId(FIRST_PID + 2));
        // A freed pid is not reused immediately: allocation continues from next_pid.
        assert!(reg.unregister(a.id).unwrap());
        let d = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        assert_eq!(d.id, SessionId(FIRST_PID + 3));
        // Wrap: i32::MAX is handed out, then the next allocation returns to FIRST_PID.
        *reg.next_pid.lock().unwrap() = i32::MAX;
        let e = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        let f = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        assert_eq!(e.id, SessionId(i32::MAX));
        assert_eq!(f.id, SessionId(FIRST_PID));
        // Live ids are never duplicated.
        let ids: Vec<SessionId> = reg.all().iter().map(|s| s.id).collect();
        let mut dedup = ids.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(ids.len(), dedup.len());
    }

    #[test]
    fn pid_skips_in_use() {
        let reg = SessionRegistry::new();
        let _a = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        *reg.next_pid.lock().unwrap() = FIRST_PID;
        let b = reg.register(branch(), "main", &req(), 100, &[], 1).unwrap();
        assert_eq!(b.id, SessionId(FIRST_PID + 1));
    }

    #[test]
    fn max_sessions_enforced_fatal_53300() {
        let reg = SessionRegistry::new();
        let _a = reg.register(branch(), "main", &req(), 2, &[], 1).unwrap();
        let _b = reg.register(branch(), "main", &req(), 2, &[], 1).unwrap();
        match reg.register(branch(), "main", &req(), 2, &[], 1) {
            Ok(_) => panic!("third session must be refused"),
            Err(e) => {
                assert!(e.sqlstate == SqlState::TOO_MANY_CONNECTIONS);
                assert_eq!(e.severity, Severity::Fatal);
                assert_eq!(e.message, "sorry, too many clients already");
            }
        }
        assert_eq!(reg.all().len(), 2);
    }

    #[test]
    fn interrupt_parent_cycles_check_each_session_once() {
        let reg = SessionRegistry::new();
        let a = reg.register(branch(), "main", &req(), 10, &[], 1).unwrap();
        let b = reg.register(branch(), "main", &req(), 10, &[], 1).unwrap();
        a.interrupts.set_parent(&a);
        assert!(a.interrupts.check().is_ok());
        a.interrupts.set_parent(&b);
        b.interrupts.set_parent(&a);
        b.interrupts.request_cancel();
        assert_eq!(a.interrupts.check().unwrap_err().sqlstate, SqlState::QUERY_CANCELED);
        assert!(a.interrupts.check().is_ok());
    }

    #[test]
    fn activity_initialized_idle() {
        let reg = SessionRegistry::new();
        let s = reg.register(branch(), "main", &req(), 10, &[], 42).unwrap();
        let act = s.activity();
        assert_eq!(act.state, BackendState::Idle);
        assert!(act.query.is_empty());
        assert_eq!(act.state_change_ms, 42);
        assert_eq!(s.backend_start_ms, 42);
        assert_eq!(s.cancel_key.len(), 4);
    }

    #[test]
    fn cancel_requires_exact_key() {
        let reg = SessionRegistry::new();
        let s = reg.register(branch(), "main", &req(), 10, &[], 1).unwrap();
        let pid = s.id.0;
        let key = s.cancel_key.clone();
        let mut wrong = key.clone();
        wrong[0] ^= 0xff;
        // Wrong key: false, and nothing is set.
        assert!(!reg.cancel_with_key(pid, &wrong).unwrap());
        assert!(!reg.cancel_with_key(pid, &key[..key.len() - 1]).unwrap());
        assert!(!reg.cancel_with_key(pid + 1000, &key).unwrap());
        assert!(s.interrupts.check().is_ok());
        // Right key: cancel fires exactly once.
        assert!(reg.cancel_with_key(pid, &key).unwrap());
        match s.interrupts.check() {
            Ok(()) => panic!("cancel must fire"),
            Err(e) => assert!(e.sqlstate == SqlState::QUERY_CANCELED),
        }
        assert!(s.interrupts.check().is_ok());
    }

    #[test]
    fn random_bytes_length_and_variation() {
        let a = random_bytes(32).unwrap();
        let b = random_bytes(32).unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
        assert!(random_bytes(0).unwrap().is_empty());
        assert_eq!(random_bytes(13).unwrap().len(), 13);
    }

    #[test]
    fn constant_time_eq_behaves() {
        assert!(constant_time_eq(b"abcd", b"abcd"));
        assert!(!constant_time_eq(b"abcd", b"abce"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn zero_clone_activity_timestamps_match_activity() {
        let reg = SessionRegistry::new();
        let s = reg.register(branch(), "main", &req(), 10, &[], 10).unwrap();
        assert_eq!(s.xact_start_us(), None);
        assert_eq!(s.query_start_us(), None);
        assert_eq!(s.activity_timestamps(), (None, None));

        s.update_activity(|a| {
            a.query = "SELECT 1".repeat(1024);
            a.xact_start_us = Some(0);
            a.query_start_us = Some(u64::MAX);
        });
        assert_eq!(s.xact_start_us(), Some(0));
        assert_eq!(s.query_start_us(), Some(u64::MAX));
        assert_eq!(s.activity_timestamps(), (Some(0), Some(u64::MAX)));

        s.update_activity(|a| {
            a.xact_start_us = Some(1_700_000_000_000_000);
            a.query_start_us = Some(1_700_000_000_000_123);
        });
        assert_eq!(s.xact_start_us(), Some(1_700_000_000_000_000));
        assert_eq!(s.query_start_us(), Some(1_700_000_000_000_123));
        assert_eq!(
            s.activity_timestamps(),
            (Some(1_700_000_000_000_000), Some(1_700_000_000_000_123))
        );
    }

    #[test]
    fn lock_free_activity_mirrors_match_activity() {
        let reg = SessionRegistry::new();
        let s = reg.register(branch(), "main", &req(), 10, &[], 10).unwrap();
        assert_eq!(s.current_txn(), None);
        assert_eq!(s.backend_xid(), None);
        assert_eq!(s.backend_state(), BackendState::Idle);
        assert_eq!(s.xid_state(), (None, None));
        assert_eq!(s.oldest_needed_xid(), None);

        s.update_activity(|a| {
            a.state = BackendState::Active;
            a.txn = Some(TxnId(42));
            a.backend_xid = Some(TxnId(77));
            a.xid_commit_seq = Some(CommitSeq(0));
        });
        assert_eq!(s.current_txn(), Some(TxnId(42)));
        assert_eq!(s.backend_xid(), Some(TxnId(77)));
        assert_eq!(s.backend_state(), BackendState::Active);
        assert_eq!(s.xid_state(), (Some(TxnId(77)), Some(CommitSeq(0))));
        assert_eq!(s.oldest_needed_xid(), Some(77));

        s.update_activity(|a| {
            a.state = BackendState::IdleInTransaction;
            a.xid_commit_seq = Some(CommitSeq(99));
        });
        assert_eq!(s.backend_state(), BackendState::IdleInTransaction);
        assert_eq!(s.xid_state(), (Some(TxnId(77)), Some(CommitSeq(99))));

        s.update_activity(|a| {
            a.state = BackendState::Idle;
            a.txn = None;
            a.backend_xid = None;
            a.xid_commit_seq = None;
        });
        assert_eq!(s.current_txn(), None);
        assert_eq!(s.backend_xid(), None);
        assert_eq!(s.backend_state(), BackendState::Idle);
        assert_eq!(s.xid_state(), (None, None));
        assert_eq!(s.oldest_needed_xid(), None);
    }
}

// CONTRACT
/// Owning handle of one session. Not `Clone`. Drop = disconnect: (1) roll back is the caller's job
/// (the session's `Option<Txn>` is dropped first, which releases transaction locks), (2)
/// `engine.locks().release_session(id)` (session-level advisory locks), (3)
/// `engine.sessions().unregister(id)`. Errors during drop are ignored.
#[derive(Debug)]
pub struct SessionHandle {
    pub(crate) engine: Arc<Engine>,
    pub(crate) shared: Arc<SessionShared>,
}

impl SessionHandle {
    pub fn id(&self) -> SessionId {
        self.shared.id
    }
    pub fn shared(&self) -> &Arc<SessionShared> {
        &self.shared
    }
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }
    pub fn branch(&self) -> BranchId {
        self.shared.branch
    }
    pub fn interrupts(&self) -> &Interrupts {
        &self.shared.interrupts
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        let _ = self.engine.locks().release_session(self.shared.id);
        let _ = self.engine.sessions().unregister(self.shared.id);
        self.engine.stats.server().session_ended(self.shared.id.0);
    }
}
