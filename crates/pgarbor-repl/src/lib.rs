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
/// Default `recovery_min_apply_delay` (PostgreSQL 18.7 default: 0 ms).
pub const DEFAULT_RECOVERY_MIN_APPLY_DELAY_MS: u64 = 0;
/// Default `wal_retrieve_retry_interval` (PostgreSQL 18.7 default: 5000 ms).
pub const DEFAULT_WAL_RETRIEVE_RETRY_INTERVAL_MS: u64 = 5_000;
/// Default `max_standby_streaming_delay` (PostgreSQL 18.7 default: 30000 ms; -1 disables).
pub const DEFAULT_MAX_STANDBY_STREAMING_DELAY_MS: u64 = 30_000;
/// Default `max_standby_archive_delay` (PostgreSQL 18.7 default: 30000 ms; -1 disables).
pub const DEFAULT_MAX_STANDBY_ARCHIVE_DELAY_MS: u64 = 30_000;
/// Fast default retry interval used by `StandbyConfig::new` so existing tests reconnect quickly.
pub const DEFAULT_STANDBY_RECONNECT_INTERVAL_MS: u64 = 200;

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
    /// Parsed `synchronous_standby_names` specification (PG 18.7 grammar).
    pub synchronous_standby_names: SyncStandbyNames,
    /// Validated physical standby slot names from `synchronized_standby_slots`.
    pub synchronized_standby_slots: Vec<String>,
    /// Configured `archive_timeout` (`Duration::ZERO` disables).
    pub archive_timeout: std::time::Duration,
    /// Configured `debug_logical_replication_streaming` (`buffered` | `immediate`).
    pub debug_logical_replication_streaming: DebugLogicalReplStreaming,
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
            synchronous_standby_names: SyncStandbyNames::Disabled,
            synchronized_standby_slots: Vec::new(),
            archive_timeout: std::time::Duration::from_secs(DEFAULT_ARCHIVE_TIMEOUT_SECS),
            debug_logical_replication_streaming: DebugLogicalReplStreaming::default(),
            auth_token: None,
            allow_nonloopback: false,
        }
    }
}

pub mod standby_config;
pub use standby_config::{parse_guc_duration_ms, parse_primary_conninfo_addr, StandbyConfig};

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
    parse_primary_url_inner(raw, None)
}

fn parse_primary_url_inner(raw: &str, default_port: Option<u16>) -> Result<String> {
    let bad = |msg: String| PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad("primary URL must not be empty".to_string()));
    }
    let without_scheme = if let Some(rest) = ["pgarbor-repl://", "postgres://", "postgresql://"]
        .iter()
        .find_map(|s| trimmed.get(..s.len()).filter(|p| p.eq_ignore_ascii_case(s)).map(|_| &trimmed[s.len()..]))
    {
        rest
    } else if trimmed.contains("://") {
        return Err(bad(format!("unsupported replication URL scheme in \"{trimmed}\"")));
    } else {
        trimmed
    };
    let authority = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() {
        return Err(bad(format!("missing host:port in primary URL \"{trimmed}\"")));
    }
    let (host, port_str) = if let Some(rest) = host_port.strip_prefix('[') {
        if let Some((h, after)) = rest.split_once("]:") {
            (format!("[{h}]"), Some(after))
        } else if let Some(h) = rest.strip_suffix(']') {
            (format!("[{h}]"), None)
        } else {
            return Err(bad(format!("missing port in primary URL \"{trimmed}\"")));
        }
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        (h.to_string(), Some(p))
    } else {
        (host_port.to_string(), None)
    };
    if host.is_empty() || host == "[]" {
        return Err(bad(format!("missing host in primary URL \"{trimmed}\"")));
    }
    let port: u16 = match (port_str, default_port) {
        (Some(""), _) => return Err(bad(format!("invalid empty port in primary URL \"{trimmed}\""))),
        (Some(p), _) => p.parse().map_err(|_| bad(format!("invalid port \"{p}\" in primary URL \"{trimmed}\"")))?,
        (None, Some(d)) => d,
        (None, None) => return Err(bad(format!("missing port in primary URL \"{trimmed}\""))),
    };
    if port == 0 {
        return Err(bad(format!("port must be nonzero in primary URL \"{trimmed}\"")));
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
pub mod sync_standby;
pub use sync_standby::{
    parse_archive_timeout, parse_synchronized_standby_slots, validate_slot_name,
    DebugLogicalReplStreaming, SyncStandbyMember, SyncStandbyMethod, SyncStandbyNames,
    SyncStandbyState, DEFAULT_ARCHIVE_TIMEOUT_SECS, MAX_ARCHIVE_TIMEOUT_SECS,
};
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
