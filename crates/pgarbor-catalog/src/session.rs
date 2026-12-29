//! [`SessionInfo`]: everything virtual relations and catalog functions need from the SESSION / ENGINE
//! layer that the catalog cannot know itself (the catalog crate depends on neither pgarbor-core nor
//! the `pgarbor` crate). The `pgarbor` crate implements it over a session; tests use
//! [`NullSessionInfo`].
//!
//! Row types here are the catalog's own mirror of the engine's diagnostics (`pgarbor_core::diag`
//! uses unix-millisecond `u64`s; here every timestamp is a `timestamptz` value: microseconds since
//! 2000-01-01 UTC, exactly `Datum::TimestampTz`). The `pgarbor` crate converts.
//!
//! Defaults: methods whose "nothing there" answer is TRUE for an engine without that feature return
//! empty collections (`prepared_statements`, `cursors`, `activity`, `locks`); methods that need
//! engine state to be truthful (`settings`, `sequence_state`) are required.
//!
//! Fully implemented, frozen (v1).
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::Datum;

/// One `pg_settings` row (PG 18 `pg_show_all_settings()`); `None` = SQL NULL.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SettingRow {
    pub name: String,
    pub setting: Option<String>,
    pub unit: Option<String>,
    pub category: String,
    pub short_desc: String,
    pub extra_desc: Option<String>,
    /// `internal`, `postmaster`, `sighup`, `superuser-backend`, `backend`, `superuser`, `user`.
    pub context: String,
    /// `bool`, `enum`, `integer`, `real`, `string`.
    pub vartype: String,
    /// `default`, `environment variable`, `configuration file`, `command line`, `client`,
    /// `override`, `session`, ...
    pub source: String,
    pub min_val: Option<String>,
    pub max_val: Option<String>,
    pub enumvals: Option<Vec<String>>,
    pub boot_val: Option<String>,
    pub reset_val: Option<String>,
    pub sourcefile: Option<String>,
    pub sourceline: Option<i32>,
    pub pending_restart: bool,
}

/// One `pg_stat_activity` row.
/// One COPY a backend is running (`pg_stat_progress_copy`). Only COPY FROM reports progress so far.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CopyProgressRow {
    pub pid: i32,
    pub datid: Oid,
    pub datname: String,
    /// The role that runs the COPY, by name (the view resolves its OID).
    /// The role that logged in.
    pub usesysid: Oid,
    pub relid: Oid,
    /// `COPY FROM` (true) or `COPY TO` (false).
    pub from: bool,
    /// `FILE` (true) or `PIPE`, the client's stream.
    pub from_file: bool,
    pub bytes_processed: u64,
    pub bytes_total: u64,
    pub tuples_processed: u64,
    pub tuples_excluded: u64,
    pub tuples_skipped: u64,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ActivityRow {
    pub datid: Oid,
    pub datname: String,
    pub pid: i32,
    /// `ProcNumber` (`pg_stat_get_backend_idset`).
    pub number: i32,
    pub leader_pid: Option<i32>,
    pub usesysid: Oid,
    pub usename: String,
    pub application_name: String,
    /// `inet` has no `Datum` variant yet (amendment pgarbor-types-03): the virtual relation emits
    /// NULL for `client_addr` until then; the text is kept here for the future.
    pub client_addr: Option<String>,
    pub client_hostname: Option<String>,
    pub client_port: Option<i32>,
    /// The address this session was reached on (None = embedded or Unix socket).
    pub server_addr: Option<String>,
    pub server_port: Option<i32>,
    pub tls: Option<pgarbor_common::serverstats::TlsStats>,
    pub backend_start: Option<i64>,
    pub xact_start: Option<i64>,
    pub query_start: Option<i64>,
    pub state_change: Option<i64>,
    pub wait_event_type: Option<String>,
    pub wait_event: Option<String>,
    pub state: Option<String>,
    pub backend_xid: Option<u64>,
    pub backend_xmin: Option<u64>,
    pub query_id: Option<i64>,
    pub query: String,
    /// `client backend` for sessions.
    pub backend_type: String,
}

/// One `pg_locks` row.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LockRow {
    pub locktype: String,
    pub database: Option<Oid>,
    pub relation: Option<Oid>,
    pub page: Option<i32>,
    pub tuple: Option<i16>,
    pub virtualxid: Option<String>,
    pub transactionid: Option<u64>,
    pub classid: Option<Oid>,
    pub objid: Option<Oid>,
    pub objsubid: Option<i16>,
    pub virtualtransaction: Option<String>,
    pub pid: Option<i32>,
    pub mode: String,
    pub granted: bool,
    pub fastpath: bool,
    pub waitstart: Option<i64>,
}

/// One `pg_prepared_statements` row (this session's prepared statements, SQL-level and protocol-level).
/// One row of `pg_prepared_xacts`.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PreparedXactRow {
    pub transaction: u64,
    pub gid: String,
    /// timestamptz: microseconds since 2000-01-01.
    pub prepared: i64,
    pub owner: Oid,
    pub database: Oid,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PreparedStatementRow {
    pub name: String,
    pub statement: String,
    pub prepare_time: i64,
    pub parameter_types: Vec<Oid>,
    /// `None` for statements without a result set.
    pub result_types: Option<Vec<Oid>>,
    /// true for SQL `PREPARE`, false for protocol-level Parse.
    pub from_sql: bool,
    pub generic_plans: i64,
    pub custom_plans: i64,
}

/// One `pg_cursors` row.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Default)]
pub struct CursorRow {
    pub name: String,
    pub statement: String,
    pub is_holdable: bool,
    pub is_binary: bool,
    pub is_scrollable: bool,
    pub creation_time: i64,
}

/// One `pgarbor_branches()` row (active branches only).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Default)]
pub struct BranchRow {
    pub name: String,
    /// Name of the branch this one was forked from; `None` for the first branch.
    pub parent: Option<String>,
    /// timestamptz µs.
    pub created: i64,
    /// Commit sequence at which the branch was forked; `None` when it has no parent.
    pub fork_point: Option<i64>,
    /// Bytes of every page reachable from the branch, shared pages included.
    pub size_bytes: i64,
    pub is_default: bool,
}

/// A branch administration request from SQL.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchOp {
    /// Fork `name` from `from` (the session's branch when `None`), or from a snapshot of it.
    Create { name: String, from: Option<String>, snapshot: Option<String> },
    /// Fork `name` from `from` (the session's branch when `None`) at a historical timestamp or LSN.
    CreateAt { name: String, from: Option<String>, at: String },
    Rename { name: String, new_name: String },
    Delete { name: String },
    /// Replace `name`'s data with its parent's head, another branch's head or one of its snapshots.
    Reset { name: String, from: Option<String>, snapshot: Option<String> },
    /// Rewind `name` to a historical timestamp or LSN, preserving the old head as an undo branch.
    Rewind { name: String, at: String, undo_name: Option<String> },
    Snapshot { branch: String, label: String },
}

/// Mutable state of a sequence (`SELECT * FROM seq`, `pg_sequences.last_value`,
/// `pg_sequence_last_value`).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceStateRow {
    /// `None` when the sequence has never been used (`is_called = false`): `pg_sequences.last_value`
    /// is NULL then, while `SELECT last_value FROM seq` shows the start value.
    pub last_value: Option<i64>,
    pub start_value: i64,
    pub log_cnt: i64,
    pub is_called: bool,
    /// The stored value whether or not the sequence was called (`pg_get_sequence_data`).
    pub stored_value: i64,
}

/// One `pgarbor_table_at` read.
// CONTRACT
/// Row representation for `pg_get_replication_slots()` and `pg_catalog.pg_replication_slots`
/// (PostgreSQL 18.7 column set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationSlotRow {
    pub slot_name: String,
    pub plugin: Option<String>,
    pub slot_type: String,
    pub datoid: Option<Oid>,
    pub temporary: bool,
    pub active: bool,
    pub active_pid: Option<i32>,
    pub xmin: Option<u64>,
    pub catalog_xmin: Option<u64>,
    pub restart_lsn: Option<u64>,
    pub confirmed_flush_lsn: Option<u64>,
    pub wal_status: String,
    pub safe_wal_size: Option<i64>,
    pub two_phase: bool,
    pub two_phase_at: Option<u64>,
    pub inactive_since: Option<i64>,
    pub conflicting: bool,
    pub invalidation_reason: Option<String>,
    pub failover: bool,
    pub synced: bool,
}

/// Row representation for `pg_stat_get_wal_senders()` and `pg_catalog.pg_stat_replication`
/// (PostgreSQL 18.7 column set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatReplicationRow {
    pub pid: i32,
    pub usesysid: Option<Oid>,
    pub usename: Option<String>,
    pub application_name: String,
    pub client_addr: Option<String>,
    pub client_hostname: Option<String>,
    pub client_port: Option<i32>,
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
    pub reply_time: Option<i64>,
}

pub struct BranchTable<'a> {
    pub branch: &'a str,
    pub table: &'a str,
    /// Columns the statement was planned against (`branch_read::relation_shape`).
    pub shape: &'a str,
    /// The reading role, on the session's own branch.
    pub role: Oid,
    pub role_name: &'a str,
    /// The session authorization identity on the session's own branch.
    pub session_role: Oid,
    pub session_role_name: &'a str,
}

/// The rows of one [`BranchTable`] read, fetched as they are pulled. Dropping it ends the read.
// CONTRACT
pub type BranchRows = Box<dyn Iterator<Item = Result<Datum>>>;

/// Session/engine services for virtual relations and catalog functions.
// CONTRACT
/// What the database file says about itself, for the `pg_control_*` functions.
#[derive(Clone, Debug)]
pub struct ControlData {
    /// The container's format version.
    pub format_version: u32,
    /// From the database's UUID.
    pub system_identifier: i64,
    pub page_size: u32,
    /// The end of the last commit; every commit is a checkpoint.
    pub commit_position: u64,
    /// When the file was last written (timestamptz µs); its creation time without a host file.
    pub modified: i64,
    pub next_oid: u32,
    pub next_xid: u64,
    pub oldest_xid: u64,
    pub oldest_active_xid: u64,
}

/// Memory a session holds, one kind of thing to a context. The first is the root; the others are its children.
#[derive(Clone, Debug)]
pub struct MemoryContext {
    pub name: &'static str,
    pub kind: &'static str,
    pub ident: Option<String>,
    /// 1-based depth in the context tree (`TopMemoryContext` = 1).
    pub level: i32,
    /// Bytes allocated for what the context counts.
    pub bytes: u64,
    /// Number of separate blocks.
    pub blocks: u64,
    /// Bytes free inside those blocks.
    pub free_bytes: u64,
    /// Free chunks on allocator freelists (always 0 for Bump contexts).
    pub free_chunks: u64,
}

pub trait SessionInfo {
    /// The oldest transaction id of the database file (`Engine::oldest_xid`).
    fn oldest_xid(&self) -> u64 {
        pgarbor_common::xid_horizon::FIRST_NORMAL_XID
    }
    /// The cumulative statistics of the database, `None` without a transaction that keeps them.
    fn statistics(&self) -> Option<&pgarbor_common::relstats::TxnStats> {
        None
    }
    /// Sends a message to the client. Sessions without a client drop it.
    fn notice(&self, _notice: pgarbor_common::PgError) {}
    /// All GUCs as `pg_settings` rows, sorted by name (PG order is by name, case-insensitively).
    fn settings(&self) -> Result<Vec<SettingRow>>;
    /// Current value of one GUC as text (`current_setting(name)`), `None` if unknown.
    fn setting(&self, name: &str) -> Result<Option<String>> {
        Ok(self.settings()?.into_iter().find(|s| s.name == name).and_then(|s| s.setting))
    }
    /// State of sequence `oid`; `None` if the sequence state does not exist.
    fn sequence_state(&self, oid: Oid) -> Result<Option<SequenceStateRow>>;
    /// The events view `view` supports (PG `relation_is_updatable`, `1 << CmdType` bits), optionally
    /// for one column. The default is none: only a session with a binder can analyze a view.
    fn view_updatable_events(&self, view: Oid, include_triggers: bool, column: Option<i16>) -> Result<i32> {
        let _ = (view, include_triggers, column);
        Ok(0)
    }
    /// `pg_stat_activity` rows visible to this session.
    fn activity(&self) -> Result<Vec<ActivityRow>> {
        Ok(Vec::new())
    }
    /// `pg_stat_progress_copy` rows: the COPY commands running in this session's branch.
    fn copy_progress(&self) -> Result<Vec<CopyProgressRow>> {
        Ok(Vec::new())
    }
    /// `pg_locks` rows.
    fn locks(&self) -> Result<Vec<LockRow>> {
        Ok(Vec::new())
    }
    /// The table's rows as records, with `read.branch`'s row visibility and privileges.
    fn table_at(&self, read: BranchTable) -> Result<BranchRows> {
        let _ = read;
        Err(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "other branches cannot be read in this session"))
    }
    /// Carry out `op`. Privileges in the session's own branch are the caller's to check; the
    /// implementation checks `role` in every other branch `op` changes or copies from.
    fn branch_admin(&self, op: BranchOp, role: &str) -> Result<()> {
        let _ = (op, role);
        Err(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "branches cannot be changed in this session"))
    }
    /// The prepared transactions of the branch (two-phase commit).
    fn prepared_xacts(&self) -> Result<Vec<PreparedXactRow>> {
        Ok(Vec::new())
    }
    /// This session's prepared statements.
    fn prepared_statements(&self) -> Result<Vec<PreparedStatementRow>> {
        Ok(Vec::new())
    }
    /// This session's open cursors.
    fn cursors(&self) -> Result<Vec<CursorRow>> {
        Ok(Vec::new())
    }
    /// Logical replication slots visible in this database engine (`pg_replication_slots`).
    fn replication_slots(&self) -> Result<Vec<ReplicationSlotRow>> {
        Ok(Vec::new())
    }
    /// Active replication walsenders visible in this database engine (`pg_stat_replication`).
    fn stat_replication(&self) -> Result<Vec<StatReplicationRow>> {
        Ok(Vec::new())
    }
    /// Name of the branch this session is on, `None` when the session has no database behind it.
    fn current_branch(&self) -> Result<Option<String>> {
        Ok(None)
    }
    /// Active branches in name order.
    fn branches(&self) -> Result<Vec<BranchRow>> {
        Ok(Vec::new())
    }
    /// Transaction start (timestamptz µs), for `now`/`today` input in `pg_input_*`. `None` when no
    /// clock is available.
    fn transaction_timestamp(&self) -> Option<i64> {
        None
    }
    /// `pg_backend_pid()`.
    fn backend_pid(&self) -> i32 {
        0
    }
    /// `pg_blocking_pids(pid)`.
    fn blocking_pids(&self, pid: i32) -> Result<Vec<i32>> {
        let _ = pid;
        Ok(Vec::new())
    }
    /// `pg_safe_snapshot_blocking_pids(pid)`.
    fn safe_snapshot_blocking_pids(&self, _pid: i32) -> Vec<i32> {
        Vec::new()
    }
    /// `pg_postmaster_start_time()` (timestamptz µs).
    fn server_start_time(&self) -> i64 {
        0
    }
    /// `pg_conf_load_time()` (timestamptz µs).
    fn config_load_time(&self) -> i64 {
        0
    }
    /// Host path of the database file, whose directory is the data directory; `None` without a host file.
    fn database_file(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// `None` for a view that is not backed by a database file.
    fn control_data(&self) -> Result<Option<ControlData>> {
        Ok(None)
    }
    /// `(roident, remote_lsn, local_lsn)` of the replication origins that have progress.
    fn replication_progress(&self) -> Result<Vec<(Oid, u64, u64)>> {
        Ok(Vec::new())
    }
    /// `pg_backend_memory_contexts`.
    fn memory_contexts(&self) -> Result<Vec<MemoryContext>> {
        Ok(Vec::new())
    }
    /// `current_query()` (text of the statement being executed).
    fn current_query(&self) -> Option<String> {
        None
    }
    /// The session's temp schema OID, if one exists (`pg_my_temp_schema()`; 0 when none).
    fn temp_namespace(&self) -> Option<Oid> {
        None
    }
}

/// A [`SessionInfo`] with no settings, no activity and no sequence state: for unit tests of
/// producers that do not touch those.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullSessionInfo;

impl SessionInfo for NullSessionInfo {
    fn settings(&self) -> Result<Vec<SettingRow>> {
        Ok(Vec::new())
    }
    fn sequence_state(&self, _oid: Oid) -> Result<Option<SequenceStateRow>> {
        Ok(None)
    }
}
