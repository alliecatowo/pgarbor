//! Session activity mirror, lock-wait logger, and interrupt state, split from `session.rs`.

use super::SessionShared;
use crate::error;
use pgarbor_common::time::Instant;
use pgarbor_common::Result;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Lock-free atomic mirrors of hot `Activity` fields (`txn`, `backend_xid`, `xid_commit_seq`, `state`).
/// Stored inline inside `Interrupts` (which is already private-field) so external struct literals
/// of `SessionShared` (such as `tests/core-09.rs`) keep compiling without modification.
#[derive(Debug, Default)]
pub(super) struct ActivityMirror {
    /// Lock-free mirror of `activity.txn` (`0` = `None`).
    pub(super) txn_xid: AtomicU64,
    /// Lock-free mirror of `activity.backend_xid` (`0` = `None`).
    pub(super) backend_xid: AtomicU64,
    /// Lock-free mirror of `activity.xid_commit_seq` (`0` = `None`, `s + 1` = `Some(CommitSeq(s))`).
    pub(super) xid_commit_seq: AtomicU64,
    /// Seqlock generation protecting consistent reads of `(backend_xid, xid_commit_seq)`.
    pub(super) xid_seq: AtomicU64,
    /// Lock-free mirror of `activity.state`.
    pub(super) state: AtomicU8,
}

// CONTRACT
/// Asynchronous interrupt flags of one session (PG `ProcessInterrupts`). Set from other threads
/// (wire CancelRequest, `pg_cancel_backend`, `pg_terminate_backend`, forced branch delete/reset),
/// polled by the session's own thread at safe points (`check`), including inside lock waits.
pub type LockWaitLogFn = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct LockWaitLog {
    enabled: AtomicBool,
    failures_enabled: AtomicBool,
    sink: Mutex<Option<LockWaitLogFn>>,
}

impl std::fmt::Debug for LockWaitLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockWaitLog").field("enabled", &self.enabled.load(Ordering::Relaxed)).field("failures_enabled", &self.failures_enabled.load(Ordering::Relaxed)).finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct Interrupts {
    cancel: AtomicBool,
    terminate: AtomicBool,
    log_memory: AtomicBool,
    deadline: Mutex<Option<Instant>>,
    parent: Mutex<Option<Weak<SessionShared>>>,
    pub(super) activity_mirror: ActivityMirror,
    lock_wait_log: LockWaitLog,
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
    pub fn set_lock_wait_logger(&self, sink: Option<LockWaitLogFn>) {
        *self.lock_wait_log.sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }
    pub fn set_log_lock_waits(&self, enabled: bool) { self.lock_wait_log.enabled.store(enabled, Ordering::Relaxed); }
    pub fn log_lock_waits(&self) -> bool { self.lock_wait_log.enabled.load(Ordering::Relaxed) }
    pub fn set_log_lock_failures(&self, enabled: bool) { self.lock_wait_log.failures_enabled.store(enabled, Ordering::Relaxed); }
    pub fn log_lock_failures(&self) -> bool { self.lock_wait_log.failures_enabled.load(Ordering::Relaxed) }
    pub fn emit_lock_wait(&self, message: &str) {
        let sink = self.lock_wait_log.sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(sink) = sink {
            sink(message);
        }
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
            let mut seen = HashSet::from([std::ptr::from_ref::<Interrupts>(self)]);
            let mut ancestors = Vec::new();
            while let Some(shared) = parent {
                if !seen.insert(&raw const shared.interrupts) {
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
