//! What the engine does for autovacuum workers (PG `autovacuum.c`, `proc.c`): a worker is cancelled
//! when somebody has waited `deadlock_timeout` for a lock it holds, and stopped by whatever needs
//! its database or branch to itself.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use pgarbor_common::time::Instant;
use pgarbor_common::{BranchId, Oid};

use crate::locks::manager::LockManager;
use crate::session::{SessionRegistry, SessionShared};
use crate::types::SessionId;

/// The workers that give way to a waiter. One that prevents transaction id wraparound is not listed.
#[derive(Debug, Default)]
pub(crate) struct Yielding {
    workers: Mutex<HashMap<SessionId, Weak<SessionShared>>>,
}

impl LockManager {
    /// Whether the worker `session` is to be cancelled when it keeps somebody waiting.
    pub fn set_yielding(&self, session: &Arc<SessionShared>, on: bool) {
        let mut workers = self.yielding.workers.lock().unwrap_or_else(|e| e.into_inner());
        if on {
            workers.insert(session.id, Arc::downgrade(session));
        } else {
            workers.remove(&session.id);
        }
    }

    /// Cancel the workers that stand in the way of `waiter`, which has waited `deadlock_timeout`;
    /// whether there was one.
    pub(crate) fn cancel_yielding(&self, waiter: SessionId) -> bool {
        if self.yielding.workers.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return false;
        }
        // A failure to list the blockers leaves the waiter waiting, as it was.
        let Ok(blockers) = self.blocking_sessions(waiter) else { return false };
        let mut cancelled = false;
        for blocker in blockers {
            let worker = self.yielding.workers.lock().unwrap_or_else(|e| e.into_inner()).get(&blocker).cloned();
            if let Some(worker) = worker.and_then(|w| w.upgrade()) {
                cancelled = true;
                worker.interrupts.request_cancel();
                // A failed wake only delays the worker until its next poll.
                let _ = self.wake(blocker);
            }
        }
        cancelled
    }
}

/// The longest a drop or deletion waits for a worker to leave.
const STOP_WAIT: Duration = Duration::from_secs(10);

impl SessionRegistry {
    /// Terminate the autovacuum workers of `branch` (those of one `database` when given) and wait
    /// until they are gone (PG `CountOtherDBBackends`).
    pub(crate) fn stop_autovacuum(&self, branch: &BranchId, database: Option<Oid>) {
        let mut workers = self.on_branch(branch, None);
        workers.retain(|s| s.autovacuum && database.is_none_or(|db| s.database_oid == db));
        for worker in &workers {
            worker.interrupts.request_terminate();
        }
        let deadline = Instant::now() + STOP_WAIT;
        while workers.iter().any(|w| self.get(w.id).is_some_and(|s| Arc::ptr_eq(&s, w))) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
