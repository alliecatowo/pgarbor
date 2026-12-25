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
//!    a. if `block == Failed` and the statement is not COMMIT/ROLLBACK/ROLLBACK TO the error is 25P02
//!       (decided in `run_statement`; transaction statements are recognized after binding with the cached
//!       env);
//!    b. `ensure_txn()` (Idle -> Started);
//!    c. if `use_implicit_block`: `begin_implicit_block()` (done on EVERY iteration: a COMMIT in the middle
//!       ends the block and the next statement starts a new implicit one - oracle: `create table a1(x int);
//!       commit; create table a2(x int); select 1/0;` keeps `a1`, discards `a2`);
//!    d. `run_statement(raw, &ParamValues::default())`;
//!    e. last statement: `end_implicit_block()` then `finish_command()` (commit if `Started`). The commit happens
//!       BEFORE the last statement's output is returned, so commit-time errors replace its CommandComplete;
//!       not last: if the statement was a transaction-control statement `finish_command()` (commits an
//!       autocommit transaction, e.g. after COMMIT), else nothing (the implicit transaction continues).
//!    f. on error: record it with the statement's already queued notices, call `abort_after_error(&err)`,
//!       stop executing (the remaining statements are skipped), return.
//! 5. Return all outputs and `status = txn_status()`.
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
use pgarbor_sql::parser::cursor::{parse_simple_client, SimpleStatement};
use pgarbor_types::{oids, Datum, TypeId};

use crate::txn_block::BlockState;
use crate::run_stmt::ParamValues;
use crate::session::Session;
use crate::types::{SimpleQueryOutput, StatementOutput, StatementResult, TxnStatus};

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
        let text = self.database_text(sql);
        let started = self.set_activity(BackendState::Active, Some(text.as_deref().unwrap_or(sql)));
        let mut out = SimpleQueryOutput {
            statements: Vec::new(),
            error: None,
            error_notices: Vec::new(),
            error_param_status: Vec::new(),
            status: TxnStatus::Idle,
        };

        // The whole string is lexed under the settings in force when it arrives.
        let mut lexed = Vec::new();
        let parsed = match &text {
            Ok(sql) => parse_simple_client(sql, self.lexing(), &mut lexed),
            Err(error) => Err(error.clone()),
        };
        self.filter_client_notices(&mut lexed);
        if parsed.as_ref().map_or(true, Vec::is_empty) {
            // Lexer warnings precede a syntax error, or the empty query's response.
            self.pending_notices.append(&mut lexed);
        }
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
                    let step = self
                        .run_query_statement(raw, started, implicit, index + 1 == count, check_output)
                        .map(|mut output| {
                            output.notices.splice(0..0, lexed.drain(..));
                            output
                        })
                        .map_err(|mut failure| {
                            failure.notices.splice(0..0, lexed.drain(..));
                            failure
                        })
                        .and_then(|output| {
                            emit(self, output).map_err(|error| StepFailure { error, notices: Vec::new() })
                        });
                    if let Err(failure) = step {
                        // Step 4f: the remaining statements are skipped.
                        self.fail_query(&mut out, failure);
                        break;
                    }
                }
            }
        }

        // Step 5.
        self.set_activity(self.idle_activity(), None);
        out.status = self.txn_status();
        out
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
                let t0 = pgss.is_enabled().then(pgarbor_common::time::Instant::now);
                let out = self.run_cursor(raw);
                if let (Some(t0), Ok(o)) = (t0, &out) {
                    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let text = self.handle.shared().activity.lock().map(|a| a.query.clone()).unwrap_or_default();
                    if !text.is_empty() {
                        let qid = crate::query_id::query_id(&text);
                        pgss.record_exec(self.user_oid, self.database_oid, qid, true, &text, elapsed_ms, o.result.rows().len() as i64);
                    }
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
        self.handle.shared().update_activity(|a| {
            a.state = state;
            a.state_change_ms = now / 1000;
            if let Some(text) = query {
                a.query = text.to_string();
                a.query_start_us = Some(now);
            }
        });
        now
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StatementResult;
    use crate::database::Database;
    use crate::types::SessionOptions;

    #[test]
    fn cursor_positions_counts_and_descriptors() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let out = s.simple_query(
            r#"BEGIN; DECLARE "C" SCROLL CURSOR FOR VALUES (1), (2), (3);
               DECLARE c CURSOR FOR SELECT 9;
               FETCH 0 FROM "C"; MOVE 1 IN "C"; FETCH NEXT FROM "C";
               FETCH c; FETCH 0 FROM "C"; FETCH 8 FROM "C";
               FETCH ALL FROM "C"; FETCH BACKWARD 2 FROM "C"; CLOSE ALL; COMMIT"#,
        )?;
        let tags: Vec<_> = out.iter().map(|o| o.result.tag()).collect();
        assert_eq!(tags, [
            "BEGIN", "DECLARE CURSOR", "DECLARE CURSOR", "FETCH 0", "MOVE 1",
            "FETCH 1", "FETCH 1", "FETCH 1", "FETCH 1", "FETCH 0", "FETCH 2",
            "CLOSE CURSOR ALL", "COMMIT",
        ]);
        assert_eq!(out[5].result.rows(), &[vec![Datum::Int4(2)]]);
        assert_eq!(out[6].result.rows(), &[vec![Datum::Int4(9)]]);
        assert_eq!(out[7].result.rows(), out[5].result.rows());
        assert!(matches!(&out[9].result, StatementResult::Rows { columns, rows, .. }
            if columns.len() == 1 && rows.is_empty()));
        assert_eq!(out[10].result.rows(), &[vec![Datum::Int4(3)], vec![Datum::Int4(2)]]);
        Ok(())
    }

    #[test]
    fn cursor_exact_end_and_relative_positions() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let out = s.simple_query(
            r#"BEGIN; DECLARE "select" SCROLL CURSOR FOR VALUES (1), (2);
               MOVE 2 FROM "select"; FETCH RELATIVE 0 FROM "select";
               MOVE NEXT FROM "select"; FETCH RELATIVE 0 FROM "select";
               FETCH ABSOLUTE -1 FROM "select"; FETCH FORWARD -1 FROM "select";
               MOVE ABSOLUTE 0 FROM "select"; FETCH NEXT FROM "select"; COMMIT"#,
        )?;
        assert_eq!(out[2].result.tag(), "MOVE 2");
        assert_eq!(out[3].result.rows(), &[vec![Datum::Int4(2)]]);
        assert_eq!(out[4].result.tag(), "MOVE 0");
        assert_eq!(out[5].result.tag(), "FETCH 0");
        assert_eq!(out[6].result.rows(), out[3].result.rows());
        assert_eq!(out[7].result.rows(), &[vec![Datum::Int4(1)]]);
        assert_eq!(out[8].result.tag(), "MOVE 0");
        assert_eq!(out[9].result.rows(), out[7].result.rows());
        assert_eq!(s.simple_query("CLOSE select").unwrap_err().sqlstate.code(), "42601");
        Ok(())
    }

    #[test]
    fn cursor_signed_counts() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let out = s.simple_query(
            "BEGIN; DECLARE c SCROLL CURSOR FOR VALUES (1), (2), (3), (4);
             FETCH +1 FROM c; MOVE FORWARD +2 FROM c;
             FETCH ABSOLUTE +2 FROM c; FETCH RELATIVE +1 FROM c; COMMIT",
        )?;
        assert_eq!(out[2].result.rows(), &[vec![Datum::Int4(1)]]);
        assert_eq!(out[3].result.tag(), "MOVE 2");
        assert_eq!(out[4].result.rows(), &[vec![Datum::Int4(2)]]);
        assert_eq!(out[5].result.rows(), &[vec![Datum::Int4(3)]]);
        Ok(())
    }

    #[test]
    fn cursor_no_scroll_zero_count() -> Result<()> {
        for fetch in ["FETCH 0 FROM c", "FETCH RELATIVE 0 FROM c"] {
            let db = Database::in_memory()?;
            let mut s = db.session("main", SessionOptions::default())?;
            s.simple_query("BEGIN; DECLARE c NO SCROLL CURSOR FOR VALUES (1), (2)")?;
            assert_eq!(s.simple_query(fetch)?[0].result.tag(), "FETCH 0");
            s.simple_query("FETCH NEXT FROM c")?;
            assert_eq!(s.simple_query("MOVE 0 FROM c")?[0].result.tag(), "MOVE 1");
            assert_eq!(s.simple_query(fetch).unwrap_err().sqlstate.code(), "55000");
            s.simple_query("ROLLBACK")?;
        }
        Ok(())
    }

    #[test]
    fn cursor_savepoints_and_hold_scope() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("BEGIN; DECLARE h CURSOR WITH HOLD FOR VALUES (1), (2);
                        DECLARE a CURSOR FOR SELECT 1; SAVEPOINT p;
                        FETCH h; CLOSE a; DECLARE b CURSOR FOR SELECT 2; ROLLBACK TO p")?;
        for sql in ["FETCH a", "FETCH b"] {
            assert_eq!(s.simple_query(sql).unwrap_err().sqlstate.code(), "34000");
            s.simple_query("ROLLBACK TO p")?;
        }
        s.simple_query("DECLARE a CURSOR FOR SELECT 3; COMMIT")?;
        assert_eq!(s.simple_query("FETCH a").unwrap_err().sqlstate.code(), "34000");
        assert_eq!(s.simple_query("FETCH h")?[0].result.rows(), &[vec![Datum::Int4(2)]]);
        s.simple_query("BEGIN; DECLARE b CURSOR WITH HOLD FOR SELECT 4; ROLLBACK")?;
        assert_eq!(s.simple_query("FETCH b").unwrap_err().sqlstate.code(), "34000");
        s.simple_query("CLOSE h")?;
        Ok(())
    }

    #[test]
    fn cursor_errors_respect_batch_and_transaction_boundaries() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let bad = s.simple_query_raw("BEGIN; FETCH ABSOLUTE FROM c");
        assert!(bad.statements.is_empty());
        assert_eq!(bad.error.unwrap().sqlstate.code(), "42601");
        let declare = "DECLARE c NO SCROLL CURSOR FOR SELECT 1";
        assert_eq!(s.simple_query(declare).unwrap_err().sqlstate.code(), "25P01");
        s.simple_query("BEGIN")?;
        s.simple_query(declare)?;
        s.simple_query("SAVEPOINT p")?;
        assert_eq!(s.simple_query(declare).unwrap_err().sqlstate.code(), "42P03");
        assert_eq!(s.simple_query("CLOSE c").unwrap_err().sqlstate.code(), "25P02");
        s.simple_query("ROLLBACK TO p; FETCH c")?;
        assert_eq!(s.simple_query("FETCH PRIOR FROM c").unwrap_err().sqlstate.code(), "55000");
        s.simple_query("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn bit_strings_bind_store_and_evaluate() {
        let db = Database::in_memory().unwrap();
        let mut session = db.session("main", SessionOptions::default()).unwrap();
        session.simple_query("CREATE TABLE bits (fixed bit(5), varying bit varying(9))").unwrap();
        session.simple_query("INSERT INTO bits VALUES (B'00100', X'0a'), (B'00000', B'')").unwrap();
        let result = session.simple_query(
            "SELECT fixed::text, varying::text, length(fixed), (fixed << 1)::text, \
             (fixed # B'00011')::text, (fixed || B'0')::text FROM bits ORDER BY fixed",
        ).unwrap();
        assert_eq!(result[0].result.rows(), &[
            vec![
                Datum::text("00000"), Datum::text(""), Datum::Int4(5),
                Datum::text("00000"), Datum::text("00011"), Datum::text("000000"),
            ],
            vec![
                Datum::text("00100"), Datum::text("00001010"), Datum::Int4(5),
                Datum::text("01000"), Datum::text("00111"), Datum::text("001000"),
            ],
        ]);
        for (sql, state) in [
            ("INSERT INTO bits VALUES (B'1', B'')", "22026"),
            ("INSERT INTO bits VALUES (B'00000', X'000')", "22001"),
            ("SELECT B'001' & B'10'", "22026"),
            ("SELECT B' 0'", "22P02"),
            ("SELECT X'0 '", "22P02"),
        ] {
            let error = session.simple_query(sql).unwrap_err();
            assert_eq!(error.sqlstate.code(), state, "{sql}");
            if state == "22P02" {
                assert_eq!(error.position, Some(8), "{sql}");
            }
        }
    }

    #[test]
    fn param_oids_follow_datum_variants() {
        assert_eq!(param_type_oid(&Datum::Null).unwrap(), oids::UNKNOWN);
        assert_eq!(param_type_oid(&Datum::Bool(true)).unwrap(), oids::BOOL);
        assert_eq!(param_type_oid(&Datum::Int2(1)).unwrap(), oids::INT2);
        assert_eq!(param_type_oid(&Datum::Int4(1)).unwrap(), oids::INT4);
        assert_eq!(param_type_oid(&Datum::Int8(1)).unwrap(), oids::INT8);
        assert_eq!(param_type_oid(&Datum::Text("x".to_string())).unwrap(), oids::TEXT);
        assert_eq!(param_type_oid(&Datum::Char(b'a')).unwrap(), oids::CHAR);
        assert_eq!(param_type_oid(&Datum::Json("{}".to_string())).unwrap(), oids::JSON);
        assert_eq!(param_type_oid(&Datum::Oid(5)).unwrap(), oids::OID);
    }

    #[test]
    fn composite_params_are_rejected_0a000() {
        let err = param_type_oid(&Datum::record(Vec::new())).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(err.hint.is_some());
    }

    #[test]
    fn clock_is_after_2020() {
        assert!(now_unix_us() > 1_577_836_800_000_000);
    }

    #[test]
    fn empty_string_gives_one_empty_result() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("");
        assert!(out.error.is_none());
        assert_eq!(out.statements.len(), 1);
        assert_eq!(out.statements[0].result, StatementResult::Empty);
        assert_eq!(out.status, TxnStatus::Idle);
    }

    #[test]
    fn empty_query_keeps_the_unnamed_portal() {
        // PG exec_simple_query: only a statement that runs creates (and replaces) the unnamed portal.
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        assert!(s.simple_query_raw("BEGIN").error.is_none());
        s.parse("", "select 42", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        assert!(s.simple_query_raw("  -- nothing\n").error.is_none());
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"42".to_vec())]]);
    }

    #[test]
    fn results_before_error_are_returned() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("select 1; select 1/0; select 2");
        assert_eq!(out.statements.len(), 1);
        assert_eq!(out.statements[0].result.tag(), "SELECT 1");
        assert_eq!(out.error.as_ref().unwrap().sqlstate.code(), "22012");
        assert_eq!(out.status, TxnStatus::Idle);
    }

    #[test]
    fn multi_statement_tags_in_order() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let outs = s.simple_query("create table t(a int); insert into t values (1), (2); select a from t").unwrap();
        let tags: Vec<&str> = outs.iter().map(|o| o.result.tag()).collect();
        assert_eq!(tags, vec!["CREATE TABLE", "INSERT 0 2", "SELECT 2"]);
    }

    #[test]
    fn syntax_error_runs_nothing() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("create table t(a int); selec 1");
        assert!(out.statements.is_empty());
        assert_eq!(out.error.as_ref().unwrap().sqlstate.code(), "42601");
    }

    #[test]
    fn explicit_block_fails_and_commit_rolls_back() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("begin; select 1/0; commit;");
        assert_eq!(out.error.as_ref().unwrap().sqlstate.code(), "22012");
        // The error ends the whole message, so its trailing COMMIT never runs.
        assert_eq!(out.status, TxnStatus::Failed);
        let commit = s.simple_query_raw("commit");
        assert!(matches!(&commit.statements[0].result, StatementResult::Command { tag } if tag == "ROLLBACK"));
        assert_eq!(commit.status, TxnStatus::Idle);
    }

    #[test]
    fn set_local_warns_only_as_single_statement() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let multi = s.simple_query("set local statement_timeout = 0; select 1").unwrap();
        assert!(multi.iter().all(|o| o.notices.is_empty()));
        let single = s.simple_query_raw("set local statement_timeout = 0");
        assert_eq!(single.statements[0].notices[0].sqlstate.code(), "25P01");
    }
}

#[cfg(test)]
mod row_trigger_tests {
    use crate::{Database, SessionOptions};
    use pgarbor_types::Datum;

    #[test]
    fn trigger_pseudotype_rejects_sql_functions_casts_and_declared_arguments() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let err = s.simple_query("CREATE FUNCTION bad() RETURNS trigger LANGUAGE sql AS 'SELECT 1'").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P13");
        assert_eq!(err.message, "SQL functions cannot return type trigger");

        let err = s.simple_query("SELECT CAST(NULL AS trigger)").unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert_eq!(err.message, "cannot accept a value of type trigger");
        assert_eq!(err.position, Some(13));

        let err = s.simple_query("CREATE FUNCTION f(a int) RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$")
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P13");
        assert_eq!(err.message, "trigger functions cannot have declared arguments");
        s.simple_query("CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$").unwrap();
        assert_eq!(s.simple_query("SELECT f()").unwrap_err().sqlstate.code(), "0A000");
    }

    #[test]
    fn before_row_trigger_rejects_a_returned_row_with_the_wrong_column_count() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (id int);
            CREATE TYPE pair AS (x int, y int);
            CREATE FUNCTION wrong_shape() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RETURN ROW(1, 2)::pair; END $$;
            CREATE TRIGGER check_shape BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION wrong_shape();
        ").unwrap();
        let err = s.simple_query("INSERT INTO t VALUES (1)").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42804");
        assert_eq!(err.message, "returned row structure does not match the structure of the triggering table");
        assert_eq!(
            err.detail.as_deref(),
            Some("Number of returned columns (2) does not match expected column count (1).")
        );
        let out = s.simple_query("SELECT id FROM t").unwrap();
        assert!(out[0].result.rows().is_empty());
    }

    #[test]
    fn suppress_redundant_updates_keeps_columns_in_place_after_a_dropped_column() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (a int, b int, c text);
            ALTER TABLE t DROP COLUMN b;
            CREATE TRIGGER z BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();
            INSERT INTO t VALUES (1, 'x');
        ").unwrap();
        let out = s.simple_query("UPDATE t SET c = 'y' RETURNING a, c").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(1), Datum::Text("y".into())]]);
        let out = s.simple_query("UPDATE t SET c = 'y' RETURNING a, c").unwrap();
        assert!(out[0].result.rows().is_empty());
        let out = s.simple_query("SELECT a, c FROM t").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(1), Datum::Text("y".into())]]);
    }

    #[test]
    fn before_row_triggers_rewrite_skip_and_rollback() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (n int);
            CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF TG_OP = 'DELETE' THEN
                    IF OLD.n > 10 THEN RETURN NULL; END IF;
                    RETURN OLD;
                END IF;
                IF NEW.n IS NULL THEN RETURN NULL; END IF;
                NEW.n := NEW.n + 10;
                RETURN NEW;
            END $$;
            CREATE TRIGGER b BEFORE INSERT OR UPDATE OR DELETE ON t
                FOR EACH ROW EXECUTE PROCEDURE bump();
        ").unwrap();
        let out = s.simple_query("INSERT INTO t VALUES (1), (NULL) RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(11)]]);
        let out = s.simple_query("UPDATE t SET n = n + 1 RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(22)]]);
        let out = s.simple_query("DELETE FROM t RETURNING n").unwrap();
        assert!(out[0].result.rows().is_empty());
        s.simple_query("BEGIN; DROP TRIGGER b ON t; DELETE FROM t; ROLLBACK").unwrap();
        let out = s.simple_query("DELETE FROM t RETURNING n").unwrap();
        assert!(out[0].result.rows().is_empty());
        s.simple_query("DROP TRIGGER b ON t").unwrap();
        let out = s.simple_query("DELETE FROM t RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(22)]]);
        s.simple_query("BEGIN; CREATE TRIGGER b BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION bump(); ROLLBACK").unwrap();
        let out = s.simple_query("INSERT INTO t VALUES (1) RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(1)]]);
    }

    #[test]
    fn before_row_triggers_use_name_order_and_publish_catalog_rows() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (n int);
            CREATE TABLE log (n int);
            CREATE FUNCTION add_one() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO log VALUES (pg_trigger_depth());
                NEW.n := NEW.n + 1;
                RETURN NEW;
            END $$;
            CREATE FUNCTION double() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN NEW.n := NEW.n * 2; RETURN NEW; END $$;
            CREATE TRIGGER z_double BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION double();
            CREATE TRIGGER a_add_one BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION add_one();
        ").unwrap();
        let out = s.simple_query("SELECT tgname, tgtype FROM pg_trigger ORDER BY tgname").unwrap();
        assert_eq!(out[0].result.rows(), &[
            vec![Datum::Text("a_add_one".into()), Datum::Int2(7)],
            vec![Datum::Text("z_double".into()), Datum::Int2(7)],
        ]);
        s.simple_query("BEGIN; INSERT INTO t VALUES (9); ROLLBACK").unwrap();
        let out = s.simple_query("SELECT n FROM log").unwrap();
        assert!(out[0].result.rows().is_empty());
        let out = s.simple_query("INSERT INTO t VALUES (3) RETURNING n; SELECT n FROM log").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(8)]]);
        assert_eq!(out[1].result.rows(), &[vec![Datum::Int4(1)]]);
        s.simple_query("DROP TABLE t; DROP FUNCTION add_one(); DROP FUNCTION double()").unwrap();
        let out = s.simple_query("SELECT tgname FROM pg_trigger").unwrap();
        assert!(out[0].result.rows().is_empty());
    }

    #[test]
    fn invalid_trigger_definitions_fail_before_catalog_write() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (n int);
            CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
        ").unwrap();
        for definition in [
            "CREATE TRIGGER bad BEFORE INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT EXECUTE FUNCTION f()",
        ] {
            assert_eq!(s.simple_query(definition).unwrap_err().sqlstate.code(), "42P17", "{definition}");
        }
        assert_eq!(s.simple_query("DROP TRIGGER bad ON t").unwrap_err().sqlstate.code(), "42704");
        s.simple_query("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()").unwrap();
        assert_eq!(s.simple_query("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()")
            .unwrap_err().sqlstate.code(), "42710");
        assert_eq!(s.simple_query("DROP FUNCTION f()").unwrap_err().sqlstate.code(), "2BP01");
        s.simple_query("DROP FUNCTION f() CASCADE").unwrap();
        assert_eq!(s.simple_query("DROP TRIGGER bad ON t").unwrap_err().sqlstate.code(), "42704");
    }

    #[test]
    fn on_conflict_non_arbiter_violation_leaves_no_phantom_row() -> pgarbor_common::Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("CREATE TABLE t (id int primary key, email text unique)")?;
        s.simple_query("INSERT INTO t VALUES (1, 'a')")?;
        for sql in [
            "INSERT INTO t VALUES (2, 'a') ON CONFLICT (id) DO NOTHING",
            "INSERT INTO t VALUES (2, 'a') ON CONFLICT (id) DO UPDATE SET email = excluded.email",
            "BEGIN; SAVEPOINT sp; INSERT INTO t VALUES (2, 'a') ON CONFLICT (id) DO NOTHING",
        ] {
            let code = s.simple_query(sql).err().map(|e| e.sqlstate.code().to_string());
            assert_eq!(code.as_deref(), Some("23505"), "{sql}");
            s.simple_query("ROLLBACK").ok();
            let out = s.simple_query("SELECT count(*) FROM t")?;
            assert_eq!(out[0].result.rows(), &[vec![Datum::Int8(1)]], "{sql}");
        }
        Ok(())
    }

    #[test]
    fn on_conflict_do_update_recomputes_stored_generated_column() -> pgarbor_common::Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("CREATE TABLE g (id int primary key, a int, b int GENERATED ALWAYS AS (a * 2) STORED)")?;
        s.simple_query("INSERT INTO g (id, a) VALUES (1, 1)")?;
        s.simple_query("INSERT INTO g (id, a) VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET a = excluded.a")?;
        let out = s.simple_query("SELECT b FROM g")?;
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(10)]]);
        Ok(())
    }
}
