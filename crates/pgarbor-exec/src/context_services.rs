//! [`EngineServices`], [`CreateLogicalSlotRequest`], and [`NoServices`], split from `context.rs`.

use pgarbor_catalog::session::{
    ActivityRow, BranchOp, BranchRow, BranchRows, BranchTable, CopyProgressRow, CursorRow, LockRow,
    PreparedStatementRow, PreparedXactRow,
};
use pgarbor_common::{Oid, PgError, Result};

use super::{GucAccess, PlAnalysis, PlSearchPath, PlSqlCachedPlan, PlStatementKey, SessionKey, SessionPrepared};

/// Engine/session services that never need the transaction (implemented by the `pgarbor` crate
/// over `pgarbor_core::{diag, Engine}` and the session's own tables). Defaults describe "nothing
/// there" so tests only override what they exercise.
// CONTRACT
pub trait EngineServices {
    /// Publish the progress of the COPY this session runs (`pg_stat_progress_copy`); `None` clears it.
    fn publish_copy_progress(&self, _progress: Option<pgarbor_core::session::CopyProgress>) {}
    /// A transaction ended mid-statement: apply or discard what the session held for it
    /// (notifications, large object descriptors).
    fn transaction_ended(&self, _committed: bool) {}
    /// An internal subtransaction (a PL/pgSQL block with an EXCEPTION clause) starts.
    fn subtransaction_started(&self) {}
    /// The innermost internal subtransaction ended: keep or discard what the session holds for it.
    fn subtransaction_ended(&self, _rolled_back: bool) {}
    /// The name a session prints for a compiled function in CONTEXT lines: `current` when the
    /// definition `version` is first compiled, and that same text afterwards whatever the
    /// search_path has become (PG `fn_signature`).
    fn compiled_signature(&self, _version: u64, current: String) -> String {
        current
    }
    /// The `transform_null_equals` under which this session analysed a PL/pgSQL statement, `None`
    /// if it has not under this resolved search path, or a catalog change has invalidated that
    /// analysis since (amendment pgarbor-exec-plpgsql-analysis).
    fn plpgsql_analysis(&self, _key: &PlStatementKey, _search_path: &PlSearchPath, _snapshot: &pgarbor_catalog::CatalogSnapshot) -> Option<bool> {
        None
    }
    /// Remember a successful analysis, for [`Self::plpgsql_analysis`].
    fn plpgsql_analyzed(&self, _key: PlStatementKey, _analysis: PlAnalysis) {}
    /// A cached plan for a non-inlined SQL function statement.
    fn plsql_plan(&self, _key: &PlStatementKey, _search_path: &PlSearchPath, _snapshot: &pgarbor_catalog::CatalogSnapshot) -> Option<(bool, pgarbor_plan::Plan)> {
        None
    }
    /// Remember a compiled SQL function statement plan, for [`Self::plsql_plan`].
    fn plsql_planned(&self, _key: PlStatementKey, _entry: PlSqlCachedPlan) {}
    /// `CREATE OR REPLACE FUNCTION` rewrote this routine: PG compiles it again even when nothing
    /// in it changed, so its analyses are forgotten.
    fn forget_plpgsql_analyses(&self, _function: Oid) {}
    /// The session's prepared statement `name`, for `CREATE TABLE AS EXECUTE` run by a function.
    fn prepared_statement(&self, _name: &str) -> Option<SessionPrepared> {
        None
    }
    /// `PREPARE` run by a function: the session stores the statement once the running one ends.
    /// 42P05 if the name is taken.
    fn prepare_statement(&self, _prepare: pgarbor_sql::ir::BoundPrepare) -> Result<()> {
        Err(PgError::unimplemented("EXE-06", "PREPARE inside a function"))
    }
    /// `DEALLOCATE` run by a function; `None` is `ALL`. 26000 if no statement has the name.
    fn deallocate_statement(&self, _name: Option<&str>) -> Result<()> {
        Err(PgError::unimplemented("EXE-06", "DEALLOCATE inside a function"))
    }
    /// `pg_backend_pid()`.
    /// Tells the sessions of this process apart, whatever their databases: what a session keeps outside its
    /// transactions, such as cursors, goes by it.
    fn session_key(&self) -> SessionKey {
        self.backend_pid() as SessionKey
    }
    fn backend_pid(&self) -> i32 {
        0
    }
    fn activity(&self) -> Result<Vec<ActivityRow>> {
        Ok(Vec::new())
    }
    /// `pg_stat_progress_copy` rows: the COPY commands running in this branch.
    fn copy_progress(&self) -> Result<Vec<CopyProgressRow>> {
        Ok(Vec::new())
    }
    fn locks(&self) -> Result<Vec<LockRow>> {
        Ok(Vec::new())
    }
    /// This session's prepared statements (`pg_prepared_statements`).
    fn prepared_xacts(&self) -> Result<Vec<PreparedXactRow>> {
        Ok(Vec::new())
    }
    fn prepared_statements(&self) -> Result<Vec<PreparedStatementRow>> {
        Ok(Vec::new())
    }
    fn cursors(&self) -> Result<Vec<CursorRow>> {
        Ok(Vec::new())
    }
    /// Logical replication slots visible in this database engine (`pg_replication_slots`).
    fn replication_slots(&self) -> Result<Vec<pgarbor_catalog::session::ReplicationSlotRow>> {
        Ok(Vec::new())
    }
    /// Active replication walsenders visible in this database engine (`pg_stat_replication`).
    fn stat_replication(&self) -> Result<Vec<pgarbor_catalog::session::StatReplicationRow>> {
        Ok(Vec::new())
    }
    /// Create a logical replication slot (`pg_create_logical_replication_slot`).
    fn create_logical_replication_slot(
        &self,
        _req: &CreateLogicalSlotRequest<'_>,
    ) -> Result<(String, u64)> {
        Err(PgError::unimplemented("TYP-42", "pg_create_logical_replication_slot without a server"))
    }
    /// Drop a logical replication slot (`pg_drop_replication_slot`).
    fn drop_replication_slot(
        &self,
        _name: &str,
        _role_oid: Oid,
        _is_superuser: bool,
    ) -> Result<()> {
        Err(PgError::unimplemented("TYP-42", "pg_drop_replication_slot without a server"))
    }
    fn current_branch(&self) -> Result<Option<String>> {
        Ok(None)
    }
    fn branches(&self) -> Result<Vec<BranchRow>> {
        Ok(Vec::new())
    }
    /// `pgarbor_table_at`; `settings` are the session's values the read should inherit.
    fn table_at(&self, _read: BranchTable, _settings: Vec<(String, String)>) -> Result<BranchRows> {
        Err(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "other branches cannot be read in this session"))
    }
    fn branch_admin(&self, _op: BranchOp, _role: &str) -> Result<()> {
        Err(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "branches cannot be changed in this session"))
    }
    fn blocking_pids(&self, _pid: i32) -> Result<Vec<i32>> {
        Ok(Vec::new())
    }
    fn safe_snapshot_blocking_pids(&self, _pid: i32) -> Vec<i32> {
        Vec::new()
    }
    fn replication_origins(&self) -> Option<&dyn crate::replication_origin::ReplicationOrigins> {
        None
    }
    /// The memory the session holds for prepared statements and cursors.
    fn held_memory(&self) -> Vec<pgarbor_catalog::session::MemoryContext> {
        Vec::new()
    }
    fn server_log(&self, _message: &str) {}
    /// Ask the backend `pid` to log its memory contexts; false when there is none.
    fn request_memory_log(&self, _pid: i32) -> bool {
        false
    }
    /// Host path of the database file, whose directory is the data directory of server-side file names;
    /// `None` without a host file (amendment exec-large-object-files).
    fn database_file(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// timestamptz µs since 2000-01-01.
    fn server_start_time(&self) -> i64 {
        0
    }
    fn config_load_time(&self) -> i64 {
        0
    }
    /// `pg_reload_conf()`: load the server configuration again, moving [`Self::config_load_time`].
    /// The default 0A000 is for hosts without a server configuration.
    fn reload_config(&self) -> Result<()> {
        Err(PgError::unimplemented("EXE-10", "pg_reload_conf in this session"))
    }
    /// Text of the top-level statement being executed (`current_query()`).
    fn current_query(&self) -> Option<String> {
        None
    }
    /// The name of the role that the backend `pid` logged in as; `None` when this session sees no such backend.
    fn backend_role(&self, _pid: i32) -> Option<Oid> {
        None
    }
    /// `pg_cancel_backend(pid)` (`terminate = false`) / `pg_terminate_backend(pid)` (`true`).
    /// Returns false when no such backend. The caller has checked the rights of the current user.
    fn cancel_backend(&self, _pid: i32, _terminate: bool) -> Result<bool> {
        Ok(false)
    }
    /// `pg_notify(channel, payload)` / `NOTIFY`: queue until the transaction commits.
    fn notify(&self, _channel: &str, _payload: &str) -> Result<()> {
        Ok(())
    }
    /// `LISTEN channel` inside SPI: queue until the transaction commits.
    fn listen(&self, _channel: &str) -> Result<()> {
        Ok(())
    }
    /// Load a built-in library inside SPI (`LOAD 'name'`), returning any warnings raised.
    fn load_library(&self, _guc: &dyn GucAccess, _file: &str, _is_superuser: bool) -> Result<Vec<PgError>> {
        Err(PgError::internal("LOAD requires a session"))
    }
    /// `UNLISTEN channel` / `UNLISTEN *` (`None`) inside SPI: queue until the transaction commits.
    fn unlisten(&self, _channel: Option<&str>) -> Result<()> {
        Ok(())
    }
    /// `DISCARD PLANS` inside SPI: clear cached plans for this session.
    fn discard_plans(&self) -> Result<()> {
        Ok(())
    }
    /// `DISCARD SEQUENCES` inside SPI: clear per-session sequence memory (`currval`/`lastval`).
    fn discard_sequences(&self) -> Result<()> {
        Ok(())
    }
    /// `pg_notification_queue_usage()`.
    fn notification_queue_usage(&self) -> f64 {
        0.0
    }
    /// `pg_listening_channels()`.
    fn listening_channels(&self) -> Vec<String> {
        Vec::new()
    }
    /// Name of the connected database (`current_database()`).
    fn database_name(&self) -> String {
        "postgres".to_string()
    }
}

/// Arguments for [`EngineServices::create_logical_replication_slot`].
#[derive(Clone, Copy, Debug)]
pub struct CreateLogicalSlotRequest<'a> {
    pub name: &'a str,
    pub plugin: &'a str,
    pub temporary: bool,
    pub two_phase: bool,
    pub failover: bool,
    pub role_oid: Oid,
    pub is_superuser: bool,
    pub wal_level: &'a str,
}

/// An [`EngineServices`] with every default (unit tests).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoServices;

impl EngineServices for NoServices {}
