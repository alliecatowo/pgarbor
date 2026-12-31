//! PostgreSQL 18.7 parsers, validators, and standby matchers for replication/archiving GUCs:
//! - `synchronous_standby_names` (`syncrep_gram.y` / `syncrep_scanner.l` / `syncrep.c`)
//! - `synchronized_standby_slots` (`ReplicationSlotValidateName` list)
//! - `sync_replication_slots` (cross-GUC validation with `hot_standby_feedback` and `primary_slot_name`)
//! - `archive_timeout` (`guc_table.rs` base unit `s`, range `0..=1073741823`)
//! - `debug_logical_replication_streaming` (`buffered` | `immediate`)
//!
//! Pure grammar/slot-name/enum validators live in `pgarbor_common::sync_standby_syntax` so
//! `pgarbor-repl`, `pgarbor-exec`, and `pgarbor` share a single source of truth.

use std::time::Duration;

use pgarbor_common::{PgError, Result, SqlState};
pub use pgarbor_common::sync_standby_syntax::{
    parse_synchronized_standby_slots, validate_slot_name, DebugLogicalReplStreaming,
    SyncStandbyMember, SyncStandbyMethod, SyncStandbyNames, SyncStandbyState, MAX_SLOT_NAME_LEN,
};

use crate::{ReplicationServerConfig, StandbyConfig};

/// Default `archive_timeout` in seconds (PostgreSQL 18.7 default: `0`, disabled).
pub const DEFAULT_ARCHIVE_TIMEOUT_SECS: u64 = 0;
/// Maximum `archive_timeout` in seconds (PostgreSQL 18.7 `max_val`: `1073741823`).
pub const MAX_ARCHIVE_TIMEOUT_SECS: u64 = 1_073_741_823;

fn bad_param(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

/// Parse and validate PostgreSQL 18.7 `archive_timeout` using the canonical `guc_table.rs`
/// definition (`unit: "s"`, range `0..=1073741823`; `0` disables).
pub fn parse_archive_timeout(raw: &str) -> Result<Duration> {
    let def = pgarbor::guc_def::find_def("archive_timeout")
        .ok_or_else(|| PgError::internal("missing archive_timeout GUC definition"))?;
    let secs = pgarbor::guc_value::parse_int(def, raw)?;
    let secs_u64 = u64::try_from(secs).map_err(|_| {
        bad_param(format!(
            "{secs} s is outside the valid range for parameter \"archive_timeout\" (0 s .. {MAX_ARCHIVE_TIMEOUT_SECS} s)"
        ))
    })?;
    Ok(Duration::from_secs(secs_u64))
}

/// Validate `sync_replication_slots` and `primary_slot_name` on a [`StandbyConfig`].
pub fn validate_standby_slot_sync(cfg: &StandbyConfig) -> Result<()> {
    let slot_name = cfg.primary_slot_name.trim();
    if cfg.sync_replication_slots {
        if !cfg.hot_standby_feedback {
            return Err(bad_param("bad configuration for slot synchronization")
                .with_detail("\"sync_replication_slots\" requires \"hot_standby_feedback\" to be enabled."));
        }
        if slot_name.is_empty() {
            return Err(bad_param("bad configuration for slot synchronization")
                .with_detail("\"sync_replication_slots\" requires \"primary_slot_name\" to be specified."));
        }
    }
    if !slot_name.is_empty() {
        validate_slot_name(slot_name)?;
    }
    Ok(())
}

/// Returns `true` when `wal_receiver_create_temp_slot` takes effect (`primary_slot_name` is empty).
pub fn standby_uses_temp_slot(cfg: &StandbyConfig) -> bool {
    cfg.wal_receiver_create_temp_slot && cfg.primary_slot_name.trim().is_empty()
}

impl ReplicationServerConfig {
    /// Build a [`ReplicationServerConfig`] initialized with PostgreSQL 18.7 defaults and apply
    /// replication/archiving GUCs from `lookup`, failing loudly on invalid values.
    pub fn from_guc_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let mut cfg = Self::default();
        cfg.apply_guc_lookup(lookup)?;
        Ok(cfg)
    }

    /// Apply `synchronous_standby_names`, `synchronized_standby_slots`, `archive_timeout`, and
    /// `debug_logical_replication_streaming` from `lookup`, failing loudly on invalid values.
    pub fn apply_guc_lookup(&mut self, lookup: impl Fn(&str) -> Option<String>) -> Result<()> {
        if let Some(raw) = lookup("synchronous_standby_names") {
            self.synchronous_standby_names = SyncStandbyNames::parse(&raw)?;
        }
        if let Some(raw) = lookup("synchronized_standby_slots") {
            self.synchronized_standby_slots = parse_synchronized_standby_slots(&raw)?;
        }
        if let Some(raw) = lookup("archive_timeout") {
            self.archive_timeout = parse_archive_timeout(&raw)?;
        }
        if let Some(raw) = lookup("debug_logical_replication_streaming") {
            self.debug_logical_replication_streaming = DebugLogicalReplStreaming::parse(&raw)?;
        }
        self.validate()
    }

    /// Apply replication/archiving GUCs from `db`'s server settings.
    pub fn with_database_gucs(mut self, db: &pgarbor::Database) -> Result<Self> {
        self.apply_guc_lookup(|name| db.server_setting(name))?;
        Ok(self)
    }

    /// Validate all configured replication/archiving GUC fields against PostgreSQL 18.7 bounds.
    pub fn validate(&self) -> Result<()> {
        for slot in &self.synchronized_standby_slots {
            validate_slot_name(slot)?;
        }
        if self.archive_timeout.as_secs() > MAX_ARCHIVE_TIMEOUT_SECS
            || (self.archive_timeout.as_secs() == MAX_ARCHIVE_TIMEOUT_SECS
                && self.archive_timeout.subsec_nanos() > 0)
        {
            return Err(bad_param(format!(
                "archive_timeout exceeds maximum allowed value of {MAX_ARCHIVE_TIMEOUT_SECS} s"
            )));
        }
        Ok(())
    }
}

impl StandbyConfig {
    /// Validate slot synchronization and slot name settings against PostgreSQL 18.7 rules.
    pub fn validate(&self) -> Result<()> {
        validate_standby_slot_sync(self)
    }

    /// Returns `true` when `wal_receiver_create_temp_slot` is enabled and no permanent
    /// `primary_slot_name` is configured.
    pub fn uses_temp_slot(&self) -> bool {
        standby_uses_temp_slot(self)
    }
}

#[cfg(test)]
#[path = "sync_standby_tests.rs"]
mod tests;
