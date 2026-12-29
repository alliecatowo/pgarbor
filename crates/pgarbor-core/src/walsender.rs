//! Live replication walsender registry (`pg_stat_replication` / `pg_stat_get_wal_senders()`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::SessionId;
use pgarbor_common::{BranchId, Oid};

/// Snapshot of one active logical/streaming replication walsender.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalsenderState {
    pub pid: SessionId,
    pub branch: BranchId,
    pub usesysid: Option<Oid>,
    pub usename: Option<String>,
    pub application_name: String,
    pub client_addr: Option<String>,
    pub client_hostname: Option<String>,
    pub client_port: Option<i32>,
    /// Microseconds since PostgreSQL epoch (2000-01-01 00:00:00 UTC).
    pub backend_start: i64,
    pub backend_xmin: Option<u64>,
    pub state: String,
    pub sent_lsn: Option<u64>,
    pub write_lsn: Option<u64>,
    pub flush_lsn: Option<u64>,
    pub replay_lsn: Option<u64>,
    pub write_lag: Option<i64>,
    pub flush_lag: Option<i64>,
    pub replay_lag: Option<i64>,
    pub sync_priority: i32,
    pub sync_state: String,
    /// Microseconds since PostgreSQL epoch (2000-01-01 00:00:00 UTC).
    pub reply_time: Option<i64>,
}

/// Thread-safe registry of active walsenders owned by an `Engine`.
#[derive(Clone, Debug, Default)]
pub struct WalsenderRegistry {
    inner: Arc<Mutex<BTreeMap<SessionId, WalsenderState>>>,
}

/// RAII handle that unregisters a walsender when dropped.
#[derive(Debug)]
pub struct WalsenderGuard {
    registry: WalsenderRegistry,
    pid: SessionId,
}

impl Drop for WalsenderGuard {
    fn drop(&mut self) {
        self.registry.unregister(self.pid);
    }
}

impl WalsenderGuard {
    pub fn pid(&self) -> SessionId {
        self.pid
    }
    pub fn update_state(&self, state: impl Into<String>) {
        self.registry.update_state(self.pid, state);
    }
    pub fn update_sent_lsn(&self, sent_lsn: u64) {
        self.registry.update_sent_lsn(self.pid, sent_lsn);
    }
    pub fn update_lsns(
        &self,
        write_lsn: u64,
        flush_lsn: u64,
        replay_lsn: u64,
        reply_time: Option<i64>,
    ) {
        self.registry
            .update_lsns(self.pid, write_lsn, flush_lsn, replay_lsn, reply_time);
    }
}

impl WalsenderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a walsender and return an RAII guard that removes it on drop.
    pub fn register(&self, state: WalsenderState) -> WalsenderGuard {
        let pid = state.pid;
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pid, state);
        WalsenderGuard { registry: self.clone(), pid }
    }

    pub fn unregister(&self, pid: SessionId) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&pid);
    }

    pub fn update_state(&self, pid: SessionId, state: impl Into<String>) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid) {
            entry.state = state.into();
        }
    }

    pub fn update_sent_lsn(&self, pid: SessionId, sent_lsn: u64) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid) {
            entry.sent_lsn = Some(sent_lsn);
        }
    }

    pub fn update_lsns(
        &self,
        pid: SessionId,
        write_lsn: u64,
        flush_lsn: u64,
        replay_lsn: u64,
        reply_time: Option<i64>,
    ) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid) {
            entry.write_lsn = Some(write_lsn);
            entry.flush_lsn = Some(flush_lsn);
            entry.replay_lsn = Some(replay_lsn);
            entry.reply_time = reply_time;
        }
    }

    pub fn snapshot_for_branch(&self, branch: BranchId) -> Vec<WalsenderState> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|w| w.branch == branch)
            .cloned()
            .collect()
    }
}
