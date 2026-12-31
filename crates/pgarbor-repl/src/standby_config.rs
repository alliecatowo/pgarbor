//! Standby follower configuration (`StandbyConfig`) and GUC duration/conninfo parsers.

use crate::{
    parse_primary_url_inner, DEFAULT_MAX_STANDBY_ARCHIVE_DELAY_MS,
    DEFAULT_MAX_STANDBY_STREAMING_DELAY_MS, DEFAULT_RECLAIM_GRACE_SECS,
    DEFAULT_RECOVERY_MIN_APPLY_DELAY_MS, DEFAULT_STANDBY_RECONNECT_INTERVAL_MS,
    DEFAULT_WAL_RECEIVER_STATUS_INTERVAL_MS, DEFAULT_WAL_RECEIVER_TIMEOUT_MS,
    DEFAULT_WAL_RETRIEVE_RETRY_INTERVAL_MS,
};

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
            .finish_non_exhaustive()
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
            reclaim_interval: std::time::Duration::from_mins(1),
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
