//! [`Session`]: one client connection bound to ONE branch and ONE logical database (RFC 001 §8,
//! ARCHITECTURE §11). The struct and its accessors are fully implemented and frozen (v1); behavior
//! lives in `impl Session` blocks of the sibling modules:
//!
//! | module | `impl Session` content |
//! |---|---|
//! | `simple_query` | `simple_query`, `simple_query_raw`, `query` (simple Query message semantics) |
//! | `extended` | `parse`, `bind`, `describe_statement`, `describe_portal`, `execute`, `close_statement`, `close_portal`, `sync` (extended protocol primitives) |
//! | `prepared` | `prepare`, `execute_prepared`, SQL `PREPARE`/`EXECUTE`/`DEALLOCATE`, plan cache |
//! | `portal` | portals, row limits and suspension, row encoding (`encode_row`) |
//! | `run_stmt` | parse -> bind -> plan -> execute of one statement, DDL retry |
//! | `ctx_build` | `BindContext` / `PlanContext` / `ExecContext` assembly, `ColumnInfo` building |
//! | `txn_block` | transaction block state machine, BEGIN/COMMIT/ROLLBACK/SAVEPOINT/SET TRANSACTION |
//! | `session_utility` | SET / RESET / SHOW / DISCARD / LISTEN / NOTIFY / SET ROLE |
//! | `bootstrap` | `Session::connect` internals: identity resolution, startup GUCs |
//! | `engine_info` | `EngineServices` implementation (activity, locks, prepared statements) |
//!
//! ## Threading
//! A `Session` is single-threaded: it is `!Send` (open portals own operator trees with `Rc`). Create
//! and use it on one thread (thread-per-connection in the wire server). Other threads interact
//! only through [`CancelToken`] and `Database::cancel_request`.
//!
//! ## Lifecycle
//! `Database::session` / `Database::connect` -> `Session` -> statements -> drop (or [`Session::close`]):
//! rolls back any open transaction, releases session-level locks, unregisters from the engine.
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_catalog::model::Persistence;
use pgarbor_catalog::{CatalogEnv, CatalogVersion};
use pgarbor_common::{stack, Oid, PgError, Result};
use pgarbor_core::{SessionHandle, Txn};
use pgarbor_plan::plan::Plan;
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::RawStatement;
use pgarbor_types::text::encoding::{TextCodec, UTF8};
use pgarbor_types::{Datum, TypeId};

use crate::database::Database;
use crate::guc::GucTable;
use crate::notify::ListenState;
use crate::plancache::CachedPlanMeta;
use crate::portal::PortalStore;
use crate::prepared::{GenericPlan, PreparedStore};
use crate::txn_block::BlockState;
use crate::types::{CancelToken, ColumnInfo, Notification, SessionOptions, TxnStatus};

/// Receives notices ahead of a statement's result (see [`Session::set_notice_sink`]).
pub type NoticeSink = std::rc::Rc<dyn Fn(Vec<PgError>)>;

/// A client session (module docs).
pub struct Session {
    pub(crate) db: Database,
    pub(crate) handle: SessionHandle,
    pub(crate) opts: SessionOptions,
    /// Current role (changes with `SET ROLE`).
    pub(crate) user_oid: Oid,
    /// Authenticated role (changes with `SET SESSION AUTHORIZATION`).
    pub(crate) session_user_oid: Oid,
    pub(crate) database_oid: Oid,
    /// The core transaction, present exactly when `block != Idle`.
    pub(crate) txn: Option<Txn>,
    pub(crate) block: BlockState,
    pub(crate) guc: GucTable,
    /// The server settings this session has applied.
    pub(crate) server_settings: crate::server_config::Loaded,
    /// Naming context of the last statement start (snapshot + resolved search_path); reused for
    /// statements that need no catalog (transaction control in a failed block).
    pub(crate) env: Option<CatalogEnv>,
    /// Anonymous record descriptors named by the typmods of this session's plans.
    pub(crate) record_shapes: std::sync::Arc<pgarbor_types::anon_record::RecordShapes>,
    /// Set on the session that replays a branch's rows (`TypeEnv::reads_role_oids`).
    pub(crate) reads_role_oids: bool,
    pub(crate) prepared: PreparedStore,
    pub(crate) portals: PortalStore,
    /// Set while DECLARE opens its query.
    pub(crate) declaring: Option<crate::portal::DeclaredQuery>,
    /// Set while a statement of a simple Query message runs: the results of the SELECTs that rules
    /// added to it. The extended protocol does not send those.
    pub(crate) rule_results: Option<Vec<crate::types::StatementResult>>,
    /// Session PRNG state for `random()` (seeded from OS entropy at startup; `setseed` rewrites it).
    pub(crate) rng: Cell<u128>,
    /// Notices raised outside statement execution (parse, transaction control) awaiting attachment
    /// to the next output.
    pub(crate) pending_notices: Vec<PgError>,
    /// `CatalogEnv::with_kept_members` for the attempts at the running statement.
    pub(crate) kept_members: pgarbor_catalog::env::KeptMembers,
    pub(crate) listen: RefCell<ListenState>,
    /// CONTEXT names of compiled functions (`EngineServices::compiled_signature`).
    pub(crate) signatures: RefCell<std::collections::HashMap<u64, String>>,
    /// Extended protocol: an error happened and messages must be skipped until Sync (informational;
    /// the wire layer implements the skipping).
    pub(crate) error_since_sync: bool,
    /// Extended protocol: statements after the first Execute run in an implicit block (PG pipelining).
    pub(crate) pipelining: bool,
    pub(crate) closed: bool,
    /// COPY endpoint installed by the wire layer / embedder for `COPY ... STDIN/STDOUT` statements
    /// (see [`Session::set_copy_channel`]); `None` = `pgarbor_exec::execute::NoCopyChannel` (0A000 on use).
    pub(crate) copy_channel: Option<Box<dyn pgarbor_exec::copy::CopyChannel>>,
    /// Takes the rows of a running query ([`Session::set_row_sink`]).
    pub(crate) row_sink: Option<std::rc::Rc<std::cell::RefCell<dyn crate::row_stream::RowSink>>>,
    /// The running statement has sent rows to the client, so it cannot be run again.
    pub(crate) rows_left: bool,
    /// Sends notices while their statement is still running (see [`Session::set_notice_sink`]).
    pub(crate) notice_sink: Option<NoticeSink>,
    /// Constraint checks the current transaction postponed to its commit, and its `SET CONSTRAINTS`
    /// modes. Lent to each statement (`ctx_build::run_exec`), empty between transactions.
    pub(crate) deferred: pgarbor_exec::after::DeferredState,
    /// The running statement committed or rolled back from procedural code.
    pub(crate) mid_statement_commit: bool,
    /// Notices of the running statement already sent by attempts that were given up.
    pub(crate) notices_sent: usize,
    /// The running statement has exchanged COPY data with the client, so it cannot be run again.
    pub(crate) copied: bool,
}

impl Session {
    /// The OID of this session's temporary namespace, whether or not it exists yet.
    pub(crate) fn temp_namespace_oid(&self) -> pgarbor_common::Oid {
        pgarbor_catalog::search_path::temp_namespace_oid(self.handle.shared().number)
    }

    /// Backend process id (`pg_backend_pid()`, BackendKeyData).
    pub fn pid(&self) -> i32 {
        self.handle.id().0
    }

    /// BackendKeyData `(pid, secret)`.
    pub fn backend_key(&self) -> (i32, Vec<u8>) {
        (self.handle.id().0, self.handle.shared().cancel_key.clone())
    }

    /// A cancel handle usable from other threads.
    pub fn cancel_token(&self) -> CancelToken {
        CancelToken { shared: self.handle.shared().clone() }
    }

    /// How text goes between the client (`client_encoding`) and the database.
    pub fn text_codec(&self) -> Result<TextCodec> {
        self.guc.text_codec()
    }

    /// SQL text or a name the caller passed, as the database keeps it.
    pub(crate) fn database_text<'t>(&self, text: &'t str) -> Result<Cow<'t, str>> {
        let server = self.guc.text_codec()?.server;
        if self.opts.converts_text || server == UTF8 {
            return Ok(Cow::Borrowed(text));
        }
        TextCodec { client: UTF8, server }.decode(text.as_bytes())
    }

    /// Parameter values the caller passed, with the text in them as the database keeps it.
    pub(crate) fn database_values(&self, params: &[Datum]) -> Result<Vec<Datum>> {
        if self.opts.converts_text || self.guc.text_codec()?.server == UTF8 {
            return Ok(params.to_vec());
        }
        let own = |value: &Datum| match value {
            Datum::Text(s) => Ok(Datum::Text(self.database_text(s)?.into_owned())),
            Datum::Json(s) => Ok(Datum::Json(self.database_text(s)?.into_owned())),
            Datum::Jsonb(_) | Datum::Array(_) | Datum::Record(_) | Datum::Range(_) | Datum::TsVector(_) => {
                Err(PgError::unimplemented("BS-6", "composite parameter values in a database whose encoding is not UTF8"))
            }
            other => Ok(other.clone()),
        };
        params.iter().map(own).collect()
    }

    /// Fail the current transaction for a message the caller could not decode, and return its error.
    pub fn reject_message(&mut self, error: PgError) -> PgError {
        self.message(|_| Err::<(), _>(error.clone())).err().unwrap_or(error)
    }

    /// Status byte for ReadyForQuery.
    pub fn txn_status(&self) -> TxnStatus {
        match self.block {
            BlockState::Idle | BlockState::Started | BlockState::ImplicitBlock => TxnStatus::Idle,
            BlockState::InBlock => TxnStatus::InTransaction,
            BlockState::Failed => TxnStatus::Failed,
        }
    }

    /// The `Database` this session belongs to.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Name of the branch this session is bound to.
    pub fn branch_name(&self) -> String {
        self.handle.shared().branch_name()
    }

    /// Logical database name (v1: `postgres`).
    pub fn database_name(&self) -> &str {
        &self.opts.database
    }

    /// Session user name as given at connect time.
    pub fn user_name(&self) -> &str {
        &self.opts.user
    }

    /// OID of the current role.
    pub fn current_user_oid(&self) -> Oid {
        self.user_oid
    }

    /// Drain notices that were raised outside statement output (rare; statement notices travel in
    /// `StatementOutput::notices`).
    pub fn take_notices(&mut self) -> Vec<PgError> {
        let mut notices = std::mem::take(&mut self.pending_notices);
        notices.extend(self.record_shapes.take_warnings());
        notices
    }

    /// The warnings that converting result rows for the client raised.
    pub fn take_output_warnings(&self) -> Vec<PgError> {
        let mut warnings = self.record_shapes.take_warnings();
        self.filter_client_notices(&mut warnings);
        warnings
    }

    /// [`Session::take_notices`] without those below `client_min_messages`. The wire layer sends them
    /// before the error of a failed extended-protocol message, and before the ReadyForQuery of a Sync.
    pub fn take_client_notices(&mut self) -> Vec<PgError> {
        let mut notices = self.take_notices();
        self.filter_client_notices(&mut notices);
        notices
    }

    /// Drain asynchronous notifications queued for this session (LISTEN/NOTIFY). The wire layer calls
    /// this when idle and after each ReadyForQuery.
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        self.db.inner.notify.take(self.pid())
    }

    /// The ParameterStatus set to send right after authentication (module `guc`, `STARTUP_REPORT_ORDER`).
    pub fn startup_param_status(&self) -> Result<Vec<(String, String)>> {
        self.guc.startup_report()
    }

    /// Current value of a GUC in SHOW form (embedded convenience; `SHOW` statements use the same path).
    pub fn setting(&self, name: &str) -> Result<String> {
        self.guc.show(name)
    }

    /// Install where the notices of a running statement go when it has to wait for a lock. Without a
    /// sink they arrive with the statement's result.
    pub fn set_notice_sink(&mut self, sink: Option<NoticeSink>) {
        self.notice_sink = sink;
    }

    /// Install the channel `COPY FROM STDIN` reads from / `COPY TO STDOUT` writes to for the next
    /// statements (the wire layer wraps CopyData messages; embedders may use
    /// `pgarbor_exec::copy::MemChannel`). `None` removes it.
    pub fn set_copy_channel(&mut self, chan: Option<Box<dyn pgarbor_exec::copy::CopyChannel>>) {
        self.copy_channel = chan;
    }

    /// True once `close` ran.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Clean shutdown: drop portals and prepared statements, roll back any open transaction,
    /// unregister from the notification hub. The core `SessionHandle` (dropped with the session)
    /// releases session-level locks and unregisters the backend.
    pub fn close(mut self) {
        self.shutdown();
    }

    /// Give up a session that has run nothing for a client, leaving the temporary objects it found.
    pub(crate) fn abandon(&mut self) {
        self.closed = true;
    }

    pub(crate) fn shutdown(&mut self) {
        stack::deep(|| self.shutdown_deep())
    }

    fn shutdown_deep(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.portals.clear();
        pgarbor_exec::cursors::forget(self.session_key());
        pgarbor_exec::plpgsql::hook::forget_statements(self.pid());
        if let Some(t) = self.txn.take() {
            let _ = t.rollback();
        }
        self.db.engine().clear_session_synchronous_commit(self.handle.id());
        self.block = BlockState::Idle;
        self.handle.shared().interrupts.begin_exit();
        // Session end cannot report an error; what stays behind is removed by the next session
        // that gets this backend id.
        let _ = self.remove_temp_objects(true);
        self.db.inner.notify.unregister(self.pid());
        self.clear_plan_cache();
        // Plans are trees: drop them here, not with the fields on the caller's stack.
        self.prepared.clear();
        self.deferred = Default::default();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------------------------
// Per-session LRU Parse+Bind+Plan cache (bounded to 64 entries)
// ---------------------------------------------------------------------------------------------

pub(crate) const PLAN_CACHE_CAPACITY: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct SimpleCacheEntry {
    pub(crate) statement: BoundStatement,
    pub(crate) plan: Rc<Plan>,
    pub(crate) columns: Option<Vec<ColumnInfo>>,
    pub(crate) views: Vec<Oid>,
    pub(crate) query_id: Option<i64>,
    pub(crate) command: &'static str,
    pub(crate) meta: CachedPlanMeta,
    pub(crate) catalog_version: CatalogVersion,
    pub(crate) stats_stamp: (u64, u64),
    pub(crate) search_path_raw: Rc<str>,
    pub(crate) planner_guc_epoch: u64,
    pub(crate) current_user: Oid,
    pub(crate) session_user: Oid,
    pub(crate) temp_schema_present: bool,
    pub(crate) last_used: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct ExtendedCacheEntry {
    pub(crate) declared: Vec<TypeId>,
    pub(crate) raw: Option<RawStatement>,
    pub(crate) statement: BoundStatement,
    pub(crate) param_types: Vec<TypeId>,
    pub(crate) columns: Option<Vec<ColumnInfo>>,
    pub(crate) views: Vec<Oid>,
    pub(crate) query_id: Option<i64>,
    pub(crate) generic_plan: Option<GenericPlan>,
    pub(crate) generic_cost: Option<f64>,
    pub(crate) custom_plans: i64,
    pub(crate) total_custom_cost: f64,
    pub(crate) meta: CachedPlanMeta,
    pub(crate) catalog_version: CatalogVersion,
    pub(crate) stats_stamp: (u64, u64),
    pub(crate) search_path_raw: Rc<str>,
    pub(crate) planner_guc_epoch: u64,
    pub(crate) current_user: Oid,
    pub(crate) session_user: Oid,
    pub(crate) temp_schema_present: bool,
    pub(crate) hits: u64,
    pub(crate) last_used: u64,
}

/// Snapshot of tracked GUC values checked by generation counter first (zero watched-slot scans
/// when GUCs are unchanged), falling back to indexed slot comparisons on mutation.
#[derive(Debug)]
struct TrackedGucState {
    epoch: u64,
    last_generation: u64,
    last_has_placeholders: bool,
    last_snapshot: PlanCacheGucSnapshot,
    search_path_idx: Option<usize>,
    search_path_val: Rc<str>,
    discard_caches_idx: Option<usize>,
    discard_caches_val: i64,
    plan_cache_mode_idx: Option<usize>,
    plan_cache_mode_val: String,
    compute_query_id_idx: Option<usize>,
    track_activities_idx: Option<usize>,
    identifies_queries: bool,
    lock_timeout_idx: Option<usize>,
    deadlock_timeout_idx: Option<usize>,
    statement_timeout_idx: Option<usize>,
    lock_timeout_raw: String,
    deadlock_timeout_raw: String,
    statement_timeout_raw: String,
    lock_timeout_ms: u64,
    deadlock_timeout_ms: u64,
    statement_timeout_ms: u64,
    /// `(slot_index, last_seen_value)` for every planner, binder, lexing, and I/O GUC that can
    /// change parsing, binding, or planning decisions.
    watched: Vec<(usize, String)>,
}

impl TrackedGucState {
    fn is_watched_guc(name: &str) -> bool {
        name.starts_with("enable_")
            || name.starts_with("parallel_")
            || name.starts_with("min_parallel_")
            || name.starts_with("max_parallel_")
            || name.starts_with("cpu_")
            || name.starts_with("geqo")
            || name.starts_with("jit")
            || matches!(
                name,
                "from_collapse_limit"
                    | "join_collapse_limit"
                    | "constraint_exclusion"
                    | "work_mem"
                    | "hash_mem_multiplier"
                    | "seq_page_cost"
                    | "random_page_cost"
                    | "effective_cache_size"
                    | "default_statistics_target"
                    | "cursor_tuple_fraction"
                    | "standard_conforming_strings"
                    | "escape_string_warning"
                    | "backslash_quote"
                    | "row_security"
                    | "session_replication_role"
                    | "transform_null_equals"
                    | "restrict_nonsystem_relation_kind"
                    | "check_function_bodies"
                    | "icu_validation_level"
                    | "plpgsql.extra_errors"
                    | "plpgsql.extra_warnings"
                    | "DateStyle"
                    | "IntervalStyle"
                    | "extra_float_digits"
                    | "bytea_output"
                    | "TimeZone"
                    | "xmloption"
                    | "xmlbinary"
                    | "client_encoding"
                    | "max_stack_depth"
                    | "composite_type_mismatch"
                    | "plan_cache_mode"
                    | "debug_discard_caches"
                    | "search_path"
            )
    }

    fn init(guc: &GucTable) -> Self {
        let inner = guc.inner.borrow();
        let mut search_path_idx = None;
        let mut search_path_val: Rc<str> = Rc::from("");
        let mut discard_caches_idx = None;
        let mut discard_caches_val = 0i64;
        let mut plan_cache_mode_idx = None;
        let mut plan_cache_mode_val = String::new();
        let mut compute_query_id_idx = None;
        let mut track_activities_idx = None;
        let mut compute_qid_val = String::new();
        let mut track_act_val = String::new();
        let mut lock_timeout_idx = None;
        let mut deadlock_timeout_idx = None;
        let mut statement_timeout_idx = None;
        let mut lock_timeout_raw = String::new();
        let mut deadlock_timeout_raw = String::new();
        let mut statement_timeout_raw = String::new();
        let mut watched = Vec::new();
        for (idx, slot) in inner.slots.iter().enumerate() {
            let name = slot.def.name;
            if name == "search_path" {
                search_path_idx = Some(idx);
                search_path_val = Rc::from(slot.value.as_str());
            } else if name == "debug_discard_caches" {
                discard_caches_idx = Some(idx);
                discard_caches_val = slot.value.parse::<i64>().unwrap_or(0);
            } else if name == "plan_cache_mode" {
                plan_cache_mode_idx = Some(idx);
                plan_cache_mode_val = slot.value.clone();
            } else if name == "compute_query_id" {
                compute_query_id_idx = Some(idx);
                compute_qid_val = slot.value.clone();
            } else if name == "track_activities" {
                track_activities_idx = Some(idx);
                track_act_val = slot.value.clone();
            } else if name == "lock_timeout" {
                lock_timeout_idx = Some(idx);
                lock_timeout_raw = slot.value.clone();
            } else if name == "deadlock_timeout" {
                deadlock_timeout_idx = Some(idx);
                deadlock_timeout_raw = slot.value.clone();
            } else if name == "statement_timeout" {
                statement_timeout_idx = Some(idx);
                statement_timeout_raw = slot.value.clone();
            }
            if Self::is_watched_guc(name) {
                watched.push((idx, slot.value.clone()));
            }
        }
        drop(inner);
        let lock_timeout_ms = crate::guc_derive::int_setting(guc, "lock_timeout").unwrap_or(0).max(0) as u64;
        let deadlock_timeout_ms = crate::guc_derive::int_setting(guc, "deadlock_timeout").unwrap_or(0).max(0) as u64;
        let statement_timeout_ms = crate::guc_derive::int_setting(guc, "statement_timeout").unwrap_or(0).max(0) as u64;
        let identifies_queries =
            matches!(compute_qid_val.as_str(), "on" | "regress") && track_act_val != "off";
        let last_generation = guc.generation();
        let last_has_placeholders = guc.has_placeholders();
        let last_snapshot = PlanCacheGucSnapshot {
            planner_guc_epoch: 1,
            search_path_raw: Rc::clone(&search_path_val),
            discard_caches: discard_caches_val,
            force_custom_plan: plan_cache_mode_val == "force_custom_plan",
            force_generic_plan: plan_cache_mode_val == "force_generic_plan",
            identifies_queries,
            lock_timeout_ms,
            deadlock_timeout_ms,
            statement_timeout_ms,
        };
        Self {
            epoch: 1,
            last_generation,
            last_has_placeholders,
            last_snapshot,
            search_path_idx,
            search_path_val,
            discard_caches_idx,
            discard_caches_val,
            plan_cache_mode_idx,
            plan_cache_mode_val,
            compute_query_id_idx,
            track_activities_idx,
            identifies_queries,
            lock_timeout_idx,
            deadlock_timeout_idx,
            statement_timeout_idx,
            lock_timeout_raw,
            deadlock_timeout_raw,
            statement_timeout_raw,
            lock_timeout_ms,
            deadlock_timeout_ms,
            statement_timeout_ms,
            watched,
        }
    }

    fn refresh(&mut self, guc: &GucTable) -> PlanCacheGucSnapshot {
        let generation = guc.generation();
        let has_placeholders = guc.has_placeholders();
        if generation == self.last_generation && has_placeholders == self.last_has_placeholders {
            return self.last_snapshot.clone();
        }
        let mut timeout_changed = false;
        let (qid_on, act_on) = {
            let inner = guc.inner.borrow();
            let mut changed = false;
            for (idx, cached) in &mut self.watched {
                if let Some(slot) = inner.slots.get(*idx) {
                    if slot.value != *cached {
                        cached.clone_from(&slot.value);
                        changed = true;
                    }
                }
            }
            if changed {
                self.epoch = self.epoch.wrapping_add(1);
                if let Some(idx) = self.search_path_idx {
                    if let Some(slot) = inner.slots.get(idx) {
                        self.search_path_val = Rc::from(slot.value.as_str());
                    }
                }
                if let Some(idx) = self.discard_caches_idx {
                    if let Some(slot) = inner.slots.get(idx) {
                        self.discard_caches_val = slot.value.parse::<i64>().unwrap_or(0);
                    }
                }
                if let Some(idx) = self.plan_cache_mode_idx {
                    if let Some(slot) = inner.slots.get(idx) {
                        self.plan_cache_mode_val.clone_from(&slot.value);
                    }
                }
            }
            if let Some(idx) = self.lock_timeout_idx {
                if let Some(slot) = inner.slots.get(idx) {
                    if slot.value != self.lock_timeout_raw {
                        self.lock_timeout_raw.clone_from(&slot.value);
                        timeout_changed = true;
                    }
                }
            }
            if let Some(idx) = self.deadlock_timeout_idx {
                if let Some(slot) = inner.slots.get(idx) {
                    if slot.value != self.deadlock_timeout_raw {
                        self.deadlock_timeout_raw.clone_from(&slot.value);
                        timeout_changed = true;
                    }
                }
            }
            if let Some(idx) = self.statement_timeout_idx {
                if let Some(slot) = inner.slots.get(idx) {
                    if slot.value != self.statement_timeout_raw {
                        self.statement_timeout_raw.clone_from(&slot.value);
                        timeout_changed = true;
                    }
                }
            }
            let qid_on = self
                .compute_query_id_idx
                .and_then(|i| inner.slots.get(i))
                .is_some_and(|s| matches!(s.value.as_str(), "on" | "regress"));
            let act_on = self
                .track_activities_idx
                .and_then(|i| inner.slots.get(i))
                .is_none_or(|s| s.value != "off");
            (qid_on, act_on)
        };
        if timeout_changed {
            self.lock_timeout_ms = crate::guc_derive::int_setting(guc, "lock_timeout").unwrap_or(0).max(0) as u64;
            self.deadlock_timeout_ms = crate::guc_derive::int_setting(guc, "deadlock_timeout").unwrap_or(0).max(0) as u64;
            self.statement_timeout_ms = crate::guc_derive::int_setting(guc, "statement_timeout").unwrap_or(0).max(0) as u64;
        }
        self.identifies_queries = qid_on && act_on;
        self.last_generation = generation;
        self.last_has_placeholders = has_placeholders;
        self.last_snapshot = PlanCacheGucSnapshot {
            planner_guc_epoch: self.epoch,
            search_path_raw: Rc::clone(&self.search_path_val),
            discard_caches: self.discard_caches_val,
            force_custom_plan: self.plan_cache_mode_val == "force_custom_plan",
            force_generic_plan: self.plan_cache_mode_val == "force_generic_plan",
            identifies_queries: self.identifies_queries,
            lock_timeout_ms: self.lock_timeout_ms,
            deadlock_timeout_ms: self.deadlock_timeout_ms,
            statement_timeout_ms: self.statement_timeout_ms,
        };
        self.last_snapshot.clone()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PlanCacheGucSnapshot {
    pub(crate) planner_guc_epoch: u64,
    pub(crate) search_path_raw: Rc<str>,
    pub(crate) discard_caches: i64,
    pub(crate) force_custom_plan: bool,
    pub(crate) force_generic_plan: bool,
    pub(crate) identifies_queries: bool,
    pub(crate) lock_timeout_ms: u64,
    pub(crate) deadlock_timeout_ms: u64,
    pub(crate) statement_timeout_ms: u64,
}

impl PlanCacheGucSnapshot {
    pub(crate) fn plan_cache_mode(&self) -> &'static str {
        if self.force_generic_plan {
            "force_generic_plan"
        } else if self.force_custom_plan {
            "force_custom_plan"
        } else {
            "auto"
        }
    }

    pub(crate) fn wait_limits(&self) -> pgarbor_core::WaitLimits {
        let statement_deadline = if self.statement_timeout_ms == 0 {
            None
        } else {
            pgarbor_common::time::Instant::now()
                .checked_add(std::time::Duration::from_millis(self.statement_timeout_ms))
        };
        pgarbor_core::WaitLimits {
            lock_timeout_ms: self.lock_timeout_ms,
            deadlock_timeout_ms: self.deadlock_timeout_ms,
            statement_deadline,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SessionPlanCache {
    simple: HashMap<String, (u64, Rc<SimpleCacheEntry>)>,
    extended: HashMap<String, Vec<(u64, u64, Rc<ExtendedCacheEntry>)>>,
    guc: Option<TrackedGucState>,
    env_guc_epoch: Option<u64>,
    tick: u64,
    hits: u64,
    misses: u64,
}

impl SessionPlanCache {
    fn total_len(&self) -> usize {
        self.simple.len() + self.extended.values().map(Vec::len).sum::<usize>()
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn evict_one_lru(&mut self) {
        let mut oldest_simple: Option<(String, u64)> = None;
        for (k, (last_used, _)) in &self.simple {
            if oldest_simple.as_ref().is_none_or(|(_, t)| *last_used < *t) {
                oldest_simple = Some((k.clone(), *last_used));
            }
        }
        let mut oldest_ext: Option<(String, usize, u64)> = None;
        for (k, entries) in &self.extended {
            for (idx, (last_used, _, _)) in entries.iter().enumerate() {
                if oldest_ext.as_ref().is_none_or(|(_, _, t)| *last_used < *t) {
                    oldest_ext = Some((k.clone(), idx, *last_used));
                }
            }
        }
        match (oldest_simple, oldest_ext) {
            (Some((sk, st)), Some((_, _, et))) if st <= et => {
                self.simple.remove(&sk);
            }
            (Some((sk, _)), None) => {
                self.simple.remove(&sk);
            }
            (_, Some((ek, idx, _))) => {
                if let Some(entries) = self.extended.get_mut(&ek) {
                    if idx < entries.len() {
                        entries.swap_remove(idx);
                    }
                    if entries.is_empty() {
                        self.extended.remove(&ek);
                    }
                }
            }
            (None, None) => {}
        }
    }

    fn guc_snapshot(&mut self, guc: &GucTable) -> PlanCacheGucSnapshot {
        let state = self.guc.get_or_insert_with(|| TrackedGucState::init(guc));
        state.refresh(guc)
    }
}

thread_local! {
    static SESSION_PLAN_CACHES: RefCell<HashMap<usize, SessionPlanCache>> = RefCell::new(HashMap::new());
}

/// Returns the static command name if `stmt` is eligible for the session plan cache (read-only
/// `SELECT` or single-table `INSERT`/`UPDATE`/`DELETE` with no role-dependent rewrite, no temp
/// relations, and no rewrite rules).
pub(crate) fn cacheable_command_name(
    stmt: &BoundStatement,
    env: &CatalogEnv,
    deps: &PlanDeps,
    depends_on_role: bool,
) -> Option<&'static str> {
    if depends_on_role {
        return None;
    }
    let snap = env.snapshot();
    if deps
        .relations
        .iter()
        .any(|oid| snap.relation(*oid).is_some_and(|r| r.persistence == Persistence::Temp))
    {
        return None;
    }
    let target_is_temp = |oid| snap.relation(oid).is_some_and(|r| r.persistence == Persistence::Temp);
    match stmt {
        BoundStatement::Query(_) => Some("SELECT"),
        BoundStatement::Insert(i) if !target_is_temp(i.target.oid) => Some("INSERT"),
        BoundStatement::Update(u) if !target_is_temp(u.target.oid) => Some("UPDATE"),
        BoundStatement::Delete(d) if !target_is_temp(d.target.oid) => Some("DELETE"),
        _ => None,
    }
}

impl Session {
    #[inline]
    fn plan_cache_key(&self) -> usize {
        std::sync::Arc::as_ptr(self.handle.shared()) as usize
    }

    /// `(hits, misses)` for this session's bounded LRU Parse+Bind+Plan cache.
    pub fn plan_cache_stats(&self) -> (u64, u64) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            caches
                .borrow()
                .get(&key)
                .map_or((0, 0), |c| (c.hits, c.misses))
        })
    }

    pub(crate) fn clear_plan_cache(&self) {
        let key = self.plan_cache_key();
        // Called from `Session::drop`, which may run during thread-local destruction
        // (e.g. `pgarbor-wasm` dropping a `Session` stored in a `thread_local!`).
        let _ = SESSION_PLAN_CACHES.try_with(|caches| {
            caches.borrow_mut().remove(&key);
        });
    }

    pub(crate) fn plan_cache_guc_snapshot(&self) -> PlanCacheGucSnapshot {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.entry(key).or_default();
            cache.guc_snapshot(&self.guc)
        })
    }

    pub(crate) fn env_guc_epoch(&self) -> Option<u64> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| caches.borrow().get(&key).and_then(|c| c.env_guc_epoch))
    }

    pub(crate) fn set_env_guc_epoch(&self, epoch: Option<u64>) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            map.entry(key).or_default().env_guc_epoch = epoch;
        });
    }

    /// Reuse `self.env` without re-reading/re-parsing ~20 GUCs when the catalog snapshot pointer,
    /// tracked GUC epoch, user/session/database OIDs, and read-only catalog state are all unchanged.
    /// Falls back to full `refresh_env()` on any mismatch.
    pub(crate) fn fast_refresh_env(&mut self, guc_epoch: u64) -> Result<CatalogEnv> {
        let can_fast = self.kept_members.is_empty()
            && self.env.as_ref().is_some_and(|env| {
                env.current_user() == self.user_oid
                    && env.session_user() == self.session_user_oid
                    && env.database() == self.database_oid
                    && matches!(env.as_of_snapshot(), Cow::Borrowed(_))
            })
            && self.txn.as_ref().is_some_and(|t| {
                t.has_snapshot()
                    && !t.has_written()
                    && t.snapshot_with_catalog().is_none()
                    && t.indexed_later().next().is_none()
            })
            && self.env_guc_epoch() == Some(guc_epoch);
        if can_fast {
            let snap = {
                let txn = self
                    .txn
                    .as_mut()
                    .ok_or_else(|| PgError::internal("catalog environment requested without a transaction"))?;
                let kv = txn.kv("SELECT");
                self.db.inner.catalog_cache.snapshot(&kv)?
            };
            if let Some(old) = self.env.as_ref() {
                if old.snapshot().ptr_eq(&snap)
                    && old.snapshot().version() == snap.version()
                    && old.snapshot().reads_same_partitions(&snap)
                    && old.committed().is_none_or(|c| c.ptr_eq(&snap))
                {
                    return Ok(old.clone());
                }
            }
        }
        let env = self.refresh_env()?;
        let record_epoch = self.kept_members.is_empty()
            && self.txn.as_ref().is_some_and(|t| {
                t.has_snapshot()
                    && !t.has_written()
                    && t.snapshot_with_catalog().is_none()
                    && t.indexed_later().next().is_none()
            })
            && matches!(env.as_of_snapshot(), Cow::Borrowed(_));
        self.set_env_guc_epoch(record_epoch.then_some(guc_epoch));
        Ok(env)
    }

    /// Look up a cached simple plan and refresh the tracked GUC snapshot in one TLS borrow.
    pub(crate) fn lookup_simple_plan_with_guc(
        &self,
        sql: &str,
    ) -> Option<(Rc<SimpleCacheEntry>, PlanCacheGucSnapshot)> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let (last_used, entry) = cache.simple.get_mut(sql)?;
            *last_used = tick;
            let entry = Rc::clone(entry);
            let guc_snap = cache.guc_snapshot(&self.guc);
            Some((entry, guc_snap))
        })
    }

    /// Look up a cached unnamed extended plan and refresh the tracked GUC snapshot in one TLS borrow.
    pub(crate) fn lookup_extended_plan_with_guc(
        &self,
        sql: &str,
        declared: &[TypeId],
    ) -> Option<(u64, Rc<ExtendedCacheEntry>, PlanCacheGucSnapshot)> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let entries = cache.extended.get_mut(sql)?;
            let (last_used, hits, entry) = entries.iter_mut().find(|(_, _, e)| e.declared == declared)?;
            *last_used = tick;
            let hits = *hits;
            let entry = Rc::clone(entry);
            let guc_snap = cache.guc_snapshot(&self.guc);
            Some((hits, entry, guc_snap))
        })
    }

    pub(crate) fn lookup_simple_plan(&self, sql: &str) -> Option<Rc<SimpleCacheEntry>> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let (last_used, entry) = cache.simple.get_mut(sql)?;
            *last_used = tick;
            Some(Rc::clone(entry))
        })
    }

    pub(crate) fn record_plan_cache_hit(&self) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                cache.hits += 1;
            }
        });
    }

    pub(crate) fn record_plan_cache_miss(&self) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            map.entry(key).or_default().misses += 1;
        });
    }

    pub(crate) fn remove_simple_plan(&self, sql: &str) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                cache.simple.remove(sql);
            }
        });
    }

    pub(crate) fn insert_simple_plan(&self, sql: String, entry: SimpleCacheEntry) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.entry(key).or_default();
            if !cache.simple.contains_key(&sql) && cache.total_len() >= PLAN_CACHE_CAPACITY {
                cache.evict_one_lru();
            }
            let tick = cache.next_tick();
            cache.simple.insert(sql, (tick, Rc::new(entry)));
        });
    }

    pub(crate) fn lookup_extended_plan(
        &self,
        sql: &str,
        declared: &[TypeId],
    ) -> Option<(u64, Rc<ExtendedCacheEntry>)> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let entries = cache.extended.get_mut(sql)?;
            let (last_used, hits, entry) = entries.iter_mut().find(|(_, _, e)| e.declared == declared)?;
            *last_used = tick;
            Some((*hits, Rc::clone(entry)))
        })
    }

    pub(crate) fn bump_extended_plan_hit(&self, sql: &str, declared: &[TypeId]) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                cache.hits += 1;
                if let Some(entries) = cache.extended.get_mut(sql) {
                    if let Some((_, hits, _)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        *hits = hits.saturating_add(1);
                    }
                }
            }
        });
    }

    pub(crate) fn remove_extended_plan(&self, sql: &str, declared: &[TypeId]) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                if let Some(entries) = cache.extended.get_mut(sql) {
                    entries.retain(|(_, _, e)| e.declared != declared);
                    if entries.is_empty() {
                        cache.extended.remove(sql);
                    }
                }
            }
        });
    }

    pub(crate) fn insert_extended_plan(&self, sql: String, entry: ExtendedCacheEntry) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.entry(key).or_default();
            let exists = cache
                .extended
                .get(&sql)
                .is_some_and(|entries| entries.iter().any(|(_, _, e)| e.declared == entry.declared));
            if !exists && cache.total_len() >= PLAN_CACHE_CAPACITY {
                cache.evict_one_lru();
            }
            let tick = cache.next_tick();
            let entries = cache.extended.entry(sql).or_default();
            if let Some((last_used, hits, existing)) = entries.iter_mut().find(|(_, _, e)| e.declared == entry.declared) {
                *last_used = tick;
                *hits = 0;
                *existing = Rc::new(entry);
            } else {
                entries.push((tick, 0, Rc::new(entry)));
            }
        });
    }

    pub(crate) fn set_extended_generic_plan(
        &self,
        sql: &str,
        declared: &[TypeId],
        generic: GenericPlan,
        generic_cost: f64,
        meta: CachedPlanMeta,
    ) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                if let Some(entries) = cache.extended.get_mut(sql) {
                    if let Some((_, _, entry)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        let updated = Rc::make_mut(entry);
                        updated.generic_plan = Some(generic);
                        updated.generic_cost = Some(generic_cost);
                        updated.meta = meta;
                    }
                }
            }
        });
    }

    pub(crate) fn set_extended_generic_cost(&self, sql: &str, declared: &[TypeId], generic_cost: f64) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                if let Some(entries) = cache.extended.get_mut(sql) {
                    if let Some((_, _, entry)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        let updated = Rc::make_mut(entry);
                        updated.generic_plan = None;
                        updated.generic_cost = Some(generic_cost);
                    }
                }
            }
        });
    }

    pub(crate) fn record_extended_custom_plan(&self, sql: &str, declared: &[TypeId], cost: f64) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                if let Some(entries) = cache.extended.get_mut(sql) {
                    if let Some((_, _, entry)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        let updated = Rc::make_mut(entry);
                        updated.custom_plans = updated.custom_plans.saturating_add(1);
                        updated.total_custom_cost += cost;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_guc_state_tracks_generation_and_placeholders() {
        let guc = GucTable::new(true);
        let mut tracked = TrackedGucState::init(&guc);
        let s0 = tracked.refresh(&guc);
        assert_eq!(s0.planner_guc_epoch, 1);
        assert_eq!(s0.plan_cache_mode(), "auto");
        assert!(!tracked.last_has_placeholders);

        // Unchanged generation reuses snapshot directly without bumping epoch.
        let s1 = tracked.refresh(&guc);
        assert_eq!(s1.planner_guc_epoch, 1);
        assert!(Rc::ptr_eq(&s0.search_path_raw, &s1.search_path_raw));

        // Mutating plan_cache_mode bumps generation and epoch immediately.
        guc.set("plan_cache_mode", &["force_generic_plan".to_string()], crate::guc::GucScope::Session)
            .expect("set mode");
        let s2 = tracked.refresh(&guc);
        assert_eq!(s2.planner_guc_epoch, 2);
        assert_eq!(s2.plan_cache_mode(), "force_generic_plan");

        // Mutating track_activities updates identifies_queries even though it is not a watched planner GUC.
        guc.set("compute_query_id", &["on".to_string()], crate::guc::GucScope::Session)
            .expect("set qid");
        assert!(tracked.refresh(&guc).identifies_queries);
        guc.set("track_activities", &["off".to_string()], crate::guc::GucScope::Session)
            .expect("set track off");
        assert!(!tracked.refresh(&guc).identifies_queries);

        // Defining a custom placeholder updates last_has_placeholders without bumping planner epoch.
        let epoch_before = tracked.refresh(&guc).planner_guc_epoch;
        guc.set("custom.flag", &["on".to_string()], crate::guc::GucScope::Session)
            .expect("set placeholder");
        let s3 = tracked.refresh(&guc);
        assert!(tracked.last_has_placeholders);
        assert_eq!(s3.planner_guc_epoch, epoch_before);
    }
}
