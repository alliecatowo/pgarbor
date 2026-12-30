//! PGArbor-to-PGArbor distributed streaming replication (`docs/design/next-generation.md` §6,
//! units R2 and R5; `contracts/amendments/pgarbor-repl-01.md`).
//!
//! ## Wire protocol
//! Dedicated TCP stream (distinct from the PostgreSQL v3 listener so `replication=true` on the
//! SQL port continues to fail closed with `0A000`). Both peers start with the 8-byte greeting
//! `b"PGAREP\x01\0"`. Every subsequent frame is:
//! `tag(u8) | len(u32 BE) | checksum([u8; 8]) | payload([u8; len])`,
//! where `checksum` is the first 8 bytes of `SHA-256(tag || len_be || payload)` and `len` is
//! bounded against [`MAX_REPL_FRAME_LEN`] before allocating.
//!
//! ## Directory metadata (forward-compatible `M*` keys)
//! - `Mwriter_id`: 16-byte random writer id assigned on primary start / promotion.
//! - `Mwriter_epoch`: u64 LE monotonically bumped by `promote` (stale primaries fail loudly).
//! - `Mpage_generation`: u64 LE bumped whenever page IDs are renumbered by compaction.
//! - `Mwriter_history`: bounded list of `(writer_id, max_commit_seq)` proving lineage.
//! - `Mstandby_mode`: 1-byte marker (`1` = standby, `0`/absent = writable primary).
//! - `Mpromoted_from`: audit record of the writer replaced by `promote`.
//! - `H<branch_id><commit_seq BE>`: canonical commit history entries (traced and remapped by
//!   `pgarbor_branches::BranchRootResolver` during `compact()` and `reclaim_punch()`).

use pgarbor_common::{PgError, Result, SqlState};

/// 8-byte connection greeting identifying the PGArbor streaming replication protocol v1.
pub const REPL_MAGIC: [u8; 8] = *b"PGAREP\x01\0";
/// Protocol version embedded in greeting and Hello/Welcome payloads.
pub const REPL_PROTOCOL_VERSION: u32 = 1;
/// Upper bound on any single replication frame payload (64 MiB), checked before allocation.
pub const MAX_REPL_FRAME_LEN: usize = 64 * 1024 * 1024;
/// Maximum number of lineage entries retained in `Mwriter_history`.
pub const MAX_WRITER_HISTORY: usize = 256;
/// Default grace period before standby reclaim punches unmarked pages (10 minutes).
pub const DEFAULT_RECLAIM_GRACE_SECS: u64 = 600;
/// Default `wal_receiver_timeout` (PostgreSQL 18.7 default: 60000 ms; 0 disables).
pub const DEFAULT_WAL_RECEIVER_TIMEOUT_MS: u64 = 60_000;
/// Default `wal_receiver_status_interval` (PostgreSQL 18.7 default: 10 s = 10000 ms; 0 disables).
pub const DEFAULT_WAL_RECEIVER_STATUS_INTERVAL_MS: u64 = 10_000;

/// Directory metadata keys (forward-compatible `M*` namespace).
pub const META_WRITER_ID: &[u8] = b"Mwriter_id";
pub const META_WRITER_EPOCH: &[u8] = b"Mwriter_epoch";
pub const META_PAGE_GENERATION: &[u8] = b"Mpage_generation";
pub const META_WRITER_HISTORY: &[u8] = b"Mwriter_history";
pub const META_STANDBY_MODE: &[u8] = b"Mstandby_mode";
pub const META_PROMOTED_FROM: &[u8] = b"Mpromoted_from";

/// Lineage entry recording the highest commit sequence known to belong to `writer_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriterHistoryEntry {
    pub writer_id: [u8; 16],
    pub max_commit_seq: u64,
}

/// Replication identity stored in a container's directory tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationIdentity {
    pub db_uuid: [u8; 16],
    pub writer_id: [u8; 16],
    pub writer_epoch: u64,
    pub page_generation: u64,
    pub commit_seq: u64,
    pub page_count: u64,
    pub standby_mode: bool,
    pub writer_history: Vec<WriterHistoryEntry>,
}

/// Commit-level history entry replicated alongside page batches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub branch_id: [u8; 16],
    pub commit_seq: u64,
    pub unix_us: i64,
    pub data_root: u64,
    pub directory_root: u64,
    pub extra_databases: Vec<(u32, u64)>,
}

/// Synchronous replication wait policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SyncReplMode {
    /// Return immediately after local durable fsync.
    #[default]
    Async,
    /// Wait (without holding the primary's writer mutex) until `min_standbys` connected
    /// standbys report a durable flush at or past `commit_seq`.
    Sync { min_standbys: usize, timeout: std::time::Duration },
}

/// Outcome of waiting for synchronous standby flush acknowledgment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncAckResult {
    pub commit_seq: u64,
    pub acked_standbys: usize,
    pub waited: std::time::Duration,
}

/// Configuration for the primary's replication streaming endpoint.
#[derive(Clone, Debug)]
pub struct ReplicationServerConfig {
    pub host: String,
    pub port: u16,
    pub sync_mode: SyncReplMode,
    pub poll_interval: std::time::Duration,
    pub io_timeout: std::time::Duration,
    pub max_standbys: usize,
    pub allow_full_copy_fallback: bool,
    /// Optional shared authentication token required from connecting standbys before `Hello`.
    pub auth_token: Option<String>,
    /// Allow binding to non-loopback addresses without an `auth_token` (discouraged).
    pub allow_nonloopback: bool,
}

impl Default for ReplicationServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 0,
            sync_mode: SyncReplMode::Async,
            poll_interval: std::time::Duration::from_millis(25),
            io_timeout: std::time::Duration::from_secs(30),
            max_standbys: 32,
            allow_full_copy_fallback: false,
            auth_token: None,
            allow_nonloopback: false,
        }
    }
}

/// Configuration for a standby follower (`pgarbor standby --primary <url> --data <file>`).
#[derive(Clone)]
pub struct StandbyConfig {
    pub primary_url: String,
    pub data_path: std::path::PathBuf,
    pub read_host: String,
    pub read_port: u16,
    pub auth: pgarbor_wire::AuthPolicy,
    pub max_connections: usize,
    pub allow_nonloopback: bool,
    pub reclaim_interval: std::time::Duration,
    pub reclaim_grace: std::time::Duration,
    pub reclaim_report_only: bool,
    pub reconnect_interval: std::time::Duration,
    pub io_timeout: std::time::Duration,
    /// Maximum wait time to receive data from the sending server (`Duration::ZERO` disables).
    pub wal_receiver_timeout: std::time::Duration,
    /// Interval between periodic status `Ack` reports while idle (`Duration::ZERO` disables).
    pub wal_receiver_status_interval: std::time::Duration,
    /// Strictly `false` by default so diverged sources fail loudly.
    pub allow_full_copy: bool,
    /// Optional fixed standby id (generated randomly and persisted otherwise).
    pub standby_id: Option<[u8; 16]>,
    /// Optional shared authentication token sent to the primary before `Hello`.
    pub auth_token: Option<String>,
    /// Optional hook called immediately before sending each durable flush `Ack`.
    #[cfg(not(target_arch = "wasm32"))]
    pub before_ack: Option<std::sync::Arc<dyn Fn(u64) + Send + Sync>>,
}

impl std::fmt::Debug for StandbyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandbyConfig")
            .field("primary_url", &self.primary_url)
            .field("data_path", &self.data_path)
            .field("read_host", &self.read_host)
            .field("read_port", &self.read_port)
            .field("auth", &self.auth)
            .field("max_connections", &self.max_connections)
            .field("allow_nonloopback", &self.allow_nonloopback)
            .field("reclaim_interval", &self.reclaim_interval)
            .field("reclaim_grace", &self.reclaim_grace)
            .field("reclaim_report_only", &self.reclaim_report_only)
            .field("reconnect_interval", &self.reconnect_interval)
            .field("io_timeout", &self.io_timeout)
            .field("wal_receiver_timeout", &self.wal_receiver_timeout)
            .field("wal_receiver_status_interval", &self.wal_receiver_status_interval)
            .field("allow_full_copy", &self.allow_full_copy)
            .field("standby_id", &self.standby_id)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl StandbyConfig {
    pub fn new(primary_url: impl Into<String>, data_path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            primary_url: primary_url.into(),
            data_path: data_path.into(),
            read_host: "127.0.0.1".to_string(),
            read_port: 0,
            auth: pgarbor_wire::AuthPolicy::Auto,
            max_connections: 100,
            allow_nonloopback: false,
            reclaim_interval: std::time::Duration::from_secs(60),
            reclaim_grace: std::time::Duration::from_secs(DEFAULT_RECLAIM_GRACE_SECS),
            reclaim_report_only: false,
            reconnect_interval: std::time::Duration::from_millis(250),
            io_timeout: std::time::Duration::from_secs(30),
            wal_receiver_timeout: std::time::Duration::from_millis(DEFAULT_WAL_RECEIVER_TIMEOUT_MS),
            wal_receiver_status_interval: std::time::Duration::from_millis(
                DEFAULT_WAL_RECEIVER_STATUS_INTERVAL_MS,
            ),
            allow_full_copy: false,
            standby_id: None,
            auth_token: None,
            #[cfg(not(target_arch = "wasm32"))]
            before_ack: None,
        }
    }

    /// Apply `wal_receiver_timeout` and `wal_receiver_status_interval` from `db`'s server GUCs.
    pub fn with_database_gucs(mut self, db: &pgarbor::Database) -> Self {
        if let Some(raw) = db.server_setting("wal_receiver_timeout") {
            self.wal_receiver_timeout = parse_guc_duration_ms(&raw, self.wal_receiver_timeout);
        }
        if let Some(raw) = db.server_setting("wal_receiver_status_interval") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(secs) = trimmed.parse::<u64>()
                    && let Some(ms) = secs.checked_mul(1_000)
                {
                    self.wal_receiver_status_interval = std::time::Duration::from_millis(ms);
                }
            } else {
                self.wal_receiver_status_interval =
                    parse_guc_duration_ms(&raw, self.wal_receiver_status_interval);
            }
        }
        self
    }
}

/// Parse a PG duration GUC value (`"0"`, plain integer ms, or integer with `ms|s|min|h|d` unit)
/// into a [`std::time::Duration`], returning `default` for unparsable or overflowing input.
pub fn parse_guc_duration_ms(raw: &str, default: std::time::Duration) -> std::time::Duration {
    let trimmed = raw.trim();
    let split = trimmed.find(|c: char| !c.is_ascii_digit()).unwrap_or(trimmed.len());
    if split == 0 {
        return default;
    }
    let Ok(number) = trimmed[..split].parse::<u64>() else {
        return default;
    };
    let unit = trimmed[split..].trim().to_ascii_lowercase();
    let multiplier_ms: Option<u64> = match unit.as_str() {
        "" | "ms" => Some(1),
        "s" => Some(1_000),
        "min" => Some(60_000),
        "h" => Some(3_600_000),
        "d" => Some(86_400_000),
        "us" => {
            return number
                .checked_add(999)
                .map_or(default, |n| std::time::Duration::from_millis(if number == 0 { 0 } else { n / 1_000 }));
        }
        _ => None,
    };
    let Some(multiplier) = multiplier_ms else {
        return default;
    };
    match number.checked_mul(multiplier) {
        Some(ms) => std::time::Duration::from_millis(ms),
        None => default,
    }
}

/// Snapshot of standby replication progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandbyStatus {
    pub standby_id: [u8; 16],
    pub db_uuid: [u8; 16],
    pub writer_id: [u8; 16],
    pub writer_epoch: u64,
    pub page_generation: u64,
    pub applied_commit_seq: u64,
    pub applied_page_count: u64,
    pub history_entries: usize,
    pub connected: bool,
    pub batches_applied: u64,
}

/// Report from one independent standby reclaim pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimReport {
    pub total_pages: u64,
    pub reachable_pages: u64,
    pub unmarked_pages: u64,
    pub candidates_waiting: u64,
    pub punched_pages: u64,
    pub punched_bytes: u64,
    pub punch_supported: bool,
    pub report_only: bool,
}

/// Outcome of promoting a standby to a writable primary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromoteReport {
    pub old_writer_id: [u8; 16],
    pub new_writer_id: [u8; 16],
    pub old_writer_epoch: u64,
    pub new_writer_epoch: u64,
    pub page_generation: u64,
    pub commit_seq: u64,
    pub history_entries_imported: usize,
}

/// Parse a primary replication URL (`pgarbor-repl://host:port`, `postgres://host:port`, or `host:port`).
pub fn parse_primary_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "primary URL must not be empty"));
    }
    let without_scheme = if let Some(rest) = trimmed.strip_prefix("pgarbor-repl://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("postgres://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("postgresql://") {
        rest
    } else if trimmed.contains("://") {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unsupported replication URL scheme in \"{trimmed}\""),
        ));
    } else {
        trimmed
    };
    let authority = without_scheme.split(['/', '?']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("missing host:port in primary URL \"{trimmed}\""),
        ));
    }
    let (host, port_str) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some((h, after)) = rest.split_once("]:") else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("missing port in primary URL \"{trimmed}\""),
            ));
        };
        (format!("[{h}]"), after)
    } else {
        let Some((h, p)) = host_port.rsplit_once(':') else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("missing port in primary URL \"{trimmed}\""),
            ));
        };
        (h.to_string(), p)
    };
    if host.is_empty() || host == "[]" {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("missing host in primary URL \"{trimmed}\""),
        ));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid port \"{port_str}\" in primary URL \"{trimmed}\""),
        )
    })?;
    if port == 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("port must be nonzero in primary URL \"{trimmed}\""),
        ));
    }
    Ok(format!("{host}:{port}"))
}

/// Format a 16-byte id as lowercase hex.
pub fn hex16(id: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in id {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Parse a `host:port` replication listen address (accepting IPv6 `[::1]:port` and port `0`).
pub fn parse_listen_addr(raw: &str) -> Result<(String, u16)> {
    let trimmed = raw.trim();
    let normalized = parse_primary_url_or_zero(trimmed)?;
    Ok(normalized)
}

fn parse_primary_url_or_zero(trimmed: &str) -> Result<(String, u16)> {
    if trimmed.is_empty() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "replication listen address must not be empty"));
    }
    let (host, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((h, after)) = rest.split_once("]:") else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid replication listen address \"{trimmed}\": expected [host]:port"),
            ));
        };
        (h.to_string(), after)
    } else {
        let Some((h, p)) = trimmed.rsplit_once(':') else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid replication listen address \"{trimmed}\": expected host:port"),
            ));
        };
        (h.to_string(), p)
    };
    if host.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("missing host in replication listen address \"{trimmed}\""),
        ));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid port \"{port_str}\" in replication listen address \"{trimmed}\""),
        )
    })?;
    Ok((host, port))
}

pub mod capsule;
pub mod shadow;
#[cfg(not(target_arch = "wasm32"))]
pub mod meta;
#[cfg(not(target_arch = "wasm32"))]
pub mod object_store;
#[cfg(not(target_arch = "wasm32"))]
mod object_store_codec;
#[cfg(not(target_arch = "wasm32"))]
pub mod primary;
#[cfg(not(target_arch = "wasm32"))]
pub mod protocol;
#[cfg(not(target_arch = "wasm32"))]
pub mod reclaim;
#[cfg(not(target_arch = "wasm32"))] pub mod oci_store;
#[cfg(not(target_arch = "wasm32"))] pub mod s3_store;
#[cfg(not(target_arch = "wasm32"))]
pub mod standby;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

#[cfg(not(target_arch = "wasm32"))]
pub use meta::{
    bump_page_generation, init_primary_identity, read_identity, record_history_entry,
    validate_follower_lineage, validate_stale_primary_rejoin,
};
#[cfg(not(target_arch = "wasm32"))]
pub use object_store::{
    read_manifest, restore_to, sync_database, sync_snapshot, verify_store, LocalObjectStore,
    ObjStoreManifest, ObjStoreRestoreReport, ObjStoreSyncReport, ObjStoreVerifyReport,
    ObjectStore, SegmentKind, SegmentMeta, MANIFEST_KEY,
};
#[cfg(not(target_arch = "wasm32"))]
pub use primary::{ReplicatedServer, ReplicationServer, SyncAckHub};
#[cfg(not(target_arch = "wasm32"))]
pub use protocol::HelloMsg;
#[cfg(not(target_arch = "wasm32"))]
pub use standby::{promote_database, promote_file, StandbyNode};

#[cfg(target_arch = "wasm32")]
fn wasm_unimplemented<T>() -> Result<T> {
    Err(PgError::unimplemented(
        "REPL-WASM",
        "PGArbor streaming replication requires TCP sockets and OS files",
    ))
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Default)]
pub struct SyncAckHub;

#[cfg(target_arch = "wasm32")]
pub struct ReplicationServer;

#[cfg(target_arch = "wasm32")]
impl ReplicationServer {
    pub fn start(_db: pgarbor::Database, _cfg: ReplicationServerConfig) -> Result<Self> {
        wasm_unimplemented()
    }
    pub fn local_addr(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([127, 0, 0, 1], 0))
    }
    pub fn url(&self) -> String {
        String::new()
    }
    pub fn hub(&self) -> std::sync::Arc<SyncAckHub> {
        std::sync::Arc::new(SyncAckHub)
    }
    pub fn notify_commit(&self, _commit_seq: u64) {}
    pub fn wait_for_sync_ack(&self, _commit_seq: u64) -> Result<SyncAckResult> {
        wasm_unimplemented()
    }
    pub fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
pub struct ReplicatedServer;

#[cfg(target_arch = "wasm32")]
impl ReplicatedServer {
    pub fn start(
        _db: pgarbor::Database,
        _cfg: pgarbor_wire::ServerConfig,
        _repl_cfg: ReplicationServerConfig,
    ) -> Result<Self> {
        wasm_unimplemented()
    }
}

#[cfg(target_arch = "wasm32")]
pub struct StandbyNode;

#[cfg(target_arch = "wasm32")]
impl StandbyNode {
    pub fn start(_cfg: StandbyConfig) -> Result<Self> {
        wasm_unimplemented()
    }
}

#[cfg(target_arch = "wasm32")]
pub fn promote_file(_path: &std::path::Path, _verify: pgarbor::VerifyLevel) -> Result<PromoteReport> {
    wasm_unimplemented()
}
