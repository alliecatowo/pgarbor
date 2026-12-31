//! State shared by the listener threads and every connection thread. Fully implemented, frozen (v1).
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use pgarbor::Database;

use crate::config::ServerConfig;
use crate::limits::ConnGate;
use crate::logical_repl::LogicalReplHub;
use crate::registry::ConnRegistry;

/// Everything a connection needs (module docs). Created once per [`crate::server::Server`].
pub struct Shared {
    pub db: Database,
    pub config: ServerConfig,
    /// Set by `Server::shutdown`; connection loops check it on every idle poll.
    pub stop: AtomicBool,
    /// Handler threads (pre-auth + established); capacity `max_connections * 2 + 16`.
    pub threads: Arc<ConnGate>,
    /// Established sessions; capacity `max_connections`.
    pub sessions: Arc<ConnGate>,
    pub registry: Arc<ConnRegistry>,
    /// In-process PG v3 logical replication hub (`replication=database` + `pgoutput`).
    pub logical_repl: Arc<LogicalReplHub>,
    next_conn_id: AtomicU64,
    /// Random per-process secret used to derive the salt of mock SCRAM exchanges for unknown roles.
    pub mock_secret: [u8; 32],
    /// Live `authentication_timeout` in milliseconds (updated on `SIGHUP` / `pg_reload_conf()`).
    startup_timeout_ms: AtomicU64,
    /// Live reloadable `postgresql.conf` server settings (lowest precedence beneath
    /// `postgresql.auto.conf` / `ALTER SYSTEM` and CLI `-c` overrides).
    main_conf_settings: RwLock<Vec<(String, String)>>,
}

impl Shared {
    pub fn new(db: Database, config: ServerConfig) -> Arc<Shared> {
        let mut mock_secret = [0u8; 32];
        rand::fill(&mut mock_secret);
        let max = config.max_connections;
        let startup_timeout_ms = u64::try_from(config.startup_timeout.as_millis()).unwrap_or(u64::MAX);
        let main_conf_settings = RwLock::new(config.main_conf_gucs.clone());
        Arc::new(Shared {
            db,
            config,
            stop: AtomicBool::new(false),
            threads: ConnGate::new(max.saturating_mul(2).saturating_add(16)),
            sessions: ConnGate::new(max),
            registry: ConnRegistry::new(),
            logical_repl: LogicalReplHub::new(),
            next_conn_id: AtomicU64::new(1),
            mock_secret,
            startup_timeout_ms: AtomicU64::new(startup_timeout_ms),
            main_conf_settings,
        })
    }
    /// Read a server-level setting with PostgreSQL precedence:
    /// `-c` CLI (`db.options().settings`) > `ALTER SYSTEM` / `postgresql.auto.conf` > `postgresql.conf`.
    pub fn server_setting(&self, name: &str) -> Option<String> {
        if let Some(v) = self.db.server_setting(name) {
            return Some(v);
        }
        let guard = self.main_conf_settings.read().unwrap_or_else(|e| e.into_inner());
        guard.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    }
    /// Atomically replace the reloadable `postgresql.conf` fallback settings (on `SIGHUP`).
    pub fn set_main_conf_settings(&self, settings: Vec<(String, String)>) {
        let mut guard = self.main_conf_settings.write().unwrap_or_else(|e| e.into_inner());
        *guard = settings;
    }
    /// Current `authentication_timeout` duration.
    pub fn startup_timeout(&self) -> Duration {
        Duration::from_millis(self.startup_timeout_ms.load(Ordering::Acquire))
    }
    /// Atomically update `authentication_timeout` for subsequent connections.
    pub fn set_startup_timeout(&self, timeout: Duration) {
        let ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self.startup_timeout_ms.store(ms, Ordering::Release);
    }
    pub fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.logical_repl.notify_all();
    }
    /// Next connection id (starts at 1).
    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_timeout_updates_atomically() {
        let db = Database::in_memory().expect("db");
        let mut cfg = ServerConfig::loopback("main");
        cfg.startup_timeout = Duration::from_secs(45);
        let shared = Shared::new(db, cfg);
        assert_eq!(shared.startup_timeout(), Duration::from_secs(45));
        shared.set_startup_timeout(Duration::from_secs(12));
        assert_eq!(shared.startup_timeout(), Duration::from_secs(12));
    }
}
