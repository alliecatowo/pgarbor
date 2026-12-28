//! One statement through the whole pipeline (lease API-08, north-star): parse result -> bind -> plan ->
//! execute, plus session-level statements and the DDL retry loop. The simple-query driver
//! (`simple_query`), the extended protocol (`extended`/`portal`) and `prepared` all call into here.
//!
//! ## `run_statement(raw, params)` (simple protocol; `params` empty)
//! Precondition: the caller ran `ensure_txn` (state `Started`/`ImplicitBlock`/`InBlock`/`Failed`).
//! 1. **Activity / limits**: `shared.update_activity(|a| { a.state = Active; a.query = <whole query text>;
//!    a.query_start_us = now })`; `interrupts().begin_statement(deadline)` with `guc_derive::wait_limits`
//!    (`statement_timeout`); `txn.set_limits(..)`. On exit (success or error): `end_statement`, activity back to
//!    `idle` / `idle in transaction` / `idle in transaction (aborted)` (`BackendState::after_statement`).
//! 2. **Failed block**: before binding anything else, if `block == Failed`: bind ONLY with the cached
//!    env (`self.env`, no catalog access needed for transaction control) to learn whether the statement is
//!    COMMIT/ROLLBACK/ROLLBACK TO; others fail with `core::error::in_failed_transaction()` (25P02). A
//!    statement that cannot be bound without a snapshot while failed is rejected 25P02 as well.
//! 3. **Snapshot**: statements that read or write data or catalog (everything except transaction control,
//!    SET/RESET/SHOW, DISCARD, PREPARE/DEALLOCATE of known names, LISTEN/NOTIFY, SET ROLE...) call
//!    `txn.begin_statement()` (READ COMMITTED takes a fresh snapshot per statement) BEFORE `refresh_env`.
//!    Session-control statements must NOT call it, so `SET TRANSACTION ISOLATION LEVEL` stays legal after
//!    `SET`.
//! 4. **Bind**: `pgarbor_sql::bind(raw, &bind_context(&env, declared))` -> `BindOutput{statement,
//!    param_types, notices}`; notices go to the statement output.
//! 5. **Dispatch** on the bound statement:
//!    * `Transaction(t)` -> `txn_block::exec_transaction_stmt`;
//!    * `Set/Reset/Show/SetRole/SetSessionAuthorization/Discard/Listen/Unlisten/Notify` ->
//!      `session_utility::*`; `Prepare/Execute/Deallocate` -> `prepared::*`;
//!    * `Lock` requires a transaction block, checked before it is bound (`check_lock_table_block`);
//!      `Maintenance` of `Vacuum` inside a block: 25001 `VACUUM cannot run inside a transaction block`;
//!      outside a block `Vacuum` runs in `vacuum_in_own_transactions`, one transaction per relation;
//!      `CreateDatabase`/`DropDatabase`: 25001 `CREATE DATABASE cannot run inside a transaction block`
//!      (then the executor's 0A000);
//!    * `Explain` whose inner statement is `Execute`: substitute the prepared statement's bound inner
//!      statement and parameter values before calling the executor;
//!    * plannable (`is_plannable`): `pgarbor_plan::plan(&stmt, &plan_context(.., param_values: Some(values)
//!      if any parameter else None, ..))` -> `Plan`;
//!    * everything else: straight to the executor.
//! 6. **Execute**: `with_exec(command, ..., |cx| pgarbor_exec::execute_with_channel(&stmt, plan.as_ref(), cx,
//!    chan))` where `chan` is the COPY channel installed by the wire layer (`Session::set_copy_channel`,
//!    default: `NoCopyChannel`, so `COPY ... STDIN/STDOUT` without a channel fails 0A000). `ExecResult` -> `StatementResult` (columns via `column_infos`; for `Rows`
//!    results from `Query` statements the binder's `OutputColumn` names/types equal the plan's).
//! 7. **Catalog retry** (READ COMMITTED only): if execution fails with `pgarbor_exec::error::
//!    is_catalog_retry(&e)` and fewer than `MAX_CATALOG_ATTEMPTS`
//!    attempts were made: `txn.begin_statement()` (fresh snapshot), `refresh_env`, re-bind, re-plan,
//!    re-execute. Any other error propagates (the caller aborts per `txn_block`).
//!    What the given-up attempt did is undone first, inside `with_exec` (amendment pgarbor-restart-01). A
//!    statement that has exchanged COPY data with the client is not run again.
//! 8. **After success**: `guc.take_reported_changes()` -> `param_status`, pending notices, `listen`/NOTIFY
//!    stay queued until commit. Row-returning results are materialized (`Vec<Vec<Datum>>`).
//! Statement text for `pg_stat_activity.query`: the WHOLE submitted string (`raw.source.text()`).
use std::sync::Arc;
use std::rc::Rc;
use pgarbor_plan::context::PlannedSizes;
use pgarbor_common::time::{Instant, SystemTime, UNIX_EPOCH};

use pgarbor_catalog::ddl::drop_stmt::DropKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::attempt::Basis;
use pgarbor_core::types::{IsolationLevel, TxnState, WaitLimits};
use pgarbor_core::locks::LockMode;
use pgarbor_core::{AcquireResult, BackendState, Txn, WaitPolicy};
use pgarbor_catalog::model::{ObjClass, Persistence, RelKind};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::copy::CopyChannel;
use pgarbor_exec::eval::eval_standalone;
use pgarbor_exec::execute::NoCopyChannel;
use pgarbor_exec::{execute_with_channel, vacuum_relation, finish_vacuum, vacuum_work_list, ExecResult};
use pgarbor_plan::Plan;
use pgarbor_sql::classify::{classify_parsed, StmtClass, StmtFamily};
use pgarbor_sql::extra_stmt::ExtraStatement;
use pgarbor_sql::ir::{BoundCreateTableAs, BoundDrop, CopyDirection, BoundExecute, BoundExplain, BoundExpr, BoundStatement, BoundVacuum, CopyTarget, ExprKind, InsertSource, MaintenanceKind, RangeEntry, RangeKind};
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::text::encoding::UTF8;
use pgarbor_types::{Datum, TypeId};

use crate::guc_derive;
use crate::session::Session;
use crate::txn_block::{allowed_in_failed_block, BlockState};
use crate::types::{StatementOutput, StatementResult};

/// A COPY channel that notes that data went through it.
struct Watched<'a> {
    chan: &'a mut dyn CopyChannel,
    used: &'a mut bool,
}

impl CopyChannel for Watched<'_> {
    fn start(&mut self, direction: CopyDirection, binary: bool, columns: usize) -> Result<()> {
        *self.used = true;
        self.chan.start(direction, binary, columns)
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        *self.used = true;
        self.chan.read_chunk()
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        *self.used = true;
        self.chan.write_chunk(data)
    }
    fn notices(&mut self, queue: &mut Vec<PgError>) -> Result<()> {
        self.chan.notices(queue)
    }
}

/// Parameters for one execution (empty for the simple protocol).
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct ParamValues {
    /// Final parameter types ($1..$n); for the simple protocol empty.
    pub types: Vec<TypeId>,
    pub values: Vec<Datum>,
}

/// Bind/plan/execute attempts of one statement under READ COMMITTED (module docs, step 7).
pub(crate) const MAX_CATALOG_ATTEMPTS: u32 = 100;

impl Session {
    /// A partitioned index cannot be dropped CONCURRENTLY (PostgreSQL `RemoveRelations`), except that of a
    /// temporary table, which no other session can use: the word means nothing there.
    fn reject_concurrent_partitioned_drop(&mut self, drop: &BoundDrop) -> Result<()> {
        let env = self.refresh_env()?;
        for target in &drop.targets {
            let partitioned = match env.lookup_class(target.schema.as_deref(), &target.name)? {
                Some(ClassRef::Index(oid)) => {
                    let snap = env.snapshot();
                    snap.index(oid)
                        .and_then(|i| snap.relation(i.table))
                        .is_some_and(|t| t.kind == RelKind::PartitionedTable && t.persistence != Persistence::Temp)
                }
                _ => false,
            };
            if partitioned {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot drop partitioned index \"{}\" concurrently", target.name),
                ));
            }
        }
        Ok(())
    }

    /// Run one parsed statement end to end (module docs). Returns the output with notices and
    /// ParameterStatus changes. Errors are NOT cleaned up here: the caller applies
    /// `abort_after_error`.
    pub(crate) fn run_statement(&mut self, raw: &RawStatement, params: &ParamValues) -> Result<StatementOutput> {
        self.run_statement_started_with_query(raw, params, now_unix_us(), true)
    }

    /// `run_statement` for a statement whose start time is `started` (unix us). A simple Query
    /// string shares one start time across its statements: PostgreSQL sets the statement start
    /// once per message, so `statement_timestamp()` agrees with the transaction start that the
    /// same message began. `simple_query` already populated `activity.query` for this `started`.
    pub(crate) fn run_statement_started(
        &mut self,
        raw: &RawStatement,
        params: &ParamValues,
        started: u64,
    ) -> Result<StatementOutput> {
        self.run_statement_started_with_query(raw, params, started, false)
    }

    fn run_statement_started_with_query(
        &mut self,
        raw: &RawStatement,
        params: &ParamValues,
        started: u64,
        update_query: bool,
    ) -> Result<StatementOutput> {
        let shared = Arc::clone(self.handle.shared());
        let text = raw.source.text();
        if shared.interrupts.take_memory_log() {
            self.log_memory_contexts();
        }
        let identified = self.identifies_queries();
        let query_id = identified.then(|| crate::query_id::query_id(text));
        shared.update_activity(|a| {
            a.query_id = query_id;
            a.state = BackendState::Active;
            if update_query || a.query_start_us != Some(started) {
                if a.query != text {
                    a.query.clear();
                    a.query.push_str(text);
                }
            }
            a.query_start_us = Some(started);
            a.state_change_ms = started / 1000;
        });

        let pgss = crate::pg_stat_statements::global();
        let pgss_t0 = (pgss.is_enabled() && !text.is_empty()).then(Instant::now);
        let outcome = self.run_statement_inner(raw, params, identified);
        if let (Some(t0), Ok(out)) = (pgss_t0, &outcome) {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let qid = query_id.unwrap_or_else(|| crate::query_id::query_id(text));
            let rows = out.result.rows().len() as i64;
            pgss.record_exec(self.user_oid, self.database_oid, qid, true, text, elapsed_ms, rows);
        }

        shared.interrupts.end_statement();
        let finished = now_unix_ms();
        // An error inside an explicit block is marked failed by the caller (`abort_after_error`), so
        // the backend reports the aborted state already.
        let state = match &outcome {
            Err(_) if self.block == BlockState::InBlock => BackendState::IdleInTransactionAborted,
            _ => BackendState::after_statement(self.txn.as_ref().map_or(TxnState::Idle, |t| t.state())),
        };
        shared.update_activity(|a| {
            a.state = state;
            a.state_change_ms = finished;
            a.wait = None;
        });
        outcome
    }

    /// Whether `pg_stat_activity.query_id` is reported for the statements of this session.
    fn identifies_queries(&self) -> bool {
        let setting = |name| self.guc.show(name).ok();
        matches!(setting("compute_query_id").as_deref(), Some("on" | "regress"))
            && setting("track_activities").as_deref() != Some("off")
    }

    /// The settings a client's query string is lexed under.
    pub(crate) fn lexing(&self) -> pgarbor_sql::Lexing {
        let on = |name| self.guc.show(name).map_or(true, |value| value != "off");
        pgarbor_sql::Lexing {
            standard_conforming_strings: on("standard_conforming_strings"),
            escape_string_warning: on("escape_string_warning"),
            backslash_quote: on("backslash_quote"),
            encoding: self.guc.text_codec().map_or(UTF8, |codec| codec.server),
        }
    }

    /// Drop the notices below `client_min_messages` (INFO is always sent).
    pub(crate) fn filter_client_notices(&self, notices: &mut Vec<PgError>) {
        if notices.is_empty() {
            return;
        }
        let min = self.guc.show("client_min_messages").unwrap_or_default();
        notices.retain(|n| pgarbor_exec::context::reaches_client(n.severity, &min));
    }

    /// Bind `raw` against the current env with `declared` parameter types (module docs step 4).
    /// LOCK TABLE outside a transaction block fails before its names are looked up.
    pub(crate) fn check_lock_table_block(&self, raw: &RawStatement) -> Result<()> {
        let encoding = self.guc.text_codec().map_or(UTF8, |codec| codec.server);
        match raw.locks_tables(encoding)? {
            true => self.require_any_block("LOCK TABLE"),
            false => Ok(()),
        }
    }

    /// PG `PreventCommandIfReadOnly` runs before parse analysis, so REFRESH MATERIALIZED VIEW is refused in a
    /// read-only transaction before its relation is looked up.
    pub(crate) fn check_refresh_read_only(&self, raw: &RawStatement) -> Result<()> {
        if matches!(raw.as_extra(), Some(ExtraStatement::RefreshMaterializedView { .. })) {
            self.txn.as_ref().map_or(Ok(()), |t| t.check_writable("REFRESH MATERIALIZED VIEW"))?;
        }
        Ok(())
    }

    /// Only the analysis of `raw`, for its errors.
    pub(crate) fn analyze_statement(&mut self, raw: &RawStatement, params: &ParamValues) -> Result<()> {
        if statement_needs_snapshot(raw) {
            self.live_txn()?.begin_statement()?;
        }
        self.refresh_env()?;
        self.bind_statement(raw, &params.types).map(drop)
    }

    pub(crate) fn bind_statement(&mut self, raw: &RawStatement, declared: &[TypeId]) -> Result<BindOutput> {
        let env = self
            .env
            .as_ref()
            .ok_or_else(|| PgError::internal("statement bound without a catalog environment"))?;
        let mut lost = Vec::new();
        let bound = self.bind_context(env, declared.to_vec()).and_then(|ctx| pgarbor_sql::bind_keeping_notices(raw, &ctx, &mut lost));
        self.pending_notices.append(&mut lost);
        bound
    }

    /// ACCESS SHARE on the views a statement reads, held to the end of the transaction, so DROP and
    /// ALTER of a view wait for its readers. A wait means the statement was bound against a catalog
    /// the lock holder may have changed: bind it again.
    pub(crate) fn lock_views(&mut self, views: &[pgarbor_common::Oid]) -> Result<()> {
        match views {
            [] => Ok(()),
            &[view] => self.lock_named(&[(view, LockMode::AccessShare)]),
            many => {
                let locks: Vec<_> = many.iter().map(|&view| (view, LockMode::AccessShare)).collect();
                self.lock_named(&locks)
            }
        }
    }

    /// Lock the relations that `bound` names, which is prepared but does not run now, as PG's analysis
    /// does. Fails like [`Session::lock_views`] if `bound` may be out of date.
    pub(crate) fn lock_prepared(&mut self, bound: &BoundStatement) -> Result<()> {
        if self.txn.as_ref().map_or(true, |t| !t.has_snapshot()) || self.env.is_none() {
            return Ok(());
        }
        if let Some(oid) = simple_dml_lock_oid(bound) {
            return self.lock_named(&[(oid, LockMode::RowExclusive)]);
        }
        let written = match bound {
            BoundStatement::Insert(i) => Some(i.target.oid),
            BoundStatement::Update(u) => Some(u.target.oid),
            BoundStatement::Delete(d) => Some(d.target.oid),
            BoundStatement::Merge(m) => Some(m.target.oid),
            BoundStatement::Query(_) => None,
            _ => return Ok(()),
        };
        let locks = {
            let Some(env) = self.env.as_ref() else { return Ok(()) };
            let mut locks: Vec<_> = written.map(|oid| (oid, LockMode::RowExclusive)).into_iter().collect();
            for object in pgarbor_sql::deparse::query::statement_dependencies(env, bound)? {
                let relation = object.class == ObjClass::Relation && env.snapshot().relation(object.oid).is_some();
                if relation && !locks.iter().any(|(oid, _)| *oid == object.oid) {
                    locks.push((object.oid, LockMode::AccessShare));
                }
            }
            locks
        };
        self.lock_named(&locks)
    }

    fn lock_named(&mut self, locks: &[(pgarbor_common::Oid, LockMode)]) -> Result<()> {
        if locks.is_empty() || self.block == BlockState::Failed {
            return Ok(());
        }
        let mut waited = false;
        let uses_stmt_snap;
        {
            let txn = self.live_txn()?;
            for &(relation, mode) in locks {
                if txn.lock_relation(relation, mode, WaitPolicy::NoWait)? == AcquireResult::NotAvailable {
                    txn.lock_relation(relation, mode, WaitPolicy::Block)?;
                    waited = true;
                }
            }
            uses_stmt_snap = txn.isolation().uses_statement_snapshot();
        }
        // A catalog change can commit before even the nonblocking grant, so
        // validate the binding after every lock has been acquired.
        let catalog_keys = catalog_lock_keys();
        let current = if waited && uses_stmt_snap {
            self.live_txn()?.snapshot_matches_head(None)?
        } else if self.live_txn()?.snapshot_matches_head(Some(&catalog_keys))? {
            true
        } else {
            // Catalog changes that leave these relations alone, other sessions' own tables say, do not count.
            let basis = self.env.as_ref().map(|env| Basis(Arc::new(env.snapshot().clone())));
            let txn = self.live_txn()?;
            txn.set_statement_basis(basis);
            let kv = txn.kv("");
            let mut concerned = false;
            for (relation, _) in locks {
                concerned = concerned || pgarbor_exec::txn::catalog_change_concerns(&kv, *relation)?;
            }
            !concerned
        };
        if !current {
            return Err(pgarbor_exec::error::catalog_retry());
        }
        Ok(())
    }

    /// Everything of `run_statement` between the activity bookkeeping (module docs, steps 1-8).
    fn run_statement_inner(&mut self, raw: &RawStatement, params: &ParamValues, identified: bool) -> Result<StatementOutput> {
        self.follow_server_settings()?;
        let limits = guc_derive::wait_limits(&self.guc, Instant::now())?;
        self.handle.shared().interrupts.begin_statement(limits.statement_deadline);
        if let Some(txn) = self.txn.as_mut() {
            txn.set_limits(limits);
        }
        self.notices_sent = 0;
        let outcome = self.run_attempts(raw, params, identified);
        if let Some(txn) = self.txn.as_mut() {
            txn.end_passing_statement();
        }
        self.settle_attempts(outcome, &limits)
    }

    /// No attempt follows: what abandoned ones left to account for is settled.
    pub(crate) fn settle_attempts<T>(&mut self, outcome: Result<T>, limits: &WaitLimits) -> Result<T> {
        if let Some(txn) = self.txn.as_mut() {
            txn.forget_attempts();
        }
        let settled = self.db.engine().locks().advisory_settle(self.handle.shared(), limits);
        // A statement that has committed rows (COMMIT, or a procedure that commits) is not reported as failed:
        // the lock stays owed.
        let committed = self.txn.is_none() || self.mid_statement_commit;
        outcome.and_then(|done| if committed { Ok(done) } else { settled.map(|()| done) })
    }

    /// Steps 1-8 with the restarts of step 7.
    fn run_attempts(&mut self, raw: &RawStatement, params: &ParamValues, identified: bool) -> Result<StatementOutput> {
        let mut notices: Vec<PgError> = Vec::new();
        let mut attempt: u32 = 0;
        self.mid_statement_commit = false;
        self.rows_left = false;
        self.copied = false;
        self.forget_kept_members();
        let queued = self.pending_notices.len();
        let result = loop {
            attempt += 1;
            // After repeated optimistic retries under heavy concurrent DDL churn, take the
            // database DDL lock for this attempt before beginning the statement snapshot so a
            // slower bind/plan cycle (such as CTAS with GROUP BY CUBE) cannot be starved out by
            // fast unrelated DDL commits.
            if attempt >= 8
                && self.block == BlockState::Started
                && self.read_committed()
                && statement_needs_snapshot(raw)
                && self.txn.as_ref().is_some_and(|t| !t.holds_key(catalog_lock_keys()[0]))
            {
                let key = catalog_lock_keys()[0];
                self.live_txn()?.lock_key(key, LockMode::ForUpdate, WaitPolicy::Block)?;
            }
            // Only the last attempt's notices are reported.
            notices.clear();
            self.pending_notices.truncate(queued);
            match self.run_attempt(raw, params, identified, &mut notices) {
                Ok(result) => break result,
                Err(e)
                    if attempt < MAX_CATALOG_ATTEMPTS
                        && is_catalog_retry(&e)
                        && !self.mid_statement_commit
                        && !self.rows_left
                        && !self.copied => continue,
                Err(e) => {
                    if let Some(txn) = self.txn.as_mut() {
                        txn.unpin_snapshot();
                    }
                    // Notices raised before the failure stay queued for the caller (sent before the error).
                    self.pending_notices.append(&mut notices);
                    // The cached catalog may predate what a procedure committed before failing.
                    if self.mid_statement_commit {
                        self.env = None;
                    }
                    return Err(e);
                }
            }
        };

        if let Some(txn) = self.txn.as_mut() {
            txn.unpin_snapshot();
        }

        // Notices in wire order: bind and executor notices (already in `notices`), then the notices the
        // transaction-control layer queued while running this statement.
        notices.append(&mut self.pending_notices);
        self.filter_client_notices(&mut notices);
        let param_status = self.take_reported_changes();
        Ok(StatementOutput { earlier: Vec::new(), result, notices, param_status, result_formats: Vec::new() })
    }

    /// One bind/plan/execute attempt (steps 2-6). Notices are appended to `notices` as they arise.
    fn run_attempt(
        &mut self,
        raw: &RawStatement,
        params: &ParamValues,
        identified: bool,
        notices: &mut Vec<PgError>,
    ) -> Result<StatementResult> {
        // Step 2 (failed block) and steps 3-4 (snapshot, catalog refresh, bind).
        let bound = if self.block == BlockState::Failed {
            match self.bind_statement(raw, &params.types) {
                Ok(out) if allowed_in_failed_block(&out.statement) => out,
                _ => return Err(pgarbor_core::error::in_failed_transaction()),
            }
        } else {
            if raw.drops_index_concurrently()? {
                self.prevent_in_transaction_block("DROP INDEX CONCURRENTLY")?;
            }
            self.check_lock_table_block(raw)?;
            self.check_refresh_read_only(raw)?;
            let needs_snapshot = match raw.as_extra() {
                // Changing constraint modes reads only the catalog, unless postponed checks are waiting.
                Some(ExtraStatement::SetConstraints { .. }) => self.deferred.has_pending(),
                _ => statement_needs_snapshot(raw),
            };
            if needs_snapshot {
                self.live_txn()?.begin_statement()?;
            } else if statement_reads_in_passing(raw) {
                self.live_txn()?.begin_passing_statement()?;
            }
            // Constraint names are resolved against the current catalog even without a snapshot,
            // so the environment of an earlier statement must not be reused.
            if !needs_snapshot
                && matches!(raw.as_extra(), Some(ExtraStatement::SetConstraints { names: Some(_), .. }))
                && !self.live_txn()?.has_snapshot()
            {
                self.env = None;
            }
            self.refresh_env()?;
            self.bind_statement(raw, &params.types)?
        };
        let BindOutput { mut statement, param_types, notices: bind_notices, views, .. } = bound;
        notices.extend(bind_notices);
        // What the analysis of a plannable statement shares with equal ones replaces the hash of its text.
        if identified
            && matches!(
                statement,
                BoundStatement::Query(_)
                    | BoundStatement::Insert(_)
                    | BoundStatement::Update(_)
                    | BoundStatement::Delete(_)
                    | BoundStatement::Merge(_)
            )
        {
            let query_id = Some(pgarbor_sql::jumble::query_id(&statement));
            self.handle.shared().update_activity(|a| a.query_id = query_id);
        }
        if let BoundStatement::Explain(explain) = &statement {
            if let Some((n, position)) = explain.options.unbound_param {
                if n as usize > params.values.len() {
                    let mut error =
                        PgError::new(SqlState::UNDEFINED_PARAMETER, format!("there is no parameter ${n}"));
                    error.position = position;
                    return Err(error);
                }
            }
        }
        self.lock_views(&views)?;
        // Every query of a rewritten statement is locked before the first one runs (PG `AcquireRewriteLocks`),
        // so that a change committed meanwhile is found while nothing is written yet.
        if let BoundStatement::Rewritten(rewritten) = &statement {
            for query in &rewritten.queries {
                self.lock_prepared(query)?;
            }
        }

        if let BoundStatement::Drop(drop) = &mut statement {
            if raw.drops_index_concurrently()? {
                self.reject_concurrent_partitioned_drop(drop)?;
                drop.concurrently = true;
            }
        }

        // Step 5: session-level statements never reach the executor.
        if let Some(mut result) = self.exec_session_statement(&statement, Some(raw))? {
            if let (Some(tag), StatementResult::Command { tag: completion }) = (raw.session_completion_tag(), &mut result) {
                *completion = tag.to_string();
            }
            return Ok(result);
        }

        // PG refuses a schema change in a read-only transaction before it asks whether the command may run
        // inside a transaction block.
        if matches!(statement, BoundStatement::CreateIndex(_) | BoundStatement::AlterTable(_)
            | BoundStatement::Alter(_) | BoundStatement::Ext(_) | BoundStatement::CreateDatabase(_)
            | BoundStatement::DropDatabase { .. } | BoundStatement::CreateTablespace(_)
            | BoundStatement::DropTablespace { .. })
        {
            self.txn.as_ref().map_or(Ok(()), |t| t.check_writable(&statement.tag()))?;
        }

        match &statement {
            BoundStatement::SetConstraints(_) => self.warn_no_transaction_block("SET CONSTRAINTS"),
            BoundStatement::Maintenance { kind: MaintenanceKind::Cluster { .. }, targets, .. } if targets.is_empty() => {
                self.prevent_in_transaction_block("CLUSTER")?
            }
            // A partitioned table is clustered one partition per transaction.
            BoundStatement::Maintenance { kind: MaintenanceKind::Cluster { .. }, targets, .. } => {
                let env = self.refresh_env()?;
                let kind = targets.first().and_then(|t| env.snapshot().relation(*t)).map(|r| r.kind);
                if kind == Some(pgarbor_catalog::model::RelKind::PartitionedTable) {
                    self.prevent_in_transaction_block("CLUSTER")?
                }
            }
            BoundStatement::Vacuum(v) if v.vacuum => {
                self.prevent_in_transaction_block("VACUUM")?
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::ReindexConcurrently { .. }, .. } => {
                self.prevent_in_transaction_block("REINDEX CONCURRENTLY")?
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::ReindexMultiple(command)
                | MaintenanceKind::ReindexNotOwner { command, .. }, .. } => {
                self.prevent_in_transaction_block(command)?
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::ReindexEmptySchema { concurrently, .. }, .. } => {
                let command = if *concurrently { "REINDEX CONCURRENTLY" } else { "REINDEX SCHEMA" };
                self.prevent_in_transaction_block(command)?
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::Reindex, targets, .. } => {
                let env = self.refresh_env()?;
                pgarbor_exec::utility::check_partitioned_reindex(env.snapshot(), targets, |command| {
                    self.prevent_in_transaction_block(command)
                })?;
            }
            BoundStatement::CreateIndex(spec) if spec.concurrently => {
                self.prevent_in_transaction_block("CREATE INDEX CONCURRENTLY")?
            }
            BoundStatement::AlterTable(alter) if alter.commands.iter().any(|c| matches!(c,
                pgarbor_sql::ir::AlterTableCmd::DetachPartition { mode: pgarbor_sql::ir::DetachMode::Concurrently, .. })) => {
                self.prevent_in_transaction_block("ALTER TABLE ... DETACH CONCURRENTLY")?
            }
            BoundStatement::Ext(ext) => {
                let env = self.refresh_env()?;
                if let Some(command) = pgarbor_exec::ddl_ext::subscription_outside_block(&env, ext) {
                    self.prevent_in_transaction_block(command)?
                }
            }
            BoundStatement::CreateDatabase(_) => self.prevent_in_transaction_block("CREATE DATABASE")?,
            BoundStatement::DropDatabase { .. } => self.prevent_in_transaction_block("DROP DATABASE")?,
            BoundStatement::CreateTablespace(_) => self.prevent_in_transaction_block("CREATE TABLESPACE")?,
            BoundStatement::DropTablespace { .. } => self.prevent_in_transaction_block("DROP TABLESPACE")?,
            BoundStatement::Alter(action) if matches!(**action, pgarbor_sql::ir::AlterAction::DatabaseTablespace { .. }) => {
                self.prevent_in_transaction_block("ALTER DATABASE SET TABLESPACE")?
            }
            _ => {}
        }

        // Outside a transaction block VACUUM and ANALYZE commit between relations.
        if let BoundStatement::Vacuum(v) = &statement {
            if self.block == BlockState::Started {
                return self.vacuum_in_own_transactions(v, notices);
            }
        }

        let mut values = params.values.clone();
        let mut types = param_types;

        // EXPLAIN EXECUTE: run the prepared statement's inner statement under EXPLAIN.
        let substituted = match &statement {
            BoundStatement::Explain(explain) => match explain.statement.as_ref() {
                BoundStatement::Execute(exe) => {
                    let (inner, vals, ptypes, generic) = self.explain_execute_parts(exe, raw)?;
                    let explain_stmt = BoundStatement::Explain(Box::new(BoundExplain {
                        options: explain.options.clone(),
                        statement: Box::new(inner),
                        option_error: explain.option_error.clone(),
                    }));
                    Some((explain_stmt, vals, ptypes, generic))
                }
                _ => None,
            },
            _ => None,
        };
        // CREATE TABLE AS EXECUTE: the prepared statement supplies the query and the columns.
        let ctas = match &mut statement {
            BoundStatement::CreateTableAs(ctas) => Some(ctas),
            BoundStatement::Explain(explain) => match explain.statement.as_mut() {
                BoundStatement::CreateTableAs(ctas) => Some(ctas),
                _ => None,
            },
            _ => None,
        };
        if let Some(ctas) = ctas {
            if let Some((vals, ptypes)) = self.resolve_ctas_execute(ctas, raw)? {
                values = vals;
                types = ptypes;
            }
        }
        let mut generic_explain = None;
        if let Some((explain_stmt, vals, ptypes, generic)) = substituted {
            statement = explain_stmt;
            values = vals;
            types = ptypes;
            generic_explain = generic;
        }

        // Step 5 (plannable statements) and step 6 (execute).
        // A generic plan (EXPLAIN EXECUTE under force_generic_plan) shows `$n`, not the supplied values.
        let plan_values: &[Datum] = if generic_explain.is_some() { &[] } else { &values };
        let pgss = crate::pg_stat_statements::global();
        let plan_t0 = (pgss.is_enabled() || self.guc.auto_explain_config().is_some()).then(Instant::now);
        let plan = self.plan_statement(&statement, &types, plan_values)?;
        let plan_ms = plan_t0.map(|t0| t0.elapsed().as_secs_f64() * 1000.0);
        if let (Some(ms), Some(_)) = (plan_ms, plan.as_ref()) {
            if pgss.is_enabled() {
                let text = raw.source.text();
                let qid = pgarbor_sql::jumble::query_id(&statement);
                pgss.record_plan(self.user_oid, self.database_oid, qid, true, text, ms);
            }
        }
        let auto_cfg = if statement.is_plannable() && !matches!(statement, BoundStatement::Explain(_)) {
            self.guc.auto_explain_config().filter(|cfg| should_sample_auto_explain(cfg.sample_rate))
        } else {
            None
        };
        let env = self
            .env
            .clone()
            .ok_or_else(|| PgError::internal("statement executed without a catalog environment"))?;
        let command = command_name(&statement);
        // COPY sends data while it runs, so it also gets the notices that come before that data.
        let mut earlier: Vec<PgError> = Vec::new();
        let outlet = match (&statement, plan.as_ref()) {
            (BoundStatement::Query(_), Some(plan)) if self.declaring.is_none() && self.row_sink.is_some() => {
                self.row_outlet(self.column_infos(&env, &plan.output)?, &[], true)?
            }
            _ => None,
        };
        if matches!(statement, BoundStatement::Copy(_)) || outlet.is_some() {
            earlier.append(notices);
            earlier.append(&mut self.pending_notices);
        }
        let mut channel = self.copy_channel.take();
        // Data the client has sent or been sent cannot be asked for, or sent, a second time.
        let mut copied = false;
        let for_cursor = self.declaring.is_some();
        let backward = plan.as_ref().is_some_and(|p| p.root.supports_backward_scan());
        let mut source = None;
        let takes_rows = self.rule_results.is_some() && matches!(statement, BoundStatement::Rewritten(_));
        let mut rule_rows = takes_rows.then(Vec::new);
        let auto_analyze_direct = auto_cfg.is_some_and(|cfg| cfg.log_analyze)
            && plan.is_some()
            && !for_cursor
            && outlet.is_none()
            && !takes_rows
            && matches!(
                statement,
                BoundStatement::Query(_)
                    | BoundStatement::Insert(_)
                    | BoundStatement::Update(_)
                    | BoundStatement::Delete(_)
                    | BoundStatement::Merge(_)
            );
        let mut auto_actuals: Option<Vec<pgarbor_plan::explain_fmt::NodeActual>> = None;
        let auto_t0 = auto_cfg.map(|_| Instant::now());
        let executed = self.with_exec(command, &env, values, types.clone(), |cx| {
            cx.stmt.for_cursor = for_cursor;
            cx.stmt.rule_rows = rule_rows.take();
            cx.stmt.generic_plan = generic_explain;
            cx.se.notices.borrow_mut().append(&mut earlier);
            cx.stmt.outlet = outlet.as_ref().map(crate::row_stream::as_exec);
            let mut result = if auto_analyze_direct {
                if let Some(p) = plan.as_ref() {
                    cx.se.options.collect_stats = true;
                    let run = (|| -> Result<ExecResult> {
                        let mut stream = pgarbor_exec::open_plan(p, cx)?;
                        let rows = stream.fetch(cx, None)?;
                        let tag = stream.command_tag();
                        auto_actuals = stream.actuals();
                        let has_result = matches!(p.kind, pgarbor_plan::plan::PlanKind::Select) || !p.output.is_empty();
                        if has_result {
                            Ok(ExecResult::Rows { desc: p.output.clone(), rows, tag })
                        } else {
                            Ok(ExecResult::Command { tag })
                        }
                    })();
                    cx.se.options.collect_stats = false;
                    run
                } else {
                    execute_with_channel(&statement, plan.as_ref(), cx, &mut NoCopyChannel)
                }
            } else {
                match channel.as_deref_mut() {
                    Some(chan) => execute_with_channel(&statement, plan.as_ref(), cx, &mut Watched { chan, used: &mut copied }),
                    None => execute_with_channel(&statement, plan.as_ref(), cx, &mut NoCopyChannel),
                }
            };
            crate::row_stream::put_last(outlet.as_ref(), cx, &mut result);
            source = cx.stmt.cursor_source.take();
            rule_rows = cx.stmt.rule_rows.take();
            result
        });
        let auto_elapsed_ms = auto_t0.map(|t0| t0.elapsed().as_secs_f64() * 1000.0);
        // Put the COPY channel back on success and on error alike.
        self.copy_channel = channel;
        self.rows_left |= outlet.as_ref().is_some_and(|o| o.borrow().sent);
        self.copied |= copied;
        notices.append(&mut earlier);
        let (exec_result, side) = executed?;
        notices.extend(side.notices);
        if let (Some(cfg), Some(plan_ref), Some(elapsed_ms)) = (auto_cfg, plan.as_ref(), auto_elapsed_ms) {
            if elapsed_ms >= cfg.log_min_duration_ms as f64 {
                if let Some(notice) = format_auto_explain_notice(
                    cfg,
                    raw.source.text(),
                    plan_ref,
                    plan_ms.unwrap_or(0.0),
                    elapsed_ms,
                    auto_actuals,
                    self.identifies_queries().then(|| pgarbor_sql::jumble::query_id(&statement)),
                ) {
                    notices.push(notice);
                }
            }
        }
        self.set_rule_results(&env, rule_rows)?;
        // Enable in-process `pg_stat_statements` collection once the extension is loaded.
        if let BoundStatement::Ext(ext) = &statement {
            if matches!(
                ext.as_ref(),
                pgarbor_catalog::ddl::ext_spec::ExtDdl::CreateExtension { name, .. }
                    if name == "pg_stat_statements"
            ) {
                crate::pg_stat_statements::global().set_enabled(true);
            }
        }

        match exec_result {
            ExecResult::Empty => Ok(StatementResult::Empty),
            ExecResult::Command { tag } => Ok(StatementResult::Command { tag }),
            ExecResult::Rows { desc, rows, tag } => {
                let columns = self.column_infos(&env, &desc)?;
                if for_cursor {
                    self.declaring = Some(crate::portal::DeclaredQuery { columns: desc, source, backward });
                }
                Ok(StatementResult::Rows { columns, rows, tag })
            }
        }
    }

    /// Keep the rows of the SELECTs that rules added to the statement that just ran.
    pub(crate) fn set_rule_results(
        &mut self,
        env: &pgarbor_catalog::CatalogEnv,
        rows: Option<Vec<pgarbor_exec::rewritten::RuleRows>>,
    ) -> Result<()> {
        let Some(rows) = rows else { return Ok(()) };
        let results = rows
            .into_iter()
            .map(|r| Ok(StatementResult::Rows { columns: self.column_infos(env, &r.desc)?, rows: r.rows, tag: String::new() }))
            .collect::<Result<_>>()?;
        self.rule_results = Some(results);
        Ok(())
    }

    /// VACUUM / ANALYZE that is not part of a transaction block: with several relations, the
    /// listing transaction is committed and each relation gets its own, so one relation's locks
    /// are released before the next is waited for. An error keeps the work already committed.
    fn vacuum_in_own_transactions(&mut self, v: &BoundVacuum, notices: &mut Vec<PgError>) -> Result<StatementResult> {
        let command = if v.vacuum { "VACUUM" } else { "ANALYZE" };
        let limits = self.live_txn()?.limits();
        let env = self.refresh_env()?;
        let (work, side) = self.with_exec(command, &env, Vec::new(), Vec::new(), |cx| vacuum_work_list(cx, v))?;
        notices.extend(side.notices);
        let own_transactions = work.len() > 1;
        if own_transactions {
            self.end_transaction(true)?;
        }
        for item in &work {
            let mut attempt = 0;
            let queued = self.pending_notices.len();
            loop {
                attempt += 1;
                if own_transactions || attempt > 1 {
                    self.ensure_txn()?;
                    let txn = self.live_txn()?;
                    txn.set_limits(limits);
                    txn.begin_statement()?;
                }
                let env = self.refresh_env()?;
                match self.with_exec(command, &env, Vec::new(), Vec::new(), |cx| vacuum_relation(cx, v, item)) {
                    Ok(((), side)) => {
                        notices.extend(side.notices);
                        break;
                    }
                    // Only this relation is redone: the ones before it are committed. The name is not looked up again
                    // either: a relation dropped while its lock was waited for is skipped with a warning.
                    Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) && self.read_committed() => {
                        // The attempt that finishes reports them again.
                        self.pending_notices.truncate(queued);
                        self.end_transaction(false)?;
                    }
                    Err(e) => return Err(e),
                }
            }
            if own_transactions {
                self.end_transaction(true)?;
            }
        }
        // The caller ends the statement's transaction as it does for any other.
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        loop {
            attempt += 1;
            self.ensure_txn()?;
            if own_transactions || attempt > 1 {
                let txn = self.live_txn()?;
                txn.set_limits(limits);
                txn.begin_statement()?;
            }
            let env = self.refresh_env()?;
            match self.with_exec(command, &env, Vec::new(), Vec::new(), |cx| finish_vacuum(cx, v)) {
                Ok(((), side)) => {
                    notices.extend(side.notices);
                    break;
                }
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) && self.read_committed() => {
                    self.pending_notices.truncate(queued);
                    self.end_transaction(false)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(StatementResult::Command { tag: command.to_string() })
    }

    /// Plan `statement` when it reads data (module docs, step 5): plannable statements, and the query
    /// of `COPY (query) TO`. `None` for everything the executor runs without a plan.
    pub(crate) fn plan_statement(&mut self, statement: &BoundStatement, types: &[TypeId], values: &[Datum]) -> Result<Option<Plan>> {
        let copy_query: Option<&BoundStatement> = match statement {
            BoundStatement::Copy(copy) => match &copy.target {
                CopyTarget::Query(q) => Some(q),
                CopyTarget::Table { .. } => None,
            },
            _ => None,
        };
        let to_plan: &BoundStatement = match copy_query {
            Some(q) => q,
            None if statement.starts_query() => statement,
            None => return Ok(None),
        };
        let env = self
            .env
            .as_ref()
            .ok_or_else(|| PgError::internal("statement planned without a catalog environment"))?;
        let param_values = if values.is_empty() { None } else { Some(values.to_vec()) };
        let ctx = self.plan_context(env, types.to_vec(), param_values, false)?;
        let plan = pgarbor_plan::plan(to_plan, &ctx)?;
        let notices = ctx.notices.take();
        drop(ctx);
        self.pending_notices.extend(notices);
        Ok(Some(plan))
    }

    /// `CREATE TABLE AS EXECUTE`: give `ctas` the query and columns of its prepared statement and return
    /// the argument values and parameter types that query runs with. `None` for a plain query.
    pub(crate) fn resolve_ctas_execute(
        &mut self,
        ctas: &mut BoundCreateTableAs,
        raw: &RawStatement,
    ) -> Result<Option<(Vec<Datum>, Vec<TypeId>)>> {
        let Some(execute) = ctas.execute.take() else { return Ok(None) };
        let (exe, aliases) = *execute;
        let (inner, values, types, _) = self.explain_execute_parts(&exe, raw)?;
        let BoundStatement::Query(query) = inner else {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "prepared statement is not a SELECT"));
        };
        ctas.table.columns = {
            let env = self
                .env
                .as_ref()
                .ok_or_else(|| PgError::internal("CREATE TABLE AS EXECUTE without a catalog environment"))?;
            let ctx = self.bind_context(env, Vec::new())?;
            pgarbor_sql::binder::ddl_table::ctas_columns_in(&ctx, &query, &aliases)?
        };
        ctas.query = query;
        ctas.from_execute = true;
        Ok(Some((values, types)))
    }

    /// For `EXPLAIN EXECUTE name (args)`: the prepared statement's bound inner statement, the evaluated
    /// argument values and the parameter types (module docs, step 5).
    fn explain_execute_parts(
        &mut self,
        exe: &BoundExecute,
        raw: &RawStatement,
    ) -> Result<(BoundStatement, Vec<Datum>, Vec<TypeId>, Option<Rc<PlannedSizes>>)> {
        let prepared = self.ensure_current(&exe.name)?;
        let inner = prepared.bound.clone().ok_or_else(|| {
            PgError::internal(format!("prepared statement \"{}\" has no statement to explain", exe.name))
        })?;
        let coerced = {
            let env = self
                .env
                .as_ref()
                .ok_or_else(|| PgError::internal("EXPLAIN EXECUTE without a catalog environment"))?;
            let ctx = self.bind_context(env, Vec::new())?;
            pgarbor_sql::binder::utility::coerce_execute_args(
                &ctx,
                &raw.source,
                &exe.name,
                exe.args.clone(),
                &prepared.param_types,
            )?
        };
        let env = self
            .env
            .clone()
            .ok_or_else(|| PgError::internal("EXPLAIN EXECUTE without a catalog environment"))?;
        let (values, _side) = self.with_exec("EXECUTE", &env, Vec::new(), Vec::new(), |cx| {
            let mut out = Vec::with_capacity(coerced.len());
            for arg in &coerced {
                out.push(eval_standalone(cx, arg, &[])?);
            }
            Ok(out)
        })?;
        let generic = self.plan_to_explain(&prepared)?;
        Ok((inner, values, prepared.param_types, generic))
    }

    /// The live core transaction (present whenever a statement runs; `ensure_txn` made it).
    pub(crate) fn live_txn(&mut self) -> Result<&mut Txn> {
        self.txn.as_mut().ok_or_else(|| PgError::internal("statement started without a transaction"))
    }

    /// True when the live transaction is READ COMMITTED or READ UNCOMMITTED (fresh snapshot per statement,
    /// eligible for the catalog retry loop).
    pub(crate) fn read_committed(&self) -> bool {
        matches!(
            self.txn.as_ref().map(|t| t.isolation()),
            Some(IsolationLevel::ReadCommitted | IsolationLevel::ReadUncommitted)
        )
    }
}

/// Statements that need a statement snapshot before binding (module docs, step 3). Transaction control,
/// SET/RESET/SHOW (incl. SET ROLE, SET TRANSACTION), LISTEN/UNLISTEN/NOTIFY, LOCK TABLE and CHECKPOINT
/// ([`statement_reads_in_passing`]) take none, so `SET TRANSACTION ISOLATION LEVEL` stays legal after them
/// (PG `PlannedStmtRequiresSnapshot`). Everything else (data, catalog, PREPARE which binds its inner
/// statement, EXECUTE, DEALLOCATE, DISCARD, ...) takes one. Statements that do not classify as handled take
/// one too, so their binder error is raised against a fresh catalog.
pub(crate) fn statement_needs_snapshot(raw: &RawStatement) -> bool {
    // `TransactionModes` is BEGIN / START TRANSACTION / SET TRANSACTION parsed by the extra parser:
    // transaction control, which must not take a snapshot (SET TRANSACTION checks FirstSnapshotSet).
    if matches!(raw.as_extra(), Some(ExtraStatement::TransactionModes { .. } | ExtraStatement::Checkpoint)) {
        return false;
    }
    !matches!(
        classify_parsed(&raw.parsed),
        StmtClass::Handled(
            StmtFamily::Transaction
                | StmtFamily::Set
                | StmtFamily::Show
                | StmtFamily::Notify
                | StmtFamily::Lock
        )
    )
}

/// LOCK TABLE looks its tables up in the current catalog without taking the transaction's snapshot, and
/// CHECKPOINT the role's rights.
pub(crate) fn statement_reads_in_passing(raw: &RawStatement) -> bool {
    if matches!(raw.as_extra(), Some(ExtraStatement::Checkpoint)) {
        return true;
    }
    matches!(classify_parsed(&raw.parsed), StmtClass::Handled(StmtFamily::Lock))
}

/// Command name of a bound statement for 25006 messages (`cannot execute {name} in a read-only
/// transaction`). Session-level statements never reach the executor and fall back to `statement`.
fn command_name(stmt: &BoundStatement) -> &'static str {
    use BoundStatement as S;
    match stmt {
        S::Query(_) => "SELECT",
        S::Insert(_) => "INSERT",
        S::Update(_) => "UPDATE",
        S::Delete(_) => "DELETE",
        S::Merge(_) => "MERGE",
        S::CreateTableAs(c) if c.select_into => "SELECT INTO",
        S::CreateTableAs(_) => "CREATE TABLE AS",
        S::Truncate(_) => "TRUNCATE",
        S::CreateSchema { .. } => "CREATE SCHEMA",
        S::CreateTable(t) if t.kind == pgarbor_catalog::model::RelKind::ForeignTable => "CREATE FOREIGN TABLE",
        S::CreateTable(_) => "CREATE TABLE",
        S::CreateIndex(_) => "CREATE INDEX",
        S::CreateView(_) => "CREATE VIEW",
        S::CreateSequence(_) => "CREATE SEQUENCE",
        S::CreateEnum(_) | S::CreateComposite(_) => "CREATE TYPE",
        S::CreateDomain(_) => "CREATE DOMAIN",
        S::Trigger(t) => t.tag(),
        S::CreateFunction(_) => "CREATE FUNCTION",
        S::CreateRole(_) => "CREATE ROLE",
        S::CreateDatabase(_) => "CREATE DATABASE",
        S::AlterTable(_) => "ALTER TABLE",
        S::Alter(action) => action.tag(),
        S::Drop(d) => drop_command(d.kind),
        S::DropDatabase { .. } => "DROP DATABASE",
        S::CreateTablespace(_) => "CREATE TABLESPACE",
        S::DropTablespace { .. } => "DROP TABLESPACE",
        S::Comment { .. } => "COMMENT",
        S::Ext(e) => e.tag(),
        S::Grant { revoke: true, .. } | S::RevokeRole { .. } => "REVOKE",
        S::Grant { .. } | S::GrantRole(_) => "GRANT",
        S::AlterDefaultPrivileges(_) => "ALTER DEFAULT PRIVILEGES",
        S::ParameterGrant(g) if g.revoke => "REVOKE",
        S::ParameterGrant(_) => "GRANT",
        S::ReassignOwned { .. } => "REASSIGN OWNED",
        S::DropOwned { .. } => "DROP OWNED",
        S::RefreshMatView { .. } => "REFRESH MATERIALIZED VIEW",
        S::Maintenance { kind, .. } => maintenance_command(kind),
        S::Copy(_) => "COPY",
        S::Lock(_) => "LOCK TABLE",
        S::SetConstraints(_) => "SET CONSTRAINTS",
        S::Do(_) => "DO",
        S::Call(_) => "CALL",
        S::Explain(_) => "EXPLAIN",
        _ => "statement",
    }
}

fn drop_command(kind: DropKind) -> &'static str {
    match kind {
        DropKind::Table => "DROP TABLE",
        DropKind::View => "DROP VIEW",
        DropKind::MaterializedView => "DROP MATERIALIZED VIEW",
        DropKind::Index => "DROP INDEX",
        DropKind::Sequence => "DROP SEQUENCE",
        DropKind::ForeignTable => "DROP FOREIGN TABLE",
        DropKind::Type => "DROP TYPE",
        DropKind::Domain => "DROP DOMAIN",
        DropKind::Schema => "DROP SCHEMA",
        DropKind::Function => "DROP FUNCTION",
        DropKind::Procedure => "DROP PROCEDURE",
        DropKind::Routine => "DROP ROUTINE",
        DropKind::Aggregate => "DROP AGGREGATE",
        DropKind::Role => "DROP ROLE",
    }
}

fn maintenance_command(kind: &MaintenanceKind) -> &'static str {
    match kind {
        MaintenanceKind::Reindex | MaintenanceKind::ReindexConcurrently { .. } | MaintenanceKind::ReindexMultiple(_) | MaintenanceKind::ReindexEmptySchema { .. } | MaintenanceKind::ReindexNotOwner { .. } => "REINDEX",
        MaintenanceKind::Cluster { .. } => "CLUSTER",
        MaintenanceKind::Checkpoint => "CHECKPOINT",
    }
}

pub(crate) fn catalog_lock_keys() -> [&'static [u8]; 2] {
    static KEYS: std::sync::OnceLock<(Vec<u8>, Vec<u8>)> = std::sync::OnceLock::new();
    let (local, shared) = KEYS.get_or_init(|| {
        (pgarbor_catalog::ddl_lock_key(), pgarbor_catalog::shared_ddl_lock_key())
    });
    [local.as_slice(), shared.as_slice()]
}

fn is_single_target_rt(range_table: &[RangeEntry], target_oid: pgarbor_common::Oid) -> bool {
    matches!(
        range_table,
        [RangeEntry { kind: RangeKind::Relation { oid, sample: None, .. }, .. }] if *oid == target_oid
    )
}

/// Returns `true` when `expr` cannot produce any `ObjClass::Relation` dependency or lookup error
/// in `pgarbor_sql::deparse::query::statement_dependencies` on a single-target range table.
fn expr_has_no_relation_deps(expr: &BoundExpr) -> bool {
    let mut ok = true;
    expr.walk(&mut |node| {
        if !ok {
            return false;
        }
        match &node.kind {
            ExprKind::SubLink(_)
            | ExprKind::SubPlan(_)
            | ExprKind::FieldSelect(_)
            | ExprKind::Const(Datum::Oid(_))
            | ExprKind::Xml(_) => {
                ok = false;
                false
            }
            ExprKind::Column(c) if c.attnum >= 1 && (c.levels_up != 0 || c.rt_index != 1) => {
                ok = false;
                false
            }
            _ => true,
        }
    });
    ok
}

/// Fast path for `lock_prepared`: returns `Some(target_oid)` when a bound DML statement can only
/// lock its single target relation with `RowExclusive` (matching `statement_dependencies` with
/// zero `CatalogEnv` clone, zero AST dep collector allocations, and zero `Vec` allocation).
fn simple_dml_lock_oid(bound: &BoundStatement) -> Option<pgarbor_common::Oid> {
    match bound {
        BoundStatement::Update(u)
            if u.ctes.is_empty()
                && u.from.is_empty()
                && is_single_target_rt(&u.range_table, u.target.oid)
                && u.assignments.iter().all(|a| expr_has_no_relation_deps(&a.value))
                && u.where_.as_ref().is_none_or(expr_has_no_relation_deps)
                && u.returning.iter().all(|t| expr_has_no_relation_deps(&t.expr)) =>
        {
            Some(u.target.oid)
        }
        BoundStatement::Delete(d)
            if d.ctes.is_empty()
                && d.using.is_empty()
                && is_single_target_rt(&d.range_table, d.target.oid)
                && d.where_.as_ref().is_none_or(expr_has_no_relation_deps)
                && d.returning.iter().all(|t| expr_has_no_relation_deps(&t.expr)) =>
        {
            Some(d.target.oid)
        }
        BoundStatement::Insert(i)
            if i.ctes.is_empty()
                && i.on_conflict.is_none()
                && is_single_target_rt(&i.range_table, i.target.oid)
                && match &i.source {
                    InsertSource::DefaultValues => true,
                    InsertSource::Values(rows) => {
                        rows.iter().flatten().all(expr_has_no_relation_deps)
                    }
                    InsertSource::Query(_) => false,
                }
                && i.returning.iter().all(|t| expr_has_no_relation_deps(&t.expr)) =>
        {
            Some(i.target.oid)
        }
        _ => None,
    }
}

/// Wall-clock milliseconds since the unix epoch for `pg_stat_activity` (0 if the clock is before 1970).
fn now_unix_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Lightweight wasm32-clean sampling decision for `auto_explain.sample_rate`.
fn should_sample_auto_explain(rate: f64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    if rate <= 0.0 {
        return false;
    }
    if rate >= 1.0 {
        return true;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let mut x = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x = x ^ (x >> 31);
    let frac = (x as f64) / ((u64::MAX as f64) + 1.0);
    frac < rate
}

fn json_escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_auto_explain_notice(
    cfg: crate::guc::AutoExplainConfig,
    query_text: &str,
    plan: &Plan,
    planning_ms: f64,
    elapsed_ms: f64,
    actuals: Option<Vec<pgarbor_plan::explain_fmt::NodeActual>>,
    query_id: Option<i64>,
) -> Option<PgError> {
    use pgarbor_plan::explain_fmt::{render_analyze, ActualStats, ExplainSession, PlanningUsage, TriggerReport};
    use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

    let format = match cfg.log_format {
        "xml" => ExplainFormat::Xml,
        "json" => ExplainFormat::Json,
        "yaml" => ExplainFormat::Yaml,
        _ => ExplainFormat::Text,
    };
    let use_analyze = cfg.log_analyze && actuals.is_some();
    let opts = ExplainOptions {
        analyze: use_analyze,
        verbose: cfg.log_verbose,
        costs: true,
        buffers: cfg.log_buffers,
        timing: use_analyze,
        summary: use_analyze,
        format,
        ..ExplainOptions::default()
    };
    let explain_session = ExplainSession {
        query_id: if cfg.log_verbose { query_id } else { None },
        planning: PlanningUsage { ms: planning_ms, ..PlanningUsage::default() },
        ..ExplainSession::default()
    };
    let lines = match actuals {
        Some(nodes) if use_analyze => {
            let actual = ActualStats {
                nodes,
                triggers: TriggerReport::default(),
                execution_ms: elapsed_ms,
                serialization: None,
            };
            render_analyze(plan, &opts, &explain_session, &actual).ok()?
        }
        _ => pgarbor_plan::explain_plan(plan, &opts, &explain_session).ok()?,
    };
    let body = match format {
        ExplainFormat::Json => {
            let joined = lines.join("\n");
            let trimmed = joined.trim();
            let inner = trimmed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .map(str::trim)
                .unwrap_or(trimmed);
            let qjson = json_escape_string(query_text);
            if let Some(rest) = inner.strip_prefix('{') {
                format!("{{\n  \"Query Text\": {qjson},{rest}")
            } else {
                inner.to_string()
            }
        }
        ExplainFormat::Xml => lines.join("\n"),
        ExplainFormat::Text | ExplainFormat::Yaml => {
            format!("Query Text: {query_text}\n{}", lines.join("\n"))
        }
    };
    let message = format!("duration: {elapsed_ms:.3} ms  plan:\n{body}");
    Some(PgError::new(SqlState::SUCCESSFUL_COMPLETION, message).with_severity(cfg.log_level))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::SqlState;

    #[test]
    fn views_read_inside_functions_stay_locked() -> Result<()> {
        use pgarbor_types::Datum;

        let db = crate::database::Database::in_memory()?;
        let mut session = db.session("main", crate::types::SessionOptions::default())?;
        session.simple_query(
            "CREATE TABLE t(a int);
             CREATE VIEW v_static AS SELECT a FROM t;
             CREATE VIEW v_expr AS SELECT a FROM t;
             CREATE VIEW v_loop AS SELECT a FROM t;
             CREATE VIEW v_inner AS SELECT a FROM t;
             CREATE VIEW v_dynamic AS SELECT a FROM v_inner;
             CREATE VIEW v_sql AS SELECT a FROM t;
             CREATE VIEW v_text AS SELECT a::text::tsvector FROM t;
             CREATE FUNCTION read_plpgsql() RETURNS void LANGUAGE plpgsql AS $$
             DECLARE n bigint; r record;
             BEGIN
                 PERFORM * FROM v_static;
                 n := (SELECT count(*) FROM v_expr);
                 FOR r IN SELECT * FROM v_loop LOOP END LOOP;
                 EXECUTE 'SELECT * FROM v_dynamic';
             END $$;
             CREATE FUNCTION read_sql() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM v_sql';",
        )?;
        session.simple_query("BEGIN")?;
        session.simple_query("SELECT read_plpgsql(), read_sql()")?;
        session.simple_query("SELECT * FROM ts_stat('SELECT * FROM v_text')")?;
        let locked = session.query(
            "SELECT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
             WHERE c.relkind = 'v' AND c.relname LIKE 'v\\_%' AND l.mode = 'AccessShareLock' ORDER BY 1",
            &[],
        )?;
        let expected = ["v_dynamic", "v_expr", "v_inner", "v_loop", "v_sql", "v_static", "v_text"];
        assert_eq!(locked.rows(), expected.map(|v| vec![Datum::Text(v.into())]));
        session.simple_query("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn view_locks_reject_stale_binding_even_without_waiting() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut reader = db.session("main", crate::types::SessionOptions::default())?;
        let mut writer = db.session("main", crate::types::SessionOptions::default())?;
        writer.simple_query("CREATE VIEW v AS SELECT 1")?;

        // Model the interleaving between binding and acquiring the view lock.
        reader.ensure_txn()?;
        reader.live_txn()?.begin_statement()?;
        reader.refresh_env()?;
        let statement = pgarbor_sql::parse_one("SELECT * FROM v")?;
        let bound = reader.bind_statement(&statement, &[])?;
        assert!(!bound.views.is_empty());
        writer.simple_query("DROP VIEW v")?;
        let error = reader.lock_views(&bound.views).expect_err("stale catalog");
        assert!(is_catalog_retry(&error));
        reader.simple_query("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn catalog_aggregate_overloads_and_transactional_drop() -> Result<()> {
        use pgarbor_types::Datum;

        let db = crate::database::Database::in_memory()?;
        let mut session = db.session("main", crate::types::SessionOptions::default())?;
        session.simple_query(
            "CREATE FUNCTION my_add(bigint, integer) RETURNS bigint LANGUAGE sql IMMUTABLE
                AS 'SELECT coalesce($1, 0) + $2';
             CREATE AGGREGATE myavg(integer) (SFUNC = my_add, STYPE = bigint, INITCOND = '0');
             CREATE AGGREGATE myavg(bigint) (SFUNC = int8pl, STYPE = bigint, INITCOND = '10')",
        )?;
        let integers = "SELECT myavg(x) FROM (VALUES (1), (2), (3)) AS v(x)";
        assert_eq!(session.query(integers, &[])?.rows(), &[vec![Datum::Int8(6)]]);
        session.simple_query("BEGIN; DROP AGGREGATE myavg(integer)")?;
        assert_eq!(session.query(integers, &[])?.rows(), &[vec![Datum::Int8(16)]]);
        session.simple_query("ROLLBACK")?;
        assert_eq!(session.query(integers, &[])?.rows(), &[vec![Datum::Int8(6)]]);
        session.simple_query("DROP AGGREGATE myavg(bigint)")?;
        session.simple_query("BEGIN; DROP AGGREGATE myavg(integer); COMMIT")?;
        assert_eq!(session.query(integers, &[]).unwrap_err().sqlstate, SqlState::UNDEFINED_FUNCTION);
        Ok(())
    }

    #[test]
    fn catalog_aggregate_transition_and_final_null_semantics() -> Result<()> {
        use pgarbor_types::Datum;

        let db = crate::database::Database::in_memory()?;
        let mut session = db.session("main", crate::types::SessionOptions::default())?;
        session.simple_query(
            "CREATE FUNCTION resetting_step(bigint, bigint) RETURNS bigint LANGUAGE sql IMMUTABLE STRICT
                AS 'SELECT CASE WHEN $2 = 2 THEN NULL ELSE $1 + $2 END';
             CREATE FUNCTION finish_total(bigint, bigint) RETURNS bigint LANGUAGE sql IMMUTABLE
                AS 'SELECT coalesce($1, -1) + coalesce($2, 0)';
             CREATE AGGREGATE resetting_total(bigint)
                (SFUNC = resetting_step, STYPE = bigint, FINALFUNC = finish_total, FINALFUNC_EXTRA);
             CREATE FUNCTION count_input(bigint, bigint) RETURNS bigint LANGUAGE sql IMMUTABLE
                AS 'SELECT coalesce($1, 0) + coalesce($2, 10)';
             CREATE AGGREGATE count_nulls(bigint) (SFUNC = count_input, STYPE = bigint)",
        )?;
        let result = session.query(
            "SELECT resetting_total(x ORDER BY ord), count_nulls(x),
                    resetting_total(x) FILTER (WHERE false)
               FROM (VALUES (1, NULL::bigint), (2, 7), (3, 2), (4, 9)) AS v(ord, x)",
            &[],
        )?;
        assert_eq!(result.rows(), &[vec![Datum::Int8(-1), Datum::Int8(28), Datum::Int8(-1)]]);
        let result = session.query(
            "SELECT resetting_total(x), count_nulls(x) FROM (VALUES (NULL::bigint), (7)) AS v(x)",
            &[],
        )?;
        assert_eq!(result.rows(), &[vec![Datum::Int8(7), Datum::Int8(17)]]);
        let empty = session.query(
            "SELECT resetting_total(x), count_nulls(x)
               FROM (VALUES (7::bigint)) AS v(x) WHERE false",
            &[],
        )?;
        assert_eq!(empty.rows(), &[vec![Datum::Int8(-1), Datum::Null]]);
        let window = session.query("SELECT resetting_total(x) OVER () FROM (VALUES (7::bigint)) AS v(x)", &[])?;
        assert_eq!(window.rows(), &[vec![Datum::Int8(7)]]);
        Ok(())
    }

    #[test]
    fn command_names_for_read_only_errors() {
        assert_eq!(command_name(&BoundStatement::Empty), "statement");
        assert_eq!(
            command_name(&BoundStatement::DropDatabase { name: "d".into(), if_exists: false, force: false }),
            "DROP DATABASE"
        );
        assert_eq!(drop_command(DropKind::Routine), "DROP ROUTINE");
        assert_eq!(maintenance_command(&MaintenanceKind::Checkpoint), "CHECKPOINT");
    }

    #[test]
    fn unix_clock_is_after_2020() {
        assert!(now_unix_ms() > 1_577_836_800_000);
    }

    #[test]
    fn snapshot_classification() {
        let session_sql = [
            "BEGIN",
            "COMMIT",
            "ROLLBACK TO SAVEPOINT s",
            "SET search_path = public",
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "SHOW server_version",
            "LISTEN ch",
            "NOTIFY ch, 'x'",
            "LOCK TABLE t",
            "CHECKPOINT",
        ];
        for sql in session_sql {
            let raw = pgarbor_sql::parse_one(sql).expect("fixture parses");
            assert!(!statement_needs_snapshot(&raw), "{sql} must not take a snapshot");
        }
        for sql in ["SELECT 1", "INSERT INTO t VALUES (1)", "CREATE TABLE t(id int)", "PREPARE p AS SELECT 1", "EXECUTE p", "DEALLOCATE p", "DISCARD ALL"] {
            let raw = pgarbor_sql::parse_one(sql).expect("fixture parses");
            assert!(statement_needs_snapshot(&raw), "{sql} must take a snapshot");
        }
    }

    #[test]
    fn create_insert_select_tags_and_rows() {
        let db = crate::database::Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
        let outs = s
            .simple_query("CREATE TABLE t(id int primary key); INSERT INTO t VALUES (1); SELECT * FROM t")
            .expect("statements succeed");
        let tags: Vec<&str> = outs.iter().map(|o| o.result.tag()).collect();
        assert_eq!(tags, vec!["CREATE TABLE", "INSERT 0 1", "SELECT 1"]);
        assert_eq!(outs[2].result.rows().len(), 1);
    }

    #[test]
    fn simple_dml_lock_oid_matches_single_table_dml_and_rejects_extra_deps() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut s = db.session("main", crate::types::SessionOptions::default())?;
        s.simple_query(
            "CREATE TABLE lpa (id int PRIMARY KEY, b int NOT NULL);
             CREATE TABLE lpb (id int PRIMARY KEY, b int NOT NULL);
             CREATE VIEW lpv AS SELECT id, b FROM lpa;",
        )?;
        let bind_sql = |s: &mut Session, sql: &str, declared: &[TypeId]| -> Result<BoundStatement> {
            s.ensure_txn()?;
            s.live_txn()?.begin_statement()?;
            s.refresh_env()?;
            let raw = pgarbor_sql::parse_one(sql)?;
            let out = s.bind_statement(&raw, declared)?.statement;
            s.end_transaction(true)?;
            Ok(out)
        };
        for sql in [
            "UPDATE lpa SET b = b + 1 WHERE id = $1",
            "INSERT INTO lpa VALUES ($1, 10)",
            "DELETE FROM lpa WHERE id = $1",
        ] {
            let bound = bind_sql(&mut s, sql, &[TypeId::INT4])?;
            assert!(simple_dml_lock_oid(&bound).is_some(), "expected fast path for: {sql}");
        }
        for sql in [
            "UPDATE lpa SET b = lpb.b FROM lpb WHERE lpa.id = lpb.id",
            "UPDATE lpa SET b = (SELECT b FROM lpb WHERE lpb.id = lpa.id) WHERE id = 1",
            "INSERT INTO lpa SELECT id, b FROM lpb",
            "WITH x AS (SELECT 1 AS k) DELETE FROM lpa WHERE id IN (SELECT k FROM x)",
            "SELECT * FROM lpa",
            "UPDATE lpa SET b = 'lpb'::regclass::oid::int WHERE id = 1",
            "INSERT INTO lpa VALUES (1, 2) ON CONFLICT (id) DO NOTHING",
        ] {
            let bound = bind_sql(&mut s, sql, &[])?;
            assert_eq!(simple_dml_lock_oid(&bound), None, "expected fallback for: {sql}");
        }
        Ok(())
    }

    #[test]
    fn lock_prepared_fast_path_locks_target_and_rejects_stale_catalog() -> Result<()> {
        use pgarbor_types::Datum;
        let db = crate::database::Database::in_memory()?;
        let mut reader = db.session("main", crate::types::SessionOptions::default())?;
        let mut writer = db.session("main", crate::types::SessionOptions::default())?;
        writer.simple_query("CREATE TABLE lpt (id int PRIMARY KEY, b int NOT NULL)")?;

        reader.ensure_txn()?;
        reader.live_txn()?.begin_statement()?;
        reader.refresh_env()?;
        let raw = pgarbor_sql::parse_one("UPDATE lpt SET b = b + 1 WHERE id = $1")?;
        let bound = reader.bind_statement(&raw, &[TypeId::INT4])?.statement;
        let oid = simple_dml_lock_oid(&bound).expect("fast path oid");
        reader.lock_prepared(&bound)?;
        let locked = reader.query(
            "SELECT l.relation::bigint, l.mode::text FROM pg_locks l
             WHERE l.relation = $1 AND l.mode = 'RowExclusiveLock'",
            &[Datum::Oid(oid)],
        )?;
        assert_eq!(locked.rows().len(), 1);
        reader.end_transaction(true)?;

        // Stale catalog between bind and lock_prepared must still trigger catalog_retry.
        reader.ensure_txn()?;
        reader.live_txn()?.begin_statement()?;
        reader.refresh_env()?;
        let bound = reader.bind_statement(&raw, &[TypeId::INT4])?.statement;
        writer.simple_query("ALTER TABLE lpt ADD COLUMN extra int DEFAULT 0")?;
        let err = reader.lock_prepared(&bound).expect_err("stale catalog");
        assert!(is_catalog_retry(&err));
        reader.end_transaction(false)?;
        Ok(())
    }
}
