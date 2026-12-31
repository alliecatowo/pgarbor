//! `SyncAckHub`: coordinates commit wakeups and synchronous standby flush acknowledgments
//! using its own `Mutex` + `Condvar`, independent of the container's writer mutex.
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pgarbor_common::{PgError, Result, SqlState};

use crate::{SyncAckResult, SyncReplMode, SyncStandbyNames};

#[derive(Debug, Default)]
struct SyncAckState {
    latest_commit_seq: u64,
    standby_flushed: HashMap<[u8; 16], u64>,
    standby_names: HashMap<[u8; 16], String>,
    standby_conn_gen: HashMap<[u8; 16], u64>,
    next_conn_gen: u64,
    stop: bool,
}

/// Coordinates commit wakeups and synchronous standby flush acknowledgments using its own
/// `Mutex` + `Condvar`, completely independent of the container's writer mutex.
#[derive(Debug, Default)]
pub struct SyncAckHub {
    state: Mutex<SyncAckState>,
    cv: Condvar,
}

impl SyncAckHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Notify replication senders that the primary committed `commit_seq` (writer lock already released).
    pub fn notify_primary_commit(&self, commit_seq: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if commit_seq > st.latest_commit_seq {
            st.latest_commit_seq = commit_seq;
        }
        self.cv.notify_all();
    }

    /// Wait briefly for `latest_commit_seq > after_seq` or shutdown.
    pub(crate) fn wait_for_commit_advance(&self, after_seq: u64, timeout: Duration) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stop || guard.latest_commit_seq > after_seq {
            return !guard.stop;
        }
        let (guard, _) = self.cv.wait_timeout(guard, timeout).unwrap_or_else(|e| e.into_inner());
        !guard.stop
    }

    /// Record a durable flush ack from a connected standby matching `expected_epoch`.
    pub fn record_ack(&self, standby_id: [u8; 16], writer_epoch: u64, expected_epoch: u64, flushed_seq: u64) {
        if writer_epoch != expected_epoch {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = st.standby_flushed.entry(standby_id).or_insert(0);
        if flushed_seq > *entry {
            *entry = flushed_seq;
            self.cv.notify_all();
        }
    }

    /// Wait until `min_standbys` standbys have durably flushed `commit_seq`.
    /// Never acquires the primary's writer mutex so concurrent writers make progress.
    pub fn wait_for_sync_ack(&self, commit_seq: u64, mode: &SyncReplMode) -> Result<SyncAckResult> {
        let (min_standbys, timeout) = match mode {
            SyncReplMode::Async => {
                return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
            }
            SyncReplMode::Sync { min_standbys, timeout } => (*min_standbys, *timeout),
        };
        if min_standbys == 0 {
            return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
        }
        let start = Instant::now();
        let deadline = start.checked_add(timeout);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let acked = guard.standby_flushed.values().filter(|&&s| s >= commit_seq).count();
            if acked >= min_standbys {
                return Ok(SyncAckResult {
                    commit_seq,
                    acked_standbys: acked,
                    waited: start.elapsed(),
                });
            }
            if guard.stop {
                return Err(PgError::new(
                    SqlState::ADMIN_SHUTDOWN,
                    format!("server shutting down while waiting for synchronous standby acknowledgment of commit {commit_seq}"),
                ));
            }
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                return Err(PgError::new(
                    SqlState::QUERY_CANCELED,
                    format!(
                        "timed out waiting for synchronous standby acknowledgment of commit {commit_seq} (acked {acked}/{min_standbys})"
                    ),
                ));
            }
            let remaining = deadline.map_or(Duration::from_secs(3600), |d| d.saturating_duration_since(now));
            let (next, _) = self.cv.wait_timeout(guard, remaining).unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Record the `application_name` associated with a connected standby id.
    pub fn register_standby_name(&self, standby_id: [u8; 16], application_name: impl Into<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.standby_names.insert(standby_id, application_name.into());
        self.cv.notify_all();
    }

    /// Claim ownership of `standby_id` for a streaming connection; prevents a slower disconnect from wiping a reconnect.
    pub(crate) fn register_standby_conn(&self, standby_id: [u8; 16]) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.next_conn_gen = st.next_conn_gen.wrapping_add(1).max(1);
        let conn_gen = st.next_conn_gen;
        st.standby_conn_gen.insert(standby_id, conn_gen);
        conn_gen
    }

    /// Remove a disconnected standby only if `conn_gen` still owns `standby_id`.
    pub(crate) fn unregister_standby_conn(&self, standby_id: [u8; 16], conn_gen: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.standby_conn_gen.get(&standby_id).copied() != Some(conn_gen) {
            return;
        }
        st.standby_conn_gen.remove(&standby_id);
        let r1 = st.standby_flushed.remove(&standby_id).is_some();
        let r2 = st.standby_names.remove(&standby_id).is_some();
        if r1 || r2 {
            self.cv.notify_all();
        }
    }

    /// Remove a disconnected standby from both flush tracking and name registration.
    pub fn unregister_standby(&self, standby_id: [u8; 16]) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.standby_conn_gen.remove(&standby_id);
        let r1 = st.standby_flushed.remove(&standby_id).is_some();
        let r2 = st.standby_names.remove(&standby_id).is_some();
        if r1 || r2 {
            self.cv.notify_all();
        }
    }

    /// Wait until `sync_names` (PG 18.7 `synchronous_standby_names`) is satisfied for `commit_seq`.
    /// Never acquires the primary's writer mutex.
    pub fn wait_for_sync_standby_ack(
        &self,
        commit_seq: u64,
        sync_names: &SyncStandbyNames,
        timeout: Duration,
    ) -> Result<SyncAckResult> {
        if !sync_names.is_enabled() {
            return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
        }
        let start = Instant::now();
        let deadline = start.checked_add(timeout);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let mut standbys: Vec<(&str, u64)> = guard
                .standby_flushed
                .iter()
                .map(|(id, &seq)| (guard.standby_names.get(id).map_or("", String::as_str), seq))
                .collect();
            for (id, name) in &guard.standby_names {
                if !guard.standby_flushed.contains_key(id) {
                    standbys.push((name.as_str(), 0));
                }
            }
            let acked = sync_names.acked_standbys_for_commit(commit_seq, &standbys);
            if sync_names.is_commit_satisfied(commit_seq, &standbys) {
                return Ok(SyncAckResult { commit_seq, acked_standbys: acked, waited: start.elapsed() });
            }
            if guard.stop {
                return Err(PgError::new(
                    SqlState::ADMIN_SHUTDOWN,
                    format!("server shutting down while waiting for synchronous standby acknowledgment of commit {commit_seq}"),
                ));
            }
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                return Err(PgError::new(
                    SqlState::QUERY_CANCELED,
                    format!(
                        "timed out waiting for synchronous standby acknowledgment of commit {commit_seq} (acked {acked}/{})",
                        sync_names.required_standbys()
                    ),
                ));
            }
            let remaining = deadline.map_or(Duration::from_secs(3600), |d| d.saturating_duration_since(now));
            let (next, _) = self.cv.wait_timeout(guard, remaining).unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    pub fn standby_positions(&self) -> Vec<([u8; 16], u64)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = st.standby_flushed.iter().map(|(&k, &v)| (k, v)).collect();
        out.sort_unstable();
        out
    }

    pub fn request_stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        self.cv.notify_all();
    }

    pub fn is_stopping(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stop
    }
}
