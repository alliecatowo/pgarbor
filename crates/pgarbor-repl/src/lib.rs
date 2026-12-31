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
    /// Minimum delay before applying an incoming commit batch (`Duration::ZERO` disables).
    pub recovery_min_apply_delay: std::time::Duration,
    /// Backoff interval before reconnecting after a replication disconnect.
    pub wal_retrieve_retry_interval: std::time::Duration,
    /// Maximum delay before canceling conflicting standby reads (`None` = `-1`/unlimited).
    pub max_standby_streaming_delay: Option<std::time::Duration>,
    /// Maximum delay before canceling conflicting archive-recovery reads (`None` = `-1`/unlimited).
    pub max_standby_archive_delay: Option<std::time::Duration>,
    /// Create a temporary replication slot if `primary_slot_name` is unset.
    pub wal_receiver_create_temp_slot: bool,
    /// Allow read-only connections and queries during recovery (`hot_standby`).
    pub hot_standby: bool,
    /// Send standby query xmin feedback to the primary (`hot_standby_feedback`).
    pub hot_standby_feedback: bool,
    /// Synchronize logical failover replication slots from the primary (`sync_replication_slots`).
    pub sync_replication_slots: bool,
    /// Connection string used to connect to the sending primary (`primary_conninfo`).
    pub primary_conninfo: String,
    /// Replication slot name configured on the sending primary (`primary_slot_name`).
    pub primary_slot_name: String,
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
            .field("recovery_min_apply_delay", &self.recovery_min_apply_delay)
            .field("wal_retrieve_retry_interval", &self.wal_retrieve_retry_interval)
            .field("max_standby_streaming_delay", &self.max_standby_streaming_delay)
            .field("max_standby_archive_delay", &self.max_standby_archive_delay)
            .field("wal_receiver_create_temp_slot", &self.wal_receiver_create_temp_slot)
            .field("hot_standby", &self.hot_standby)
            .field("hot_standby_feedback", &self.hot_standby_feedback)
            .field("sync_replication_slots", &self.sync_replication_slots)
            .field("primary_conninfo", &if !self.primary_conninfo.is_empty() { "[SET]" } else { "" })
            .field("primary_slot_name", &self.primary_slot_name)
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
            wal_receiver_status_interval: std::time::Duration::from_millis(DEFAULT_WAL_RECEIVER_STATUS_INTERVAL_MS),
            recovery_min_apply_delay: std::time::Duration::from_millis(DEFAULT_RECOVERY_MIN_APPLY_DELAY_MS),
            wal_retrieve_retry_interval: std::time::Duration::from_millis(DEFAULT_STANDBY_RECONNECT_INTERVAL_MS),
            max_standby_streaming_delay: Some(std::time::Duration::from_millis(DEFAULT_MAX_STANDBY_STREAMING_DELAY_MS)),
            max_standby_archive_delay: Some(std::time::Duration::from_millis(DEFAULT_MAX_STANDBY_ARCHIVE_DELAY_MS)),
            wal_receiver_create_temp_slot: false,
            hot_standby: true,
            hot_standby_feedback: false,
            sync_replication_slots: false,
            primary_conninfo: String::new(),
            primary_slot_name: String::new(),
            allow_full_copy: false,
            standby_id: None,
            auth_token: None,
            #[cfg(not(target_arch = "wasm32"))]
            before_ack: None,
        }
    }

    /// Build a [`StandbyConfig`] initialized with PostgreSQL 18.7 defaults (including
    /// `wal_retrieve_retry_interval = 5000ms`) and apply values from `lookup`.
    pub fn from_guc_lookup(
        data_path: impl Into<std::path::PathBuf>,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let mut cfg = Self::new("", data_path);
        cfg.wal_retrieve_retry_interval =
            std::time::Duration::from_millis(DEFAULT_WAL_RETRIEVE_RETRY_INTERVAL_MS);
        cfg.apply_guc_lookup(lookup);
        cfg
    }

    /// Apply standby replication GUCs from `lookup`.
    /// When `primary_url` is empty, `primary_conninfo` populates it via [`parse_primary_conninfo_addr`].
    pub fn apply_guc_lookup(&mut self, lookup: impl Fn(&str) -> Option<String>) {
        if let Some(raw) = lookup("wal_receiver_timeout") {
            self.wal_receiver_timeout = parse_guc_duration_ms(&raw, self.wal_receiver_timeout);
        }
        if let Some(raw) = lookup("wal_receiver_status_interval") {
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
        if let Some(raw) = lookup("recovery_min_apply_delay") {
            self.recovery_min_apply_delay =
                parse_guc_duration_ms(&raw, self.recovery_min_apply_delay);
        }
        if let Some(raw) = lookup("wal_retrieve_retry_interval") {
            let parsed = parse_guc_duration_ms(&raw, self.wal_retrieve_retry_interval);
            self.wal_retrieve_retry_interval = parsed.max(std::time::Duration::from_millis(1));
            self.reconnect_interval = self.wal_retrieve_retry_interval;
        }
        if let Some(raw) = lookup("max_standby_streaming_delay") {
            self.max_standby_streaming_delay =
                parse_optional_guc_duration_ms(&raw, self.max_standby_streaming_delay);
        }
        if let Some(raw) = lookup("max_standby_archive_delay") {
            self.max_standby_archive_delay = parse_optional_guc_duration_ms(&raw, self.max_standby_archive_delay);
        }
        if let Some(raw) = lookup("wal_receiver_create_temp_slot") {
            self.wal_receiver_create_temp_slot = parse_guc_bool(&raw, self.wal_receiver_create_temp_slot);
        }
        if let Some(raw) = lookup("hot_standby") {
            self.hot_standby = parse_guc_bool(&raw, self.hot_standby);
        }
        if let Some(raw) = lookup("hot_standby_feedback") {
            self.hot_standby_feedback = parse_guc_bool(&raw, self.hot_standby_feedback);
        }
        if let Some(raw) = lookup("sync_replication_slots") {
            self.sync_replication_slots = parse_guc_bool(&raw, self.sync_replication_slots);
        }
        if let Some(raw) = lookup("primary_conninfo") {
            self.primary_conninfo = raw;
            if self.primary_url.trim().is_empty()
                && let Some(addr) = parse_primary_conninfo_addr(&self.primary_conninfo)
            {
                self.primary_url = addr;
            }
        }
        if let Some(raw) = lookup("primary_slot_name") {
            self.primary_slot_name = raw;
        }
    }

    /// Apply standby replication GUCs from `db`'s server settings.
    pub fn with_database_gucs(mut self, db: &pgarbor::Database) -> Self {
        self.apply_guc_lookup(|name| db.server_setting(name));
        self
    }
}

fn parse_guc_bool(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" | "t" | "y" => true,
        "off" | "false" | "no" | "0" | "f" | "n" => false,
        _ => default,
    }
}

fn parse_optional_guc_duration_ms(
    raw: &str,
    default: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    let trimmed = raw.trim();
    if trimmed == "-1"
        || trimmed.strip_prefix("-1").is_some_and(|r| r.trim().eq_ignore_ascii_case("ms"))
    {
        return None;
    }
    let sentinel = std::time::Duration::MAX;
    let parsed = parse_guc_duration_ms(trimmed, sentinel);
    if parsed == sentinel || parsed.as_millis() > i32::MAX as u128 { default } else { Some(parsed) }
}

/// Extract `host:port` from a `primary_conninfo` string in either URL form
/// (`postgres://`, `postgresql://`, `pgarbor://`, `pgarbor-repl://`) or libpq
/// keyword/value syntax (including single-quoted values with `\'` and `\\` escapes).
pub fn parse_primary_conninfo_addr(conninfo: &str) -> Option<String> {
    let trimmed = conninfo.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_url = ["postgres://", "postgresql://", "pgarbor://", "pgarbor-repl://"]
        .iter()
        .any(|s| trimmed.get(..s.len()).is_some_and(|p| p.eq_ignore_ascii_case(s)));
    if is_url {
        let normalized = if trimmed.get(..10).is_some_and(|p| p.eq_ignore_ascii_case("pgarbor://")) {
            format!("pgarbor-repl://{}", &trimmed[10..])
        } else {
            trimmed.to_string()
        };
        return parse_primary_url_inner(&normalized, Some(5432)).ok();
    }
    let mut chars = trimmed.chars().peekable();
    let mut host: Option<String> = None;
    let mut hostaddr: Option<String> = None;
    let mut port: Option<String> = None;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        let mut key = String::new();
        while let Some(&ch) = chars.peek() {
            if ch == '=' || ch.is_ascii_whitespace() {
                break;
            }
            key.push(ch);
            chars.next();
        }
        while chars.peek().is_some_and(char::is_ascii_whitespace) {
            chars.next();
        }
        if key.is_empty() || chars.next() != Some('=') {
            return None;
        }
        while chars.peek().is_some_and(char::is_ascii_whitespace) {
            chars.next();
        }
        let mut val = String::new();
        if chars.peek() == Some(&'\'') {
            chars.next();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    val.push(chars.next()?);
                } else if ch == '\'' {
                    closed = true;
                    break;
                } else {
                    val.push(ch);
                }
            }
            if !closed {
                return None;
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_ascii_whitespace() {
                    break;
                }
                chars.next();
                if ch == '\\' {
                    val.push(chars.next()?);
                } else {
                    val.push(ch);
                }
            }
        }
        match key.as_str() {
            "host" => host = Some(val),
            "hostaddr" => hostaddr = Some(val),
            "port" => port = Some(val),
            _ => {}
        }
    }
    let resolved_host = host
        .filter(|h| !h.is_empty())
        .or_else(|| hostaddr.filter(|h| !h.is_empty()))?;
    let port_str = port.filter(|p| !p.is_empty()).unwrap_or_else(|| "5432".to_string());
    let port_num: u16 = port_str.parse().ok()?;
    if port_num == 0 {
        return None;
    }
    let formatted_host = if resolved_host.contains(':') && !resolved_host.starts_with('[') {
        format!("[{resolved_host}]")
    } else {
        resolved_host
    };
    Some(format!("{formatted_host}:{port_num}"))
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
    SyncStandbyMember, SyncStandbyMethod, SyncStandbyNames, SyncStandbyState,
    DEFAULT_ARCHIVE_TIMEOUT_SECS, MAX_ARCHIVE_TIMEOUT_SECS,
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
