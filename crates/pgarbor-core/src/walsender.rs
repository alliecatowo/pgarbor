//! Live replication walsender registry (`pg_stat_replication` / `pg_stat_get_wal_senders()`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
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

#[derive(Clone, Debug)]
struct WalsenderEntry {
    token: u64,
    state: WalsenderState,
}

/// Thread-safe registry of active walsenders owned by an `Engine`.
#[derive(Clone, Debug)]
pub struct WalsenderRegistry {
    inner: Arc<Mutex<BTreeMap<SessionId, WalsenderEntry>>>,
    next_token: Arc<AtomicU64>,
}

impl Default for WalsenderRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BTreeMap::new())),
            next_token: Arc::new(AtomicU64::new(1)),
        }
    }
}

/// RAII handle that unregisters a walsender when dropped.
#[derive(Debug)]
pub struct WalsenderGuard {
    registry: WalsenderRegistry,
    pid: SessionId,
    token: u64,
}

impl Drop for WalsenderGuard {
    fn drop(&mut self) {
        self.registry.unregister_token(self.pid, self.token);
    }
}

impl WalsenderGuard {
    pub fn pid(&self) -> SessionId {
        self.pid
    }
    pub fn token(&self) -> u64 {
        self.token
    }
    pub fn update_state(&self, state: impl Into<String>) {
        self.registry.update_state_token(self.pid, self.token, state);
    }
    pub fn update_sent_lsn(&self, sent_lsn: u64) {
        self.registry.update_sent_lsn_token(self.pid, self.token, sent_lsn);
    }
    pub fn update_lsns(
        &self,
        write_lsn: u64,
        flush_lsn: u64,
        replay_lsn: u64,
        reply_time: Option<i64>,
    ) {
        self.registry.update_lsns_token(
            self.pid,
            self.token,
            write_lsn,
            flush_lsn,
            replay_lsn,
            reply_time,
        );
    }
}

fn update_monotonic_lsn(slot: &mut Option<u64>, lsn: u64) {
    if lsn == 0 {
        return;
    }
    *slot = Some(slot.map_or(lsn, |cur| cur.max(lsn)));
}

fn update_monotonic_time(slot: &mut Option<i64>, ts: Option<i64>) {
    let Some(val) = ts else {
        return;
    };
    *slot = Some(slot.map_or(val, |cur| cur.max(val)));
}

impl WalsenderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a walsender and return an RAII guard that removes it on drop.
    pub fn register(&self, mut state: WalsenderState) -> WalsenderGuard {
        let pid = state.pid;
        if state.state.is_empty() {
            state.state = "startup".to_string();
        }
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pid, WalsenderEntry { token, state });
        WalsenderGuard { registry: self.clone(), pid, token }
    }

    pub fn unregister(&self, pid: SessionId) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&pid);
    }

    fn unregister_token(&self, pid: SessionId, token: u64) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if map.get(&pid).is_some_and(|e| e.token == token) {
            map.remove(&pid);
        }
    }

    pub fn update_state(&self, pid: SessionId, state: impl Into<String>) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid) {
            entry.state.state = state.into();
        }
    }

    fn update_state_token(&self, pid: SessionId, token: u64, state: impl Into<String>) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid).filter(|e| e.token == token) {
            entry.state.state = state.into();
        }
    }

    pub fn update_sent_lsn(&self, pid: SessionId, sent_lsn: u64) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid) {
            update_monotonic_lsn(&mut entry.state.sent_lsn, sent_lsn);
        }
    }

    fn update_sent_lsn_token(&self, pid: SessionId, token: u64, sent_lsn: u64) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid).filter(|e| e.token == token) {
            update_monotonic_lsn(&mut entry.state.sent_lsn, sent_lsn);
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
            update_monotonic_lsn(&mut entry.state.write_lsn, write_lsn);
            update_monotonic_lsn(&mut entry.state.flush_lsn, flush_lsn);
            update_monotonic_lsn(&mut entry.state.replay_lsn, replay_lsn);
            update_monotonic_time(&mut entry.state.reply_time, reply_time);
        }
    }

    fn update_lsns_token(
        &self,
        pid: SessionId,
        token: u64,
        write_lsn: u64,
        flush_lsn: u64,
        replay_lsn: u64,
        reply_time: Option<i64>,
    ) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&pid).filter(|e| e.token == token) {
            update_monotonic_lsn(&mut entry.state.write_lsn, write_lsn);
            update_monotonic_lsn(&mut entry.state.flush_lsn, flush_lsn);
            update_monotonic_lsn(&mut entry.state.replay_lsn, replay_lsn);
            update_monotonic_time(&mut entry.state.reply_time, reply_time);
        }
    }

    pub fn snapshot_for_branch(&self, branch: BranchId) -> Vec<WalsenderState> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|e| e.state.branch == branch)
            .map(|e| e.state.clone())
            .collect()
    }
}
