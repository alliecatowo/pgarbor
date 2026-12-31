//! The simple Query protocol (lease API-07, north-star). PG: `tcop/postgres.c` `exec_simple_query`.
//!
//! ## `simple_query_raw(sql) -> SimpleQueryOutput` (never returns `Err`: errors are in the output)
//! 1. Update `pg_stat_activity` (`state = active`, `query = sql`).
//! 2. **Parse the whole string first** (`pgarbor_sql::parse`). A syntax error (42601 with position) or
//!    unsupported-syntax error (0A000) fails the WHOLE string before ANY statement runs; the transaction
//!    consequence of that error follows the usual rule (`abort_after_error`: an explicit block becomes
//!    `Failed`). Oracle: `create table t(a int); begin; insert ...; select 1/0; commit;` leaves nothing.
//! 3. Zero statements -> one `StatementResult::Empty` (EmptyQueryResponse).
//! 4. `use_implicit_block = statements.len() > 1`. For each statement `i`:
//!    - a. if `block == Failed` and the statement is not COMMIT/ROLLBACK/ROLLBACK TO the error is 25P02
//!      (decided in `run_statement`; transaction statements are recognized after binding with the cached
//!      env);
//!    - b. `ensure_txn()` (Idle -> Started);
//!    - c. if `use_implicit_block`: `begin_implicit_block()` (done on EVERY iteration: a COMMIT in the middle
//!      ends the block and the next statement starts a new implicit one - oracle: `create table a1(x int);
//!      commit; create table a2(x int); select 1/0;` keeps `a1`, discards `a2`);
//!    - d. `run_statement(raw, &ParamValues::default())`;
//!    - e. last statement: `end_implicit_block()` then `finish_command()` (commit if `Started`). The commit happens
//!      BEFORE the last statement's output is returned, so commit-time errors replace its CommandComplete;
//!      not last: if the statement was a transaction-control statement `finish_command()` (commits an
//!      autocommit transaction, e.g. after COMMIT), else nothing (the implicit transaction continues).
//!    - f. on error: record it with the statement's already queued notices, call `abort_after_error(&err)`,
//!      stop executing (the remaining statements are skipped), return.
//! 5. Return all outputs and `status = txn_status()`.
//!
//! Results of statements before the failing one ARE returned (their effects stay inside the implicit
//! transaction, which is rolled back as a whole on error: with no `BEGIN` the earlier statements' rows are
//! still reported but their changes are not durable - same as PG).
//!
//! ## Convenience
//! `simple_query(sql)` = `simple_query_raw(sql).into_result()`. `query(sql, params)` runs ONE statement
//! with typed parameters through the extended path (`prepare` + `execute_prepared` on the unnamed
//! statement) and returns its `StatementResult`.
use pgarbor_common::{stack, Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::BackendState;
use pgarbor_sql::classify::{classify_parsed, StmtClass, StmtFamily};
use pgarbor_sql::parser::cursor::{parse_simple_client, SimpleStatement};
use pgarbor_sql::RawStatement;
use pgarbor_types::text::encoding::UTF8;
use pgarbor_types::{oids, Datum, TypeId};

use crate::run_stmt::ParamValues;
use crate::session::Session;
use crate::txn_block::BlockState;
use crate::types::{SimpleQueryOutput, StatementOutput, StatementResult, TxnStatus};

#[path = "simple_query_cache.rs"]
mod simple_query_cache;
#[cfg(test)]
#[path = "simple_query_tests.rs"]
mod tests;

/// A statement of a simple Query string that failed: its error plus the notices it had already raised
/// (they are sent before the ErrorResponse).
struct StepFailure {
    error: PgError,
    notices: Vec<PgError>,
}

/// Wall-clock time in unix microseconds for `pg_stat_activity` (0 if the clock is before 1970).
fn now_unix_us() -> u64 {
    pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Type OID declared for a typed parameter of `query()`: the Datum variant decides, NULL is `unknown`
/// (inferred by the binder). Arrays and records need an explicit cast in the SQL text and are rejected.
fn param_type_oid(value: &Datum) -> Result<Oid> {
    Ok(match value {
        Datum::Null => oids::UNKNOWN,
        Datum::Bool(_) => oids::BOOL,
        Datum::Int2(_) => oids::INT2,
        Datum::Int4(_) => oids::INT4,
        Datum::Int8(_) => oids::INT8,
        Datum::Float4(_) => oids::FLOAT4,
        Datum::Float8(_) => oids::FLOAT8,
        Datum::Numeric(_) => oids::NUMERIC,
        Datum::Text(_) => oids::TEXT,
        Datum::Bytea(_) => oids::BYTEA,
        Datum::Bits(_) => oids::BIT,
        Datum::Uuid(_) => oids::UUID,
        Datum::Date(_) => oids::DATE,
        Datum::Time(_) => oids::TIME,
        Datum::TimeTz(..) => oids::TIMETZ,
        Datum::Timestamp(_) => oids::TIMESTAMP,
        Datum::TimestampTz(_) => oids::TIMESTAMPTZ,
        Datum::Interval(_) => oids::INTERVAL,
        Datum::Json(_) => oids::JSON,
        Datum::Jsonb(_) => oids::JSONB,
        Datum::Oid(_) => oids::OID,
        Datum::Char(_) => oids::CHAR,
        Datum::TsVector(_) => oids::TSVECTOR,
        Datum::TsQuery(_) => oids::TSQUERY,
        Datum::Range(r) => r.type_oid,
        Datum::Multirange(m) => m.type_oid,
        Datum::Geo(geo) => geo.type_oid(),
        Datum::Inet(_) => oids::INET,
        Datum::MacAddr(_) => oids::MACADDR,
        Datum::MacAddr8(_) => oids::MACADDR8,
        Datum::Array(_) | Datum::Record(_) => {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("query() cannot bind a parameter of type {}", value.variant_name()),
            )
            .with_hint("Pass the value as text and add an explicit cast in the SQL."));
        }
    })
}

fn each_result(output: &StatementOutput, check: impl FnMut(&StatementResult) -> Result<()>) -> Result<()> {
    output.earlier.iter().chain([&output.result]).try_for_each(check)
}

/// Put the rows of the SELECTs that rules added before the end of the statement: the last of them
/// carries its command tag, as only one CommandComplete follows (PG `PortalRunMulti`).
fn with_rule_results(mut output: StatementOutput, mut added: Vec<StatementResult>) -> StatementOutput {
    if let (StatementResult::Command { tag }, Some(StatementResult::Rows { columns, rows, .. })) = (&output.result, added.pop()) {
        output.result = StatementResult::Rows { columns, rows, tag: tag.clone() };
        output.earlier = added;
    }
    output
}

impl Session {
    /// Simple Query message (module docs).
    pub fn simple_query_raw(&mut self, sql: &str) -> SimpleQueryOutput {
        self.simple_query_raw_with(sql, |_, _| Ok(()))
    }

    /// Run a result-output check before advancing to the next statement or committing this one.
    /// Output errors become the statement ErrorResponse, matching wire query behavior. The check runs for
    /// each result set (`StatementOutput::earlier`, then `result`).
    pub fn simple_query_raw_with<F>(&mut self, sql: &str, mut check_output: F) -> SimpleQueryOutput
    where F: FnMut(&Session, &StatementResult) -> Result<()> {
        stack::deep(|| {
            let mut statements = Vec::new();
            let mut out = self.run_simple_string(sql, &mut |session, output| each_result(output, |r| check_output(session, r)), &mut |_, output| {
                statements.push(output);
                Ok(())
            });
            out.statements = statements;
            out
        })
    }

    /// Provide each statement's provisional output to a fallible consumer before implicit commit.
    /// A consumer error rolls the statement back. The returned SimpleQueryOutput reports commit or
    /// failure; its `statements` list is empty. To publish completion only after commit, use the
    /// separate check and emit callbacks in [`Session::simple_query_streaming_checked`].
    pub fn simple_query_streaming<F>(&mut self, sql: &str, mut consume: F) -> SimpleQueryOutput
    where F: FnMut(&Session, StatementOutput) -> Result<()> {
        stack::deep(|| {
            self.run_simple_string(sql, &mut |session, output| consume(session, output.clone()), &mut |_, _| Ok(()))
        })
    }

    /// [`Session::simple_query_streaming_checked`] for a consumer that encodes rows before commit and
    /// so also needs their result formats (a BINARY cursor's FETCH).
    pub fn simple_query_streaming_checked_output<C, F>(&mut self, sql: &str, mut check: C, mut emit: F) -> SimpleQueryOutput
    where C: FnMut(&Session, &StatementOutput) -> Result<()>, F: FnMut(&Session, StatementOutput) -> Result<()> {
        stack::deep(|| self.run_simple_string(sql, &mut check, &mut emit))
    }

    /// Check each result before commit and emit the completed statement only afterwards. The emit
    /// callback is for delivery (transport failure can stop the query string after a commit).
    pub fn simple_query_streaming_checked<C, F>(&mut self, sql: &str, mut check: C, mut emit: F) -> SimpleQueryOutput
    where C: FnMut(&Session, &StatementResult) -> Result<()>, F: FnMut(&Session, StatementOutput) -> Result<()> {
        stack::deep(|| {
            self.run_simple_string(sql, &mut |session, output| each_result(output, |r| check(session, r)), &mut emit)
        })
    }

    fn run_simple_string(
        &mut self,
        sql: &str,
        check_output: &mut impl FnMut(&Session, &StatementOutput) -> Result<()>,
        emit: &mut impl FnMut(&Session, StatementOutput) -> Result<()>,
    ) -> SimpleQueryOutput {
        // A Query message destroys the unnamed prepared statement (PG `drop_unnamed_stmt`). The unnamed
        // portal is replaced only by a statement that runs (`CreatePortal("")`), not by an empty string.
        let _replaced = self.prepared.remove("");
        let mut out = SimpleQueryOutput {
            statements: Vec::new(),
            error: None,
            error_notices: Vec::new(),
            error_param_status: Vec::new(),
            status: TxnStatus::Idle,
        };

        // Fast path: check the 64-entry per-session LRU Parse+Bind+Plan cache before invoking
        // `sqlparser`, the binder, or the planner.
        let started = now_unix_us();
        let utf8_fast = self.opts.converts_text
            || self.guc.text_codec().is_ok_and(|c| c.server == UTF8);
        if self.block != BlockState::Failed && self.declaring.is_none() && utf8_fast
            && let Some(step) = self.try_run_cached_simple(sql, started, check_output) {
                match step {
                    Ok(output) => {
                        if let Err(error) = emit(self, output) {
                            self.fail_query(&mut out, StepFailure { error, notices: Vec::new() });
                            self.set_activity(self.idle_activity(), None);
                        }
                    }
                    Err(failure) => {
                        self.fail_query(&mut out, failure);
                        self.set_activity(self.idle_activity(), None);
                    }
                }
                out.status = self.txn_status();
                return out;
            }

        let text = if utf8_fast {
            Ok(std::borrow::Cow::Borrowed(sql))
        } else {
            self.database_text(sql)
        };
        self.set_activity_at(BackendState::Active, Some(text.as_deref().unwrap_or(sql)), started);

        // The whole string is lexed under the settings in force when it arrives.
        let mut lexed = Vec::new();
        let stmt_log = self.stmt_log_config();
        let parse_t0 = (stmt_log.log_parser_stats && text.is_ok()).then(pgarbor_common::time::Instant::now);
        let parsed = match &text {
            Ok(sql) => parse_simple_client(sql, self.lexing(), &mut lexed),
            Err(error) => Err(error.clone()),
        };
        if let Some(t0) = parse_t0
            && parsed.is_ok()
        {
            stmt_log.log_phase_stats(&self.db, "PARSER STATISTICS", t0.elapsed().as_secs_f64() * 1000.0);
        }
        self.filter_client_notices(&mut lexed);
        if parsed.as_ref().map_or(true, Vec::is_empty) {
            // Lexer warnings precede a syntax error, or the empty query's response.
            self.pending_notices.append(&mut lexed);
        }
        let mut activity_idle_set = false;
        match parsed {
            // Step 2: a syntax error fails the whole string before any statement runs.
            Err(error) => self.fail_query(&mut out, StepFailure { error, notices: Vec::new() }),
            // Step 3: no statements -> one EmptyQueryResponse.
            Ok(statements) if statements.is_empty() => {
                let output = StatementOutput {
                    earlier: Vec::new(),
                    result: StatementResult::Empty,
                    notices: self.take_notices(),
                    param_status: self.take_reported_changes(),
                    result_formats: Vec::new(),
                };
                if let Err(error) = check_output(self, &output) {
                    self.fail_query(&mut out, StepFailure { error, notices: output.notices });
                } else if let Err(error) = emit(self, output) {
                    self.fail_query(&mut out, StepFailure { error, notices: Vec::new() });
                }
            }
            // Step 4: one implicit block when the string has several statements.
            Ok(statements) => {
                // The first statement creates the unnamed portal, silently dropping an earlier one.
                let _replaced_portal = self.portals.remove("");
                let implicit = statements.len() > 1;
                let count = statements.len();
                for (index, raw) in statements.iter().enumerate() {
                    let cache_eligible = !implicit
                        && lexed.is_empty()
                        && self.block != BlockState::Failed
                        && self.declaring.is_none()
                        && utf8_fast;
                    let step = if cache_eligible {
                        if let SimpleStatement::Ordinary(stmt) = raw {
                            if Self::is_simple_cache_candidate(stmt) {
                                match self.run_and_cache_simple(sql, stmt, started, check_output) {
                                    Some(Ok(output)) => {
                                        activity_idle_set = self.block == BlockState::Idle;
                                        Ok(output)
                                    }
                                    Some(Err(failure)) => Err(failure),
                                    None => self.run_query_statement(raw, started, false, true, check_output),
                                }
                            } else {
                                self.run_query_statement(raw, started, implicit, index + 1 == count, check_output)
                            }
                        } else {
                            self.run_query_statement(raw, started, implicit, index + 1 == count, check_output)
                        }
                    } else {
                        self.run_query_statement(raw, started, implicit, index + 1 == count, check_output)
                    }
                        .map(|mut output| {
                            output.notices.splice(0..0, std::mem::take(&mut lexed));
                            output
                        })
                        .map_err(|mut failure| {
                            failure.notices.splice(0..0, std::mem::take(&mut lexed));
                            failure
                        })
                        .and_then(|output| {
                            emit(self, output).map_err(|error| StepFailure { error, notices: Vec::new() })
                        });
                    if let Err(failure) = step {
                        // Step 4f: the remaining statements are skipped.
                        activity_idle_set = false;
                        self.fail_query(&mut out, failure);
                        break;
                    }
                }
            }
        }

        // Step 5.
        if !activity_idle_set {
            self.set_activity(self.idle_activity(), None);
        }
        out.status = self.txn_status();
        out
    }

    fn is_simple_cache_candidate(stmt: &RawStatement) -> bool {
        stmt.as_extra().is_none()
            && matches!(
                classify_parsed(&stmt.parsed),
                StmtClass::Handled(
                    StmtFamily::Query | StmtFamily::Insert | StmtFamily::Update | StmtFamily::Delete
                )
            )
    }

    /// One statement of a simple Query string (module docs, step 4a-4e). `implicit` = the string has
    /// several statements; `last` = final statement of the string.
    fn run_query_statement(
        &mut self,
        raw: &SimpleStatement,
        started: u64,
        implicit: bool,
        last: bool,
        check_output: &mut impl FnMut(&Session, &StatementOutput) -> Result<()>,
    ) -> std::result::Result<StatementOutput, StepFailure> {
        // 4b: Idle -> Started.
        let begins = self.block == BlockState::Idle;
        if let Err(error) = self.ensure_txn() {
            return Err(StepFailure { error, notices: Vec::new() });
        }
        // PostgreSQL: a transaction begun by a Query message starts when the message arrived, so
        // `now()` and `statement_timestamp()` agree there.
        if begins {
            self.handle.shared().update_activity(|a| a.xact_start_us = Some(started));
        }
        // 4c: every statement of the string starts (or continues) the implicit block.
        if implicit {
            self.begin_implicit_block();
        }
        // 4d.
        let result = match raw {
            SimpleStatement::Ordinary(stmt) => {
                self.rule_results = Some(Vec::new());
                // A Query message has no parameters: a `$n` in an analyzed statement is 42P02 at once.
                let result = if pgarbor_sql::binder::plhook::is_analyzed(&stmt.parsed) {
                    pgarbor_sql::binder::plhook::no_parameters(&stmt.source, || {
                        self.run_statement_started(stmt, &ParamValues::default(), started)
                    })
                } else {
                    self.run_statement_started(stmt, &ParamValues::default(), started)
                };
                let added = self.rule_results.take().unwrap_or_default();
                result.map(|output| with_rule_results(output, added))
            }
            _ => {
                let pgss = crate::pg_stat_statements::global();
                let stmt_log = self.stmt_log_config();
                let txn_sampled = self.txn_sampled.get();
                let text = if pgss.is_enabled() || stmt_log.is_active() || txn_sampled {
                    self.handle.shared().activity.lock().map(|a| a.query.clone()).unwrap_or_default()
                } else {
                    String::new()
                };
                let logged_stmt = stmt_log.log_before_text_with_params(&self.db, &text, None);
                let t0 = (pgss.is_enabled() || stmt_log.needs_timer() || txn_sampled).then(pgarbor_common::time::Instant::now);
                let out = self.run_cursor(raw);
                if let (Some(t0), Ok(o)) = (t0, &out) {
                    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    if pgss.is_enabled() && !text.is_empty() {
                        let qid = crate::query_id::query_id(&text);
                        let key = crate::pg_stat_statements::PgssKey {
                            userid: self.user_oid,
                            dbid: self.database_oid,
                            queryid: qid,
                            toplevel: true,
                        };
                        pgss.record_exec(key, &text, elapsed_ms, o.result.rows().len() as i64);
                    }
                    let event = crate::stmt_log::StmtLogEvent {
                        elapsed_ms,
                        sql: &text,
                        already_logged: logged_stmt,
                        txn_sampled,
                        params_detail: None,
                    };
                    stmt_log.log_after(&self.db, event, &self.log_rng);
                }
                out
            }
        };
        let mut output = match result {
            Ok(output) => output,
            Err(error) => return Err(StepFailure { error, notices: Vec::new() }),
        };
        // Validate output while the statement is active, before commit and before later statements run.
        if let Err(error) = check_output(self, &output) {
            let notices = std::mem::take(&mut output.notices);
            return Err(StepFailure { error, notices });
        }
        // 4e: the last statement ends the implicit block and commits the autocommit transaction before
        // its output is returned. For other statements `finish_command` only acts on `Started`, which a
        // COMMIT/ROLLBACK in the middle of the string leaves behind as `Idle` (a new transaction then
        // starts with the next statement).
        if last {
            self.end_implicit_block();
        }
        let committed = self.finish_command();
        // What the commit raised (deferred triggers) belongs to this statement's reply.
        if committed.is_ok() {
            output.notices.extend(self.take_client_notices());
        }
        output.param_status.extend(self.take_reported_changes());
        if let Err(error) = committed {
            let notices = std::mem::take(&mut output.notices);
            return Err(StepFailure { error, notices });
        }
        Ok(output)
    }

    /// Step 4f: record the error of a statement, roll the transaction back per its state, and capture the
    /// notices and ParameterStatus changes that go with it.
    fn fail_query(&mut self, out: &mut SimpleQueryOutput, failure: StepFailure) {
        let StepFailure { error, mut notices } = failure;
        self.abort_for_error(&error);
        notices.extend(self.take_notices());
        self.filter_client_notices(&mut notices);
        out.error_param_status = self.take_reported_changes();
        out.error_notices = notices;
        out.error = Some(error);
    }

    /// `abort_after_error` for an error that is reported to the client anyway. A failure of the cleanup
    /// itself cannot replace that error, so it is queued as a WARNING notice.
    fn abort_for_error(&mut self, error: &PgError) {
        if let Err(abort_err) = self.abort_after_error(error) {
            self.pending_notices.push(abort_err.with_severity(Severity::Warning));
        }
    }

    /// Activity state after a top-level command, from the transaction state.
    fn idle_activity(&self) -> BackendState {
        match self.txn_status() {
            TxnStatus::Idle => BackendState::Idle,
            TxnStatus::InTransaction => BackendState::IdleInTransaction,
            TxnStatus::Failed => BackendState::IdleInTransactionAborted,
        }
    }

    /// Update the `pg_stat_activity` row of this session (state, and the query text when given).
    /// The changed settings to report to the client. `pg_stat_activity` shows `application_name`
    /// to other sessions from here on.
    pub fn take_reported_changes(&self) -> Vec<(String, String)> {
        let changes = self.guc.take_reported_changes();
        if let Some((_, name)) = changes.iter().find(|(setting, _)| setting == "application_name") {
            *self.handle.shared().application_name.lock().unwrap_or_else(|e| e.into_inner()) = name.clone();
        }
        changes
    }

    fn set_activity(&self, state: BackendState, query: Option<&str>) -> u64 {
        let now = now_unix_us();
        self.set_activity_at(state, query, now);
        now
    }

    fn set_activity_at(&self, state: BackendState, query: Option<&str>, now: u64) {
        let truncated = query.map(|text| {
            crate::stmt_log::truncate_utf8_bytes(text, self.stmt_log_config().track_activity_query_size)
        });
        self.handle.shared().update_activity(|a| {
            a.state = state;
            a.state_change_ms = now / 1000;
            if let Some(text) = truncated {
                if a.query != text {
                    a.query.clear();
                    a.query.push_str(text);
                }
                a.query_start_us = Some(now);
            }
        });
    }

    /// `simple_query_raw` returning the first error as `Err`.
    pub fn simple_query(&mut self, sql: &str) -> Result<Vec<StatementOutput>> {
        self.simple_query_raw(sql).into_result()
    }

    /// Run exactly one statement with typed parameter values (embedded convenience; `$1` etc. are
    /// bound with the Datum types' OIDs inferred from the values only when the statement leaves them
    /// undetermined: pass explicit casts for ambiguous cases).
    pub fn query(&mut self, sql: &str, params: &[Datum]) -> Result<StatementResult> {
        stack::deep(|| self.query_deep(sql, params))
    }

    fn query_deep(&mut self, sql: &str, params: &[Datum]) -> Result<StatementResult> {
        let mut param_oids = Vec::with_capacity(params.len());
        for value in params {
            param_oids.push(param_type_oid(value)?);
        }
        // An autocommit statement runs in a `Started` transaction, committed below (or rolled back on error).
        // Parse, bind, plan and run are one statement in that one transaction, as in `run_statement`.
        self.ensure_txn()?;
        let result = self.query_in_txn(sql, params, &param_oids);
        match result {
            Ok(result) => {
                self.finish_command()?;
                Ok(result)
            }
            Err(err) => {
                self.abort_for_error(&err);
                Err(err)
            }
        }
    }

    /// The body of [`Self::query`] inside its implicit transaction. Preparing takes the statement's
    /// snapshot (before the catalog is read); the execution plans and runs under that same snapshot.
    fn query_in_txn(&mut self, sql: &str, params: &[Datum], param_oids: &[Oid]) -> Result<StatementResult> {
        if self.block == BlockState::Failed {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        let declared: Vec<TypeId> = param_oids.iter().map(|oid| TypeId::of(*oid)).collect();
        self.prepare_in_txn("", sql, &declared)?;
        // A statement that takes no snapshot while it binds (utility statements) still needs one to run.
        if !self.live_txn()?.has_snapshot() {
            self.live_txn()?.begin_statement()?;
        }
        self.execute_in_txn("", params)
    }
}
