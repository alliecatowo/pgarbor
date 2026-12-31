//! Live replication walsender registry (`pg_stat_replication` / `pg_stat_get_wal_senders()`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::SessionId;
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState};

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

    /// Atomically register a walsender only if active count is below `max_wal_senders`.
    ///
    /// Returns PG 18.7 exact `53300` (`too_many_connections`) when the limit is reached.
    pub fn try_register(
        &self,
        mut state: WalsenderState,
        max_wal_senders: usize,
    ) -> Result<WalsenderGuard> {
        let pid = state.pid;
        if state.state.is_empty() {
            state.state = "startup".to_string();
        }
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= max_wal_senders && !map.contains_key(&pid) {
            return Err(PgError::new(
                SqlState::TOO_MANY_CONNECTIONS,
                format!("number of requested standby connections exceeds max_wal_senders (currently {max_wal_senders})"),
            ));
        }
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        map.insert(pid, WalsenderEntry { token, state });
        Ok(WalsenderGuard { registry: self.clone(), pid, token })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(pid: i32, state: &str) -> WalsenderState {
        WalsenderState {
            pid: SessionId(pid),
            branch: BranchId([0; 16]),
            usesysid: Some(10),
            usename: Some("repl".to_string()),
            application_name: "app".to_string(),
            client_addr: None,
            client_hostname: None,
            client_port: None,
            backend_start: 100,
            backend_xmin: None,
            state: state.to_string(),
            sent_lsn: None,
            write_lsn: None,
            flush_lsn: None,
            replay_lsn: None,
            write_lag: None,
            flush_lag: None,
            replay_lag: None,
            sync_priority: 0,
            sync_state: "async".to_string(),
            reply_time: None,
        }
    }

    #[test]
    fn try_register_enforces_max_wal_senders_53300() {
        let reg = WalsenderRegistry::new();
        let err0 = reg.try_register(sample_state(1, "startup"), 0).unwrap_err();
        assert_eq!(err0.sqlstate.code(), "53300");
        assert_eq!(err0.message, "number of requested standby connections exceeds max_wal_senders (currently 0)");

        let g1 = reg.try_register(sample_state(1, "streaming"), 2).expect("slot 1");
        let _g2 = reg.try_register(sample_state(2, "streaming"), 2).expect("slot 2");
        let err2 = reg.try_register(sample_state(3, "startup"), 2).unwrap_err();
        assert_eq!(err2.sqlstate.code(), "53300");
        assert_eq!(err2.message, "number of requested standby connections exceeds max_wal_senders (currently 2)");

        // Same PID may replace its own slot without exceeding max_wal_senders.
        let _g1_new = reg.try_register(sample_state(1, "catchup"), 2).expect("reuse pid 1");
        drop(g1);
        assert_eq!(reg.snapshot_for_branch(BranchId([0; 16])).len(), 2);

        drop(_g1_new);
        let _g3 = reg.try_register(sample_state(3, "startup"), 2).expect("slot freed");
    }

    #[test]
    fn empty_state_defaults_to_startup() {
        let reg = WalsenderRegistry::new();
        let _g1 = reg.register(sample_state(1, ""));
        let _g2 = reg.register(sample_state(2, "streaming"));
        let snap = reg.snapshot_for_branch(BranchId([0; 16]));
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].state, "startup");
        assert_eq!(snap[1].state, "streaming");
    }

    #[test]
    fn stale_guard_updates_and_drop_ignored_after_pid_reuse() {
        let reg = WalsenderRegistry::new();
        let old = reg.register(sample_state(42, "streaming"));
        let new = reg.register(sample_state(42, "catchup"));
        assert_ne!(old.token(), new.token());

        // Stale guard updates must be ignored.
        old.update_state("stopping");
        old.update_sent_lsn(999);
        old.update_lsns(998, 997, 996, Some(9999));

        let snap = reg.snapshot_for_branch(BranchId([0; 16]));
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].state, "catchup");
        assert_eq!(snap[0].sent_lsn, None);
        assert_eq!(snap[0].write_lsn, None);
        assert_eq!(snap[0].flush_lsn, None);
        assert_eq!(snap[0].replay_lsn, None);
        assert_eq!(snap[0].reply_time, None);

        // Dropping the stale guard must not remove the new registration.
        drop(old);
        assert_eq!(reg.snapshot_for_branch(BranchId([0; 16])).len(), 1);

        // New guard updates apply normally and dropping it removes the entry.
        new.update_state("streaming");
        new.update_sent_lsn(50);
        let snap = reg.snapshot_for_branch(BranchId([0; 16]));
        assert_eq!(snap[0].state, "streaming");
        assert_eq!(snap[0].sent_lsn, Some(50));

        drop(new);
        assert!(reg.snapshot_for_branch(BranchId([0; 16])).is_empty());
    }

    #[test]
    fn update_lsns_ignores_zero_and_is_monotonic() {
        let reg = WalsenderRegistry::new();
        let g = reg.register(sample_state(7, "streaming"));

        // Initial zero / None updates leave slots as None.
        g.update_sent_lsn(0);
        g.update_lsns(0, 0, 0, None);
        let s = &reg.snapshot_for_branch(BranchId([0; 16]))[0];
        assert_eq!(s.sent_lsn, None);
        assert_eq!(s.write_lsn, None);
        assert_eq!(s.flush_lsn, None);
        assert_eq!(s.replay_lsn, None);
        assert_eq!(s.reply_time, None);

        // Non-zero values populate slots.
        g.update_sent_lsn(100);
        g.update_lsns(90, 80, 70, Some(500));

        // Zero, None, and smaller values never regress.
        g.update_sent_lsn(0);
        g.update_sent_lsn(50);
        g.update_lsns(0, 40, 0, None);
        g.update_lsns(89, 79, 69, Some(499));
        let s = &reg.snapshot_for_branch(BranchId([0; 16]))[0];
        assert_eq!(s.sent_lsn, Some(100));
        assert_eq!(s.write_lsn, Some(90));
        assert_eq!(s.flush_lsn, Some(80));
        assert_eq!(s.replay_lsn, Some(70));
        assert_eq!(s.reply_time, Some(500));

        // Larger values advance monotonically.
        g.update_sent_lsn(120);
        g.update_lsns(110, 0, 95, Some(600));
        let s = &reg.snapshot_for_branch(BranchId([0; 16]))[0];
        assert_eq!(s.sent_lsn, Some(120));
        assert_eq!(s.write_lsn, Some(110));
        assert_eq!(s.flush_lsn, Some(80));
        assert_eq!(s.replay_lsn, Some(95));
        assert_eq!(s.reply_time, Some(600));

        // Registry-level non-token methods also stay monotonic and ignore zero.
        reg.update_sent_lsn(SessionId(7), 0);
        reg.update_lsns(SessionId(7), 10, 10, 10, Some(100));
        let s = &reg.snapshot_for_branch(BranchId([0; 16]))[0];
        assert_eq!(s.sent_lsn, Some(120));
        assert_eq!(s.write_lsn, Some(110));
        assert_eq!(s.flush_lsn, Some(80));
        assert_eq!(s.replay_lsn, Some(95));
        assert_eq!(s.reply_time, Some(600));
    }
}
