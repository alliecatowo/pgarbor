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
use std::rc::Rc;

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{stack, Oid, PgError, Result};
use pgarbor_core::{SessionHandle, Txn};
use pgarbor_types::text::encoding::{TextCodec, UTF8};
use pgarbor_types::Datum;

use crate::database::Database;
use crate::guc::GucTable;
use crate::notify::ListenState;
use crate::portal::PortalStore;
use crate::prepared::PreparedStore;
use crate::txn_block::BlockState;
use crate::types::{CancelToken, Notification, SessionOptions, TxnStatus};

#[path = "session_cache.rs"]
mod cache;
#[path = "session_plan_cache.rs"]
mod plan_cache;

pub(crate) use cache::{
    cacheable_command_name, ExtendedCacheEntry, PlanCacheGucSnapshot, SimpleCacheEntry,
};
use cache::SESSION_PLAN_CACHES;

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
    /// Separate PRNG state for statement/transaction log sampling (never disturbs SQL `random()`).
    pub(crate) log_rng: Cell<u64>,
    /// Zero-allocation cache of [`crate::stmt_log::StmtLogConfig`] keyed by `self.guc.generation()`.
    pub(crate) stmt_log_cache: Cell<(u64, crate::stmt_log::StmtLogConfig)>,
    /// Whether the current transaction was selected by `log_transaction_sample_rate`.
    pub(crate) txn_sampled: Cell<bool>,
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
    pub fn set_copy_channel(&mut self, chan: Option<Box<dyn pgarbor_exec::copy::CopyChannel>>) { self.copy_channel = chan; }
    /// Install or clear per-session dynamic masking (zero overhead when `None`).
    pub fn set_masking(&mut self, cfg: Option<pgarbor_exec::context::MaskConfig>) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|c| { c.borrow_mut().entry(key).or_default().masking = cfg.map(Rc::new); });
    }
    pub(crate) fn masking(&self) -> Option<Rc<pgarbor_exec::context::MaskConfig>> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|c| c.borrow().get(&key).and_then(|s| s.masking.clone()))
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
        self.db.engine().clear_session_synchronous_commit(self.handle.id());
        self.db.engine().clear_session_commit_tuning(self.handle.id());
        self.closed = true;
        self.clear_plan_cache();
    }

    pub(crate) fn shutdown(&mut self) {
        stack::deep(|| self.shutdown_deep());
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
        self.db.engine().clear_session_commit_tuning(self.handle.id());
        self.block = BlockState::Idle;
        self.txn_sampled.set(false);
        self.handle.shared().interrupts.begin_exit();
        // Release session advisory locks before dropping temporary objects so another session's
        // open schema change asking for the same advisory lock does not block temp cleanup.
        let _ = self.db.engine().locks().advisory_release_all(self.handle.id(), false);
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

impl Session {
    #[inline]
    fn plan_cache_key(&self) -> usize {
        std::sync::Arc::as_ptr(self.handle.shared()) as usize
    }
}
