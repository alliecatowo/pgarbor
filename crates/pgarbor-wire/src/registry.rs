//! Registry of live connections for graceful shutdown and diagnostics. Fully implemented, frozen (v1).
//!
//! `Server::shutdown` must unblock threads that sit in a socket read or inside a long statement:
//! 1. `terminate_all()`: `CancelToken::terminate()` on every registered session (executor loops see
//!    it and fail with FATAL 57P01);
//! 2. after the grace period `close_all_sockets()`: `Stream::shutdown_both()` on a clone of each
//!    socket (a blocked `read` returns EOF; nothing relies on signals).
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor::CancelToken;

use crate::transport::Stream;

/// Snapshot of one live session for `status` and expiry sweep diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub conn_id: u64,
    pub user: String,
    pub branch: String,
    pub branch_id: Option<String>,
    pub connected_unix_ms: u64,
}

struct Entry {
    socket: Stream,
    token: Option<CancelToken>,
    user: String,
    branch: String,
    branch_id: Option<String>,
    connected_unix_ms: u64,
}

/// Live connections by connection id.
#[derive(Default)]
pub struct ConnRegistry {
    conns: Mutex<HashMap<u64, Entry>>,
}

/// Removes the entry on drop.
pub struct RegistryGuard {
    registry: Arc<ConnRegistry>,
    conn_id: u64,
}

impl ConnRegistry {
    pub fn new() -> Arc<ConnRegistry> {
        Arc::new(ConnRegistry::default())
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Entry>> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Register `socket` (a `try_clone` of the connection's stream).
    pub fn register(self: &Arc<Self>, conn_id: u64, socket: Stream) -> RegistryGuard {
        let connected_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.lock().insert(
            conn_id,
            Entry {
                socket,
                token: None,
                user: String::new(),
                branch: String::new(),
                branch_id: None,
                connected_unix_ms,
            },
        );
        RegistryGuard { registry: Arc::clone(self), conn_id }
    }
    /// Attach the session's cancel token and user once the session exists.
    pub fn set_session(&self, conn_id: u64, token: CancelToken, user: &str) {
        if let Some(e) = self.lock().get_mut(&conn_id) {
            e.token = Some(token);
            e.user = user.to_string();
        }
    }
    /// Record which branch a connection is bound to (for cross-branch status and expiry sweep).
    pub fn set_session_branch(&self, conn_id: u64, branch: &str, branch_id: Option<&str>) {
        if let Some(e) = self.lock().get_mut(&conn_id) {
            e.branch = branch.to_string();
            e.branch_id = branch_id.map(str::to_string);
        }
    }
    /// Return snapshots of all active sessions across all branches.
    pub fn sessions(&self) -> Vec<SessionSnapshot> {
        let mut out: Vec<SessionSnapshot> = self
            .lock()
            .iter()
            .map(|(&conn_id, e)| SessionSnapshot {
                conn_id,
                user: e.user.clone(),
                branch: e.branch.clone(),
                branch_id: e.branch_id.clone(),
                connected_unix_ms: e.connected_unix_ms,
            })
            .collect();
        out.sort_by_key(|s| s.conn_id);
        out
    }
    /// Count active sessions bound to `branch_id`.
    pub fn sessions_on_branch(&self, branch_id: &str) -> usize {
        self.lock()
            .values()
            .filter(|e| e.branch_id.as_deref() == Some(branch_id))
            .count()
    }
    /// True if any active session is bound to `branch_id`.
    pub fn has_sessions_on_branch(&self, branch_id: &str) -> bool {
        self.sessions_on_branch(branch_id) > 0
    }
    /// Terminate all sessions bound to `branch_id`, returning how many were signaled.
    pub fn terminate_branch(&self, branch_id: &str) -> usize {
        let mut signaled = 0usize;
        for e in self.lock().values() {
            if e.branch_id.as_deref() == Some(branch_id) {
                if let Some(t) = &e.token {
                    t.terminate();
                    signaled += 1;
                }
            }
        }
        signaled
    }
    pub fn len(&self) -> usize {
        self.lock().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Ask every established session to terminate (FATAL 57P01).
    pub fn terminate_all(&self) {
        for e in self.lock().values() {
            if let Some(t) = &e.token {
                t.terminate();
            }
        }
    }
    /// Close every socket (unblocks reads).
    pub fn close_all_sockets(&self) {
        for e in self.lock().values() {
            let _ = e.socket.shutdown_both();
        }
    }
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        self.registry.lock().remove(&self.conn_id);
    }
}
