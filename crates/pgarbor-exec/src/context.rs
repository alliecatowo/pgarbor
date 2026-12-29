//! [`ExecContext`]: everything one statement execution needs from the session (ARCHITECTURE §10).
//! Fully implemented, frozen (v1).
//!
//! ```text
//! ExecContext<'a>
//!   txn : &'a mut dyn ExecTxn        the transaction view (reads/writes/locks/sequences)
//!   se  : SessionEnv<'a>             everything that does NOT need the txn mutably:
//!         env (CatalogEnv)  io (IoConfig)  guc  services  params  clocks  notices  rng ...
//!   stmt: StmtState                  per-statement caches and bookkeeping
//! ```
//! ## Borrow splitting (important for workers)
//! `txn` and `se` are SEPARATE fields so code can hold `&cx.se.env` (for a `FuncCtx`/`IoCtx`) while
//! calling `cx.txn.put(..)`. Never wrap them in methods that borrow all of `cx` when both are needed
//! in the same expression; destructure instead: `let ExecContext { txn, se, stmt } = &mut *cx;`.
//! Functions that need `SessionContext` for `FuncCtx` build one with
//! [`crate::exec_session::ExecSessionContext::new`]`(&cx.se, &*cx.txn)` (shared borrows only).
//!
//! ## Who builds it
//! The `pgarbor` crate (`ctx_build.rs`) per statement: `txn` = the `TxnKv` of the current
//! transaction, `se.env` = the statement-start `CatalogEnv`, `guc` = the session GUC table, `services`
//! = engine services, `params` = bound parameter values (already coerced to `param_types`).
//! After execution the session reads `cx.se.env.snapshot()` (changed by DDL), `cx.stmt.catalog_changed`,
//! and drains `cx.se.take_notices()`.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};

use pgarbor_catalog::session::{ActivityRow, BranchOp, CopyProgressRow, BranchRow, BranchRows, BranchTable, CursorRow, LockRow, PreparedStatementRow, PreparedXactRow, SettingRow};
use pgarbor_catalog::acl::{has_parameter_privilege, RoleGraph};
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, PgError, Result, Severity};
use pgarbor_types::context::TypeEnv as _;
use pgarbor_types::context::{IoConfig, IoCtx};
use pgarbor_types::{Datum, TypeId};

use crate::tabledesc::TableDesc;
use crate::txn::ExecTxn;

/// Read/write access to the session's GUC table (interior mutability: methods take `&self`).
/// Implemented by the `pgarbor` crate's `GucTable`; `NoGuc` serves tests.
// CONTRACT
pub trait GucAccess {
    /// Current value in `SHOW` text form (`"ISO, MDY"`, `on`, `4MB`), `None` for an unknown name.
    /// Name matching is case-insensitive.
    fn get(&self, name: &str) -> Option<String>;
    /// Parameters `EXPLAIN (SETTINGS)` lists: those that influence planning and differ from their
    /// built-in defaults, in the order they were first set, with their `SHOW` values.
    fn explain_settings(&self) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    /// The seed of a `SET seed` not yet applied to the session PRNG.
    /// What the parameters' values take, as (bytes, allocations).
    fn held_memory(&self) -> (u64, u64) {
        (0, 0)
    }
    /// A temporary table is being accessed: `temp_buffers` cannot change from here on.
    fn temp_buffers_used(&self) {}
    fn take_seed(&self) -> Option<f64> {
        None
    }
    /// `set_config(name, value, is_local)`: apply a SET (validation errors as for `SET`), return the
    /// new value in SHOW form.
    fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String>;
    /// `set` for a value the caller has already checked against the catalog.
    fn set_resolved(&self, name: &str, value: &str, is_local: bool) -> Result<()> {
        self.set(name, value, is_local).map(|_| ())
    }
    /// True when a plain `SET` (not `SET LOCAL`) has replaced a local setting of `name` in the current
    /// level: when a function's `SET` clause ends, such a value stays in force. Adapters without a
    /// setting stack say no.
    fn set_outlives_local(&self, _name: &str) -> bool {
        false
    }
    /// `RESET name`, or `SET [LOCAL] name TO DEFAULT`.
    fn reset_to_default(&self, _name: &str, _is_local: bool) -> Result<()> {
        Err(PgError::internal("settings can only be reset in a session"))
    }
    /// The value `RESET name` brings back, when the adapter keeps one.
    fn reset_value(&self, _name: &str) -> Option<String> {
        None
    }
    /// Record an already authorized change of the current role: the `role` setting becomes `name`
    /// and `role_oid` (`0` = none) is what transaction and savepoint ends restore.
    fn set_role(&self, _name: &str, _role_oid: Oid, _is_superuser: bool, _is_local: bool) -> Result<()> {
        Err(PgError::internal("the role can only be set in a session"))
    }
    /// The session's transaction ended mid-statement (procedure `COMMIT` / `ROLLBACK`): unwind the
    /// transaction's settings, open the next level and return the default characteristics.
    fn transaction_boundary(&self, _committed: bool) -> Result<pgarbor_core::types::TxnOptions> {
        Err(PgError::unimplemented("EXE-39", "transaction control inside procedures"))
    }
    /// Open a nesting level for settings changed by a maintenance operation (guc.c
    /// `NewGUCNestLevel`). Adapters without a setting stack do nothing.
    fn push_nest(&self) -> Result<()> {
        Ok(())
    }
    /// Undo every change made since the matching [`GucAccess::push_nest`] and close its level.
    fn pop_nest(&self) -> Result<()> {
        Ok(())
    }
    /// Close the innermost nesting level, keeping its changes.
    fn release_nest(&self) -> Result<()> {
        Ok(())
    }
    /// The value `name` got when the connection was made, which RESET returns to. For `session_authorization` it
    /// is the user who connected.
    fn connection_value(&self, name: &str) -> Option<String> {
        self.get(name)
    }
    /// Validation only (guc.c `ProcessGUCArray` for `ALTER ... SET`): unknown name 42704, a value the
    /// parameter rejects 22023. Nothing is assigned. Every adapter must provide validation.
    fn check_setting(&self, name: &str, value: &str) -> Result<()>;
    /// Validation of removing a stored `ALTER ... RESET` entry (PG `validate_option_array_item` without
    /// a value): unknown name 42704, a parameter the current user may not set, or a custom one for an
    /// ordinary role, 42501 / 55P02. Nothing is assigned.
    fn check_reset(&self, name: &str) -> Result<()>;
    /// Whether privileges can be granted on `name` (guc.c `check_GUC_name_for_parameter_acl`): a parameter that
    /// exists or a valid custom name; else 42704, or 42602 for a malformed custom name.
    fn check_parameter_name(&self, name: &str) -> Result<()>;
    /// What the current user may set beyond the parameters open to everyone. Code that knows the catalog says so
    /// before [`Self::set`] and the checks here, as the user, its attributes and its grants can change in between.
    fn set_parameter_rights(&self, _rights: ParameterRights) {}
    /// Defines a custom placeholder parameter (`a.b`) with an empty value when it is not defined yet:
    /// PG's `ALTER DATABASE ... SET` validation creates it in the issuing session. Existing values are
    /// kept. Non-placeholder names are ignored.
    fn define_placeholder(&self, _name: &str) -> Result<()> {
        Ok(())
    }
    /// A library that owns the settings `prefix.*` was loaded (guc.c `MarkGUCPrefixReserved`): custom
    /// parameters under it are removed and no more can be made. Returns a warning for each removed one.
    fn reserve_prefix(&self, _prefix: &str) -> Vec<PgError> {
        Vec::new()
    }
    /// `SET name = values` in a routine's attribute list: validate it and return the `name=value` entry
    /// PG stores in `proconfig` (canonical name, list values flattened).
    fn routine_setting(&self, name: &str, values: &[String]) -> Result<String> {
        let value = values.join(", ");
        self.check_setting(name, &value)?;
        Ok(format!("{name}={value}"))
    }
    /// All settings as `pg_settings` rows (for `pg_settings`, `SHOW ALL`, `pg_show_all_settings`).
    fn settings(&self) -> Result<Vec<SettingRow>>;
    /// Values changed from their defaults that a user may set, custom parameters included: what
    /// `pgarbor_table_at` hands to its reader.
    fn session_overrides(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Boolean GUC helper: `on`/`true`/`yes`/`1` (case-insensitive) = true; unknown/other = false.
    fn get_bool(&self, name: &str) -> bool {
        matches!(self.get(name).map(|v| v.to_ascii_lowercase()).as_deref(), Some("on" | "true" | "yes" | "1" | "t"))
    }
}

/// See [`GucAccess::set_parameter_rights`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParameterRights {
    pub superuser: bool,
    /// Lower-case names of the parameters the user holds the `SET` privilege on.
    pub granted: Vec<String>,
}

impl ParameterRights {
    /// The rights of the current user of `env`.
    pub fn of(env: &CatalogEnv) -> Result<ParameterRights> {
        Self::of_role(env.snapshot(), env.database(), env.current_user())
    }

    /// The rights of `user`, connected to `database`.
    pub fn of_role(snap: &CatalogSnapshot, database: Oid, user: Oid) -> Result<ParameterRights> {
        // PG `superuser_arg` reads the role's own `rolsuper`: a demoted bootstrap superuser has none. The snapshot
        // supplies the builtin row when the data holds none.
        if snap.role(user).is_some_and(|r| r.superuser) {
            return Ok(ParameterRights { superuser: true, granted: Vec::new() });
        }
        let mut granted = Vec::new();
        if !snap.data().parameter_acls.is_empty() {
            let graph = RoleGraph::build(snap, database)?;
            for p in snap.data().parameter_acls.values() {
                if has_parameter_privilege(snap, &graph, user, &p.name, acl_mode::SET)? {
                    granted.push(p.name.clone());
                }
            }
        }
        Ok(ParameterRights { superuser: false, granted })
    }

    /// May the user set the superuser-context parameter `name`?
    pub fn may_set(&self, name: &str) -> bool {
        self.superuser || self.granted.iter().any(|g| g.eq_ignore_ascii_case(name))
    }
}

/// A [`GucAccess`] with no settings (unit tests).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoGuc;

impl GucAccess for NoGuc {
    fn get(&self, _name: &str) -> Option<String> {
        None
    }
    fn set(&self, name: &str, _value: &str, _is_local: bool) -> Result<String> {
        Err(PgError::new(
            pgarbor_common::SqlState::UNDEFINED_OBJECT,
            format!("unrecognized configuration parameter \"{name}\""),
        ))
    }
    fn check_reset(&self, name: &str) -> Result<()> {
        self.check_setting(name, "")
    }
    fn check_parameter_name(&self, name: &str) -> Result<()> {
        self.check_setting(name, "")
    }
    fn check_setting(&self, name: &str, _value: &str) -> Result<()> {
        Err(PgError::new(
            pgarbor_common::SqlState::UNDEFINED_OBJECT,
            format!("unrecognized configuration parameter \"{name}\""),
        ))
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        Ok(Vec::new())
    }
}

/// What PostgreSQL compares to keep a plan across `search_path` changes (PG
/// `SearchPathMatchesCurrentEnvironment`): the schemas searched for relations and the creation schema.
pub type PlSearchPath = (Vec<Oid>, Option<Oid>);

/// One static statement or expression of a PL/pgSQL function, as one specialization of it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PlStatementKey {
    pub function: Oid,
    /// Hash of the body: a replaced body is analysed anew.
    pub body: u64,
    /// Resolved input types: a polymorphic function is analysed for each.
    pub arg_types: Vec<TypeId>,
    /// The trigger calling a trigger function, else 0: it is analysed for each.
    pub trigger: Oid,
    pub site: usize,
    pub text: String,
}

/// What a session remembers of a statement's first analysis.
#[derive(Debug)]
pub struct PlAnalysis {
    pub search_path: PlSearchPath,
    pub transform_null_equals: bool,
    /// The catalog it was last found valid against.
    pub snapshot: pgarbor_catalog::CatalogSnapshot,
    /// What a catalog change must touch to have the statement analysed anew.
    pub deps: pgarbor_catalog::invalidation::PlanDeps,
}

/// A cached SQL-function statement plan (PG 18 caches SQL function plans across calls).
#[derive(Clone, Debug)]
pub struct PlSqlCachedPlan {
    pub search_path: PlSearchPath,
    pub transform_null_equals: bool,
    pub snapshot: pgarbor_catalog::CatalogSnapshot,
    pub deps: pgarbor_catalog::invalidation::PlanDeps,
    pub plan: pgarbor_plan::Plan,
}

/// What a function needs of a prepared statement to run it.
#[derive(Clone, Debug)]
pub struct SessionPrepared {
    /// The statement's parse tree; `None` for an empty query.
    pub statement: Option<pgarbor_sql::RawStatement>,
    pub param_types: Vec<pgarbor_types::TypeId>,
    /// The types of the columns it returned when prepared, which an `EXECUTE` must still return.
    pub columns: Option<Vec<pgarbor_types::TypeId>>,
}

/// [`EngineServices::session_key`].
pub type SessionKey = usize;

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

/// Execution switches.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    /// `EXPLAIN ANALYZE`: operators record [`pgarbor_plan::explain_fmt::NodeActual`] (rows, loops, time).
    pub collect_stats: bool,
    /// `EXPLAIN` without `ANALYZE` (PG `EXEC_FLAG_EXPLAIN_ONLY`): operators are built for their
    /// permission checks and never run, so a read-only transaction may build a writing plan.
    pub explain_only: bool,
}

/// Everything of the session environment that execution only READS (module docs).
// CONTRACT
pub struct SessionEnv<'a> {
    /// Catalog snapshot + search_path + users at statement start. DDL replaces the snapshot
    /// (`env = env.with_snapshot(..)`) so later steps of the same statement see its own changes.
    pub env: CatalogEnv,
    /// While a maintenance operation restricts `env`'s search_path: the env that catalog-stored
    /// expression TEXT (defaults, index expressions, domain checks) still binds with, because its
    /// unqualified names were written relative to a session path (`stored_text_env`).
    pub stored_env: Option<CatalogEnv>,
    /// Output-affecting GUCs (DateStyle, IntervalStyle, TimeZone, extra_float_digits, bytea_output).
    pub io: IoConfig,
    pub guc: &'a dyn GucAccess,
    pub services: &'a dyn EngineServices,
    /// Final parameter VALUES `$1..$n`, coerced to `param_types`.
    pub params: Vec<Datum>,
    pub param_types: Vec<TypeId>,
    /// `statement_timestamp()` (timestamptz µs since 2000-01-01 UTC).
    pub statement_ts: i64,
    /// `transaction_timestamp()` / `now()`.
    pub txn_ts: i64,
    /// Session PRNG state (`pgarbor_types::prng`), shared across statements so `setseed` persists.
    pub rng: &'a Cell<u128>,
    /// Notices raised during execution, in order.
    /// Shared with the hook that sends them ahead of a lock wait.
    pub notices: std::rc::Rc<RefCell<Vec<PgError>>>,
    pub options: ExecOptions,
}

/// Whether a message of `severity` is sent to a client whose `client_min_messages` is `min`. INFO always
/// is.
pub fn reaches_client(severity: Severity, min: &str) -> bool {
    let level = match severity {
        Severity::Info => return true,
        Severity::Debug => 5,
        Severity::Log => 6,
        Severity::Notice => 7,
        _ => 8,
    };
    let min = match min {
        "debug5" => 1,
        "debug4" => 2,
        "debug3" => 3,
        "debug2" => 4,
        "debug1" => 5,
        "log" => 6,
        "notice" => 7,
        "warning" => 8,
        _ => 9,
    };
    level >= min
}

impl<'a> SessionEnv<'a> {
    /// New environment with empty params/notices.
    pub fn new(
        env: CatalogEnv,
        io: IoConfig,
        guc: &'a dyn GucAccess,
        services: &'a dyn EngineServices,
        rng: &'a Cell<u128>,
        statement_ts: i64,
        txn_ts: i64,
    ) -> SessionEnv<'a> {
        SessionEnv {
            env,
            stored_env: None,
            io,
            guc,
            services,
            params: Vec::new(),
            param_types: Vec::new(),
            statement_ts,
            txn_ts,
            rng,
            notices: Default::default(),
            options: ExecOptions::default(),
        }
    }

    /// Env for binding catalog-stored expression text (current snapshot).
    pub fn stored_text_env(&self) -> CatalogEnv {
        match &self.stored_env {
            Some(env) => env.with_snapshot(self.env.snapshot().clone()),
            None => self.env.clone(),
        }
    }

    /// `IoCtx` over the env with the transaction timestamp set.
    pub fn io_ctx(&self) -> IoCtx<'_> {
        IoCtx::new(&self.env, &self.io).with_now(self.txn_ts)
    }

    /// Queue a NOTICE/WARNING for the client.
    pub fn notice(&self, n: PgError) {
        self.collect_type_warnings();
        // PG `errstart` decides by the setting in force where the message is raised: a function's own
        // `SET client_min_messages` hides it, whatever the statement's setting is when it is sent.
        if !reaches_client(n.severity, self.guc.get("client_min_messages").as_deref().unwrap_or("notice")) {
            return;
        }
        self.notices.borrow_mut().push(n);
    }

    /// Warnings of type input and output come before what is raised after them.
    fn collect_type_warnings(&self) {
        self.notices.borrow_mut().extend(self.env.record_shapes().take_warnings());
    }

    /// Drain queued notices.
    pub fn take_notices(&self) -> Vec<PgError> {
        self.collect_type_warnings();
        std::mem::take(&mut *self.notices.borrow_mut())
    }

    /// `setseed` / `SET seed`: restart the PRNG from `seed` (in [-1, 1]).
    pub fn reseed(&self, seed: f64) {
        self.rng.set(pgarbor_types::prng::seeded_from_f64(seed));
    }

    /// Next uniform f64 in [0,1) from the session PRNG.
    pub fn next_random(&self) -> f64 {
        if let Some(seed) = self.guc.take_seed() {
            self.reseed(seed);
        }
        pgarbor_types::prng::next_f64(self.rng)
    }

    /// Wall clock as timestamptz µs since 2000-01-01 UTC (`clock_timestamp()`).
    pub fn clock_now(&self) -> i64 {
        const PG_EPOCH_OFFSET_US: i64 = 946_684_800_000_000; // 1970-01-01 -> 2000-01-01
        let us = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
        us - PG_EPOCH_OFFSET_US
    }
}

/// Per-session dynamic masking configuration installed via `Session::set_masking`.
///
/// ## Scope
/// When installed on a session, dynamic masking applies to:
/// - **Query output** (`SELECT`, `FETCH`, protocol `Execute`, rule-added `SELECT` / `RETURNING`
///   rows) based on column origin (`table_oid`, `column_attnum`) and the session's active effective
///   role (`SET ROLE` / `RESET ROLE` updates `role` dynamically).
/// - **CTAS / `SELECT INTO`** (`fetch_for_ctas`), using `bound.query` origin metadata so persisted
///   rows are masked and embedded SQL/XML mapping calls see active masking.
/// - **SQL/XML mapping functions** (`table_to_xml`, `query_to_xml`, `schema_to_xml`,
///   `database_to_xml`, `cursor_to_xml`) via `spi::execute_bound_with_masking`.
/// - **Client cursors** (`DECLARE`, `FETCH`, `MOVE`, `WITH HOLD`, DML `RETURNING` cursors), while
///   PL/pgSQL internal cursors run unmasked (except when fetching/moving a held cursor already
///   materialized under an active masking role, which keeps `cx.masking()` intact so the owning
///   role can continue reading across a mid-loop `COMMIT` while cross-role access is refused).
/// - **Non-inlined internal PL/pgSQL functions** (`C-P1-2` boundary): SQL statements executed
///   inside PL/pgSQL via `spi::execute_bound` run unmasked per the `C-P1-1` contract; client-facing
///   SQL/XML mapping calls and dynamic cursor `FETCH`/`MOVE` preserve active masking.
/// - **Materialized views**: creating or refreshing a materialized view over a masked relation
///   (including transitively through views) is refused with `42501 INSUFFICIENT_PRIVILEGE` for
///   non-exempt roles; embedded functions remain masked.
/// - **`DEFAULT` and `CHECK` expressions**: evaluated with active masking so embedded
///   query/XML functions cannot leak unmasked data.
///
/// The `Debug` implementation redacts `salt` (showing only `salt_len`), and `Drop` zeroizes `salt`.
/// `salt` stays `pub` because `crates/pgarbor-wire/src/connection.rs` constructs `MaskConfig`
/// directly from its wire masking config.
#[derive(Clone, PartialEq, Eq)]
pub struct MaskConfig {
    pub registry: pgarbor_catalog::masking::MaskRegistry,
    pub role: String,
    pub branch: String,
    pub salt: Vec<u8>,
}

impl std::fmt::Debug for MaskConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaskConfig")
            .field("registry", &self.registry)
            .field("role", &self.role)
            .field("branch", &self.branch)
            .field("salt_len", &self.salt.len())
            .finish()
    }
}

impl Drop for MaskConfig {
    fn drop(&mut self) {
        for b in &mut self.salt {
            // SAFETY: `b` is a valid, exclusively borrowed mutable reference to initialized memory.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Per-statement bookkeeping.
#[derive(Default)]
pub struct StmtState {
    /// Optional per-session dynamic masking configuration (zero overhead when `None`).
    pub masking: Option<Rc<MaskConfig>>,
    /// The column definition list of the `record` function in FROM that is being called, for the
    /// function to shape its result by. Taken by the function when it starts.
    pub record_desc: Option<Vec<(String, pgarbor_types::TypeId)>>,
    /// AFTER STATEMENT calls queued since the last event fired, by table and event: they replace the
    /// ones still waiting (PG `cancel_prior_stmt_triggers`). Each query level has its own.
    pub(crate) requeued_after: Vec<(Oid, pgarbor_catalog::model::TriggerEvent, usize)>,
    /// `TableDesc` cache for this statement (see `tabledesc::table_desc`). Invalidated when the
    /// catalog snapshot is replaced (DDL clears it).
    pub tables: RefCell<HashMap<Oid, Rc<TableDesc>>>,
    /// Set for a statement whose client takes the rows of the SELECTs that rules add to it (a simple
    /// Query message): `crate::rewritten` puts them here.
    pub rule_rows: Option<Vec<crate::rewritten::RuleRows>>,
    /// The next plan to run is the query of a cursor or of a PL/pgSQL loop: it is only opened, and goes to
    /// `cursor_source`.
    pub for_cursor: bool,
    pub cursor_source: Option<crate::cursors::Source>,
    /// Takes the rows of the client's query while it runs ([`crate::outlet`]).
    pub outlet: Option<crate::outlet::SharedOutlet>,
    /// Whether the plan of the PL/pgSQL cursor being opened can be read backwards.
    pub cursor_backward: bool,
    /// `EXPLAIN EXECUTE` shows the generic plan: plan without the parameter values, which ANALYZE
    /// still runs with, and for the table sizes the kept plan was made with.
    pub generic_plan: Option<Rc<pgarbor_plan::context::PlannedSizes>>,
    /// Some statement changed the catalog (DDL ran): the session must refresh/replace its snapshot.
    pub catalog_changed: bool,
    /// What the next attempt at the statement is to read as inheritance children
    /// (`CatalogEnv::with_kept_members`).
    pub kept_members: Vec<(Oid, Vec<Oid>)>,
    /// Nesting depth of running `SECURITY DEFINER` functions.
    pub security_definer_depth: u32,
    /// A maintenance operation (materialized view populate / refresh) is running (PG
    /// `SECURITY_RESTRICTED_OPERATION`).
    pub security_restricted: bool,
    /// Row events of the running query that fire when it ends (`crate::after`).
    pub after: Vec<crate::after::AfterEvent>,
    /// The triggers the running query fires, when `EXPLAIN ANALYZE` counts them.
    pub(crate) trigger_stats: Option<crate::trigger_stats::TriggerStats>,
    /// What the running query changed, by table and event: its transition tables (`crate::triggers`).
    pub(crate) changes: Vec<crate::triggers::TableChange>,
    /// Row events postponed to COMMIT and the `SET CONSTRAINTS` modes. The session owns them and
    /// lends them to each statement of the transaction (`crate::after`).
    pub deferred: crate::after::DeferredState,
    /// Rows modified by the statement so far (diagnostics).
    pub rows_modified: u64,
    /// WITH CHECK OPTIONs (view check options, row-security WITH CHECKs) of the DML targets being
    /// modified, by table OID (amendment pgarbor-exec-merge-wco-rls); consulted by `constraints::enforce`.
    pub wco: Vec<(Oid, Vec<pgarbor_sql::ir::TargetWco>)>,
    /// The targets of the DML statements being run, innermost last, with the columns each writes: what an
    /// error may show of a rejected row (`crate::visible`).
    pub written: Vec<(Oid, Vec<i16>)>,
    /// Partition routing descriptions (`crate::partition`, amendment pgarbor-exec-11).
    pub partitions: RefCell<crate::partition::PartCache>,
    /// The session runs this `CALL` / `DO` as a top-level, non-atomic statement: procedural code may
    /// COMMIT / ROLLBACK (amendment pgarbor-exec-procedural). Taken by `utility::exec_call` / `exec_do`.
    pub nonatomic: bool,
    /// The functions of the running plan, whose EXECUTE right was checked when the plan started. The body of
    /// a function has a list of its own.
    pub(crate) executable: Rc<[Oid]>,
    /// Running PL/pgSQL exception blocks (subtransactions): no transaction control inside.
    pub subxact_depth: u32,
    /// Running PL/pgSQL query loops whose query writes: no transaction control inside.
    pub writable_loops: u32,
    /// Catalog as of the last transaction start of a non-atomic `CALL` / `DO`; `ROLLBACK` returns
    /// to it.
    pub boundary_env: Option<CatalogEnv>,
    /// Procedural code committed or rolled back: the statement must not be run again.
    pub ended_transaction: bool,
    /// How many transactions the statement has ended.
    pub boundaries: u64,
    /// Shared with the session's sender of notices.
    pub sent_ahead: Rc<crate::restart::SentAhead>,
    /// The catalog last read because other sessions had changed it (`spi::follow_catalog`).
    pub followed_catalog: Option<pgarbor_catalog::CatalogSnapshot>,
    /// Bumped whenever a relation lock accepts invalidations from another session so
    /// `spi::in_own_snapshot` keeps the newer catalog snapshot (PG `AcceptInvalidationMessages`).
    pub(crate) inval_epoch: u64,
    /// The running query reads a catalog older than the transaction's (`CREATE TABLE AS` hides its destination
    /// from its own query), so a command run from inside it takes the transaction's one first.
    pub catalog_behind: bool,
    /// Procedural code started a new transaction and has run no query in it, so `SET TRANSACTION`
    /// may still change its characteristics.
    pub snapshot_unused: bool,
    /// Read view of the statement being executed: query scans read through it, so they do not see
    /// the statement's own writes. `None` = read the latest writes.
    pub view: Option<pgarbor_core::overlay::ReadView>,
    /// The read view of the statement whose AFTER triggers are firing: STABLE and IMMUTABLE trigger
    /// functions read through it.
    pub trigger_view: Option<pgarbor_core::overlay::ReadView>,
}

/// The execution context (module docs).
pub struct ExecContext<'a> {
    pub txn: &'a mut dyn ExecTxn,
    pub se: SessionEnv<'a>,
    pub stmt: StmtState,
}

impl<'a> ExecContext<'a> {
    pub fn new(txn: &'a mut dyn ExecTxn, se: SessionEnv<'a>) -> ExecContext<'a> {
        ExecContext { txn, se, stmt: StmtState::default() }
    }

    /// Replace the catalog snapshot after DDL: updates `se.env`, clears the table-description
    /// cache and marks `catalog_changed`.
    pub fn set_catalog_snapshot(&mut self, snapshot: pgarbor_catalog::CatalogSnapshot) {
        self.se.env = self.se.env.with_snapshot(snapshot);
        self.stmt.tables.borrow_mut().clear();
        *self.stmt.partitions.borrow_mut() = crate::partition::PartCache::default();
        self.stmt.catalog_changed = true;
    }

    /// Read the definitions of relations from `snapshot`, which other sessions made, for the rest of
    /// the statement. The partitions it chooses from stay (`crate::partition`).
    pub(crate) fn read_newer_catalog(&mut self, snapshot: pgarbor_catalog::CatalogSnapshot) {
        self.se.env = self.se.env.with_snapshot(snapshot);
        self.stmt.tables.borrow_mut().clear();
        self.stmt.partitions.borrow_mut().keep_choices();
    }

    /// Poll for cancel / statement timeout (delegates to the transaction).
    pub fn check_interrupts(&self) -> Result<()> {
        self.txn.check_interrupts()
    }

    /// Queue a NOTICE/WARNING.
    pub fn notice(&self, n: PgError) {
        self.se.notice(n);
    }

    /// Active dynamic masking configuration for this statement, if installed.
    #[inline]
    pub fn masking(&self) -> Option<&MaskConfig> {
        self.stmt.masking.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demoted_bootstrap_superuser_gets_no_superuser_parameter_rights() {
        // PG `superuser_arg` reads the role's `rolsuper` from pg_authid. A stored row that clears it for role 10
        // must leave that role without the superuser-only parameter rights, as PG does for any other role.
        use pgarbor_catalog::data::CatalogData;
        use pgarbor_catalog::CatalogVersion;
        let builtin = CatalogSnapshot::build(CatalogVersion::ZERO, CatalogData::default()).unwrap();
        let mut role = builtin.role(10).expect("the bootstrap superuser").clone();
        assert!(role.superuser);
        role.superuser = false;
        let mut data = CatalogData::default();
        data.roles.insert(10, role);
        let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data).unwrap();
        let rights = ParameterRights::of_role(&snap, 1, 10).unwrap();
        assert!(!rights.superuser);
        assert!(!rights.may_set("log_min_messages"));
    }

    #[test]
    fn rng_is_deterministic_and_in_range() {
        let cell = Cell::new(12345);
        let env = pgarbor_catalog::testing::bootstrapped().map(|(_, env)| env);
        if let Ok(env) = env {
            let g = NoGuc;
            let s = NoServices;
            let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
            let a = se.next_random();
            assert!((0.0..1.0).contains(&a));
            let b = se.next_random();
            assert_ne!(a, b);
        }
    }

    #[test]
    fn mask_config_debug_redacts_salt() {
        let cfg = MaskConfig {
            registry: pgarbor_catalog::masking::MaskRegistry::new(),
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"super-secret-salt".to_vec(),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-salt"), "Debug leaked salt: {dbg}");
        assert!(dbg.contains("salt_len: 17"), "Debug missing salt_len: {dbg}");
    }
}
