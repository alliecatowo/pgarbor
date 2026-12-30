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
//!
//! Statement text for `pg_stat_activity.query`: the WHOLE submitted string (`raw.source.text()`).
use std::sync::Arc;
use pgarbor_common::time::Instant;

use pgarbor_common::{PgError, Result};
use pgarbor_core::attempt::Basis;
use pgarbor_core::types::{IsolationLevel, TxnState, WaitLimits};
use pgarbor_core::locks::LockMode;
use pgarbor_core::{AcquireResult, BackendState, Txn, WaitPolicy};
use pgarbor_catalog::model::ObjClass;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_sql::extra_stmt::ExtraStatement;
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::text::encoding::UTF8;
use pgarbor_types::{Datum, TypeId};

use crate::guc_derive;
use crate::session::Session;
use crate::txn_block::BlockState;
use crate::types::StatementOutput;

#[path = "run_stmt_attempt.rs"]
mod run_stmt_attempt;
#[path = "run_stmt_helpers.rs"]
mod run_stmt_helpers;
#[cfg(test)]
#[path = "run_stmt_tests.rs"]
mod tests;

pub(crate) use run_stmt_helpers::{
    catalog_lock_keys, statement_needs_snapshot, statement_reads_in_passing,
};
use run_stmt_helpers::{now_unix_ms, now_unix_us, simple_dml_lock_oid};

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
        let stmt_log = self.stmt_log_config();
        let activity_text = crate::stmt_log::truncate_utf8_bytes(text, stmt_log.track_activity_query_size);
        shared.update_activity(|a| {
            a.query_id = query_id;
            a.state = BackendState::Active;
            if (update_query || a.query_start_us != Some(started))
                && a.query != activity_text {
                    a.query.clear();
                    a.query.push_str(activity_text);
                }
            a.query_start_us = Some(started);
            a.state_change_ms = started / 1000;
        });

        let pgss = crate::pg_stat_statements::global();
        let txn_sampled = self.txn_sampled.get();
        let logged_stmt = stmt_log.log_before(&self.db, raw, text);
        let pgss_t0 = ((pgss.is_enabled() && !text.is_empty()) || stmt_log.needs_timer() || txn_sampled).then(Instant::now);
        let outcome = self.run_statement_inner(raw, params, identified);
        if let Some(t0) = pgss_t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if let Ok(out) = &outcome {
                if pgss.is_enabled() && !text.is_empty() {
                    let qid = query_id.unwrap_or_else(|| crate::query_id::query_id(text));
                    let rows = out.result.rows().len() as i64;
                    let key = crate::pg_stat_statements::PgssKey {
                        userid: self.user_oid,
                        dbid: self.database_oid,
                        queryid: qid,
                        toplevel: true,
                    };
                    pgss.record_exec(key, text, elapsed_ms, rows);
                }
                let event = crate::stmt_log::StmtLogEvent {
                    elapsed_ms,
                    sql: text,
                    already_logged: logged_stmt,
                    txn_sampled,
                    params_detail: None,
                };
                stmt_log.log_after(&self.db, event, &self.log_rng);
            }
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
        if self.txn.as_ref().is_none_or(|t| !t.has_snapshot()) || self.env.is_none() {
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
        self.handle.shared().interrupts.set_log_lock_waits(guc_derive::log_lock_waits(&self.guc)?);
        self.handle.shared().interrupts.set_log_lock_failures(self.guc.show("log_lock_failures").ok().and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false));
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
