//! Autovacuum and autoanalyze (PG `autovacuum.c`): a thread of the open database looks every
//! `autovacuum_naptime` for tables whose changes passed their thresholds, and runs `VACUUM` or
//! `ANALYZE` on them in a session of its own. That session takes no user's slot, is cancelled when
//! somebody waits `deadlock_timeout` for its lock, and is stopped by a drop of its database or branch.
//! The work is an ordinary `VACUUM`, which keeps what snapshots, branches and checkpoints read.
//!
//! The browser build has no threads and runs no autovacuum.
mod choose;
mod log;
mod round;

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use pgarbor_common::Oid;
use pgarbor_core::session::SessionShared;
use pgarbor_common::BranchId;

use crate::database::Database;
pub(crate) use round::launcher_row;

/// What the thread and the database tell each other.
#[derive(Default)]
struct State {
    stop: bool,
    /// The settings were reloaded: the nap is measured anew.
    reloaded: bool,
    /// The worker sessions that are running a command.
    running: Vec<Arc<SessionShared>>,
    /// The tables that have a worker of their own, which may be waiting for its lock.
    apart: HashSet<(BranchId, Oid, Oid)>,
    /// The threads of those workers.
    workers: Vec<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    signal: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stopping(&self) -> bool {
        self.state().stop
    }
}

/// The autovacuum of one open database. Every handle the caller holds shares it; dropping the last
/// one stops the thread and waits for it, so that the file is closed when the drop returns.
#[derive(Default)]
pub(crate) struct Autovacuum {
    shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Autovacuum {
    /// Start the thread when the first client connects.
    pub(crate) fn start(&self, db: &Database) {
        if cfg!(target_arch = "wasm32") || db.inner.engine.is_read_only() {
            return;
        }
        // `-c autovacuum=off` outranks `ALTER SYSTEM`, so the launcher can never run for this handle.
        if let Some((_, value)) = db.inner.opts.settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("autovacuum")) {
            let norm = value.trim().to_ascii_lowercase();
            if matches!(norm.as_str(), "off" | "false" | "0" | "no" | "f" | "n") {
                return;
            }
        }
        let mut thread = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if thread.is_some() || self.shared.stopping() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let inner = Arc::downgrade(&db.inner);
        // Without a thread there is no autovacuum; the next connection tries again.
        *thread = std::thread::Builder::new()
            .name("pgarbor-autovacuum".into())
            .spawn(move || round::run(&shared, &inner))
            .ok();
        db.inner.autovacuum_runs.store(thread.is_some(), Ordering::Relaxed);
    }

    pub(crate) fn reloaded(&self) {
        self.shared.state().reloaded = true;
        self.shared.signal.notify_all();
    }

    /// Cancel what is running and wait for the thread to end.
    pub(crate) fn stop(&self) {
        {
            let mut state = self.shared.state();
            state.stop = true;
            for worker in &state.running {
                worker.interrupts.request_terminate();
            }
        }
        self.shared.signal.notify_all();
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(thread) = thread.filter(|t| t.thread().id() != std::thread::current().id()) {
            // A worker that panicked has nothing left to wait for.
            let _ = thread.join();
        }
        // No more are started once `stop` is set.
        let workers = std::mem::take(&mut self.shared.state().workers);
        for worker in workers {
            if worker.thread().id() != std::thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

impl Drop for Autovacuum {
    fn drop(&mut self) {
        self.stop();
    }
}
