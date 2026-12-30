//! SQL cursors (`DECLARE` / `FETCH` / `MOVE` / `CLOSE` / `WITH HOLD`) and cursor-style reads over
//! protocol portals.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::{cursors, Row};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::parser::cursor::{Direction, SimpleStatement};

use super::{encode_row_with, portal_output, session_key, DeclaredQuery, Portal, PortalState};
use crate::run_stmt::{ParamValues, MAX_CATALOG_ATTEMPTS};
use crate::session::Session;
use crate::types::{ColumnInfo, EncodedRow, FormatCode, PortalOutput, PortalStatus, StatementOutput, StatementResult};

impl Session {
    /// SQL `FETCH` / `MOVE` on a portal that a Bind message opened. It shares the position with
    /// Execute and, like any portal declared without SCROLL, only goes forward.
    fn read_protocol_portal(&mut self, name: &str, direction: Direction, moving: bool) -> Result<StatementResult> {
        let backward = || {
            PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "cursor can only scan forward")
                .with_hint("Declare it with SCROLL option to enable backward scan.")
        };
        let on_row = self.portals.get(name).is_some_and(|p| {
            matches!(p.state, PortalState::Streaming(_) | PortalState::Buffered { .. })
        });
        // PG PerformPortalFetch: a zero-count MOVE (no destination) moves nothing and reports whether
        // the portal is on a row, so it never scans backward even without SCROLL.
        if moving && matches!(direction, Direction::Scan(0) | Direction::Relative(0)) {
            return Ok(StatementResult::Command { tag: format!("MOVE {}", u8::from(on_row)) });
        }
        // Rows to step over, then rows to return (`None`: all of them).
        let (skip, take) = match direction {
            Direction::Scan(0) | Direction::Relative(0) if !on_row => (0, Some(0)),
            Direction::Scan(n) if n > 0 => (0, (n < i64::MAX).then_some(n as usize)),
            Direction::Relative(n) if n > 0 => (n as usize - 1, Some(1)),
            _ => return Err(backward()),
        };
        let mut portal = self.portals.remove(name).ok_or_else(|| PgError::internal("the portal is gone"))?;
        let read = self.pull_portal(&mut portal, skip, take);
        let columns = portal.columns.clone().unwrap_or_default();
        self.portals.insert(portal);
        let rows = read?;
        Ok(if moving {
            StatementResult::Command { tag: format!("MOVE {}", rows.len()) }
        } else {
            let tag = format!("FETCH {}", rows.len());
            StatementResult::Rows { columns, rows, tag }
        })
    }

    /// The next `take` rows of `portal` after `skip` others, as values.
    fn pull_portal(&mut self, portal: &mut Portal, skip: usize, take: Option<usize>) -> Result<Vec<Row>> {
        let wanted = take.map(|n| n.saturating_add(skip));
        if wanted == Some(0) {
            return Ok(Vec::new());
        }
        let mut rows = match std::mem::replace(&mut portal.state, PortalState::Done { tag: "SELECT 0".into() }) {
            PortalState::Done { tag } => {
                portal.state = PortalState::Done { tag };
                Vec::new()
            }
            PortalState::Buffered { mut rows, tag } => {
                let n = wanted.map_or(rows.len(), |n| n.min(rows.len()));
                let chunk: Vec<Row> = rows.drain(..n).collect();
                portal.state = PortalState::Buffered { rows, tag };
                chunk
            }
            state => {
                let mut notices = Vec::new();
                let mut stream = match state {
                    PortalState::Streaming(stream) => *stream,
                    _ => match (portal.plan.clone(), portal.statement.as_ref()) {
                        (Some(_), Some(BoundStatement::Query(_))) => {
                            self.open_stream(portal, true, &mut notices)?
                        }
                        _ => {
                            return Err(PgError::unimplemented(
                                "PROTO-04",
                                "FETCH from a protocol portal that is not a query",
                            ))
                        }
                    },
                };
                self.set_output_left(true);
                let rows = self.pull_stream(portal, &mut stream, wanted, &mut notices, None);
                self.set_output_left(false);
                let rows = rows?;
                self.pending_notices.append(&mut notices);
                if !stream.is_done() {
                    portal.state = PortalState::Streaming(Box::new(stream));
                }
                rows
            }
        };
        rows.drain(..skip.min(rows.len()));
        Ok(rows)
    }

    /// Run `f` for a cursor whose rows are read only now, under the limits of a statement of its own.
    fn read_on<R>(&mut self, f: impl FnOnce(&mut pgarbor_exec::ExecContext) -> Result<R>) -> Result<R> {
        let limits = crate::guc_derive::wait_limits(&self.guc, pgarbor_common::time::Instant::now())?;
        self.handle.shared().interrupts.begin_statement(limits.statement_deadline);
        self.handle.shared().interrupts.set_log_lock_waits(crate::guc_derive::log_lock_waits(&self.guc)?);
        self.handle.shared().interrupts.set_log_lock_failures(self.guc.show("log_lock_failures").ok().and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false));
        let run = self.read_within(limits, f);
        self.handle.shared().interrupts.end_statement();
        let (out, side) = run?;
        self.pending_notices.extend(side.notices);
        Ok(out)
    }

    fn read_within<R>(
        &mut self,
        limits: pgarbor_core::types::WaitLimits,
        f: impl FnOnce(&mut pgarbor_exec::ExecContext) -> Result<R>,
    ) -> Result<(R, crate::ctx_build::ExecSideEffects)> {
        let txn = self.txn.as_mut().ok_or_else(|| PgError::internal("cursor read outside a transaction"))?;
        txn.set_limits(limits);
        txn.begin_statement()?;
        let env = self.refresh_env()?;
        self.with_exec("FETCH", &env, Vec::new(), Vec::new(), f)
    }

    pub(crate) fn session_key(&self) -> pgarbor_exec::context::SessionKey {
        session_key(self.handle.shared())
    }

    /// The transaction whose cursors can be read, besides those that are held.
    fn cursor_txn(&self) -> u64 {
        self.txn.as_ref().map_or(0, |t| t.id().0)
    }

    pub(crate) fn name_taken(&self, name: &str) -> bool {
        self.portals.contains(name) || self.has_declared_cursor(name)
    }

    /// True when `name` refers to an open SQL `DECLARE` / PL/pgSQL cursor portal.
    pub(crate) fn has_declared_cursor(&self, name: &str) -> bool {
        cursors::exists(self.session_key(), self.cursor_txn(), name)
    }

    /// Source statement text of an open SQL `DECLARE` cursor, if present.
    pub(crate) fn declared_cursor_text(&self, name: &str) -> Option<String> {
        let (session, txn) = (self.session_key(), self.cursor_txn());
        cursors::with_portal(session, txn, name, |p| Ok(p.statement.clone())).ok()
    }

    /// Protocol `Execute` on a portal created by SQL `DECLARE` (`pquery.c` `PortalRunSelect`).
    /// Shares the cursor's live position with SQL `FETCH`/`MOVE`, honors `BINARY` cursors, and
    /// follows PG's completion rule (`atEnd` only when fewer than `max_rows` rows come back).
    pub(super) fn run_declared_portal(&mut self, name: &str, max_rows: u32) -> Result<PortalOutput> {
        let mut notices: Vec<PgError> = std::mem::take(&mut self.pending_notices);
        let (session, txn) = (self.session_key(), self.cursor_txn());
        let (columns_desc, binary) = cursors::with_portal(session, txn, name, |portal| {
            Ok((portal.columns.clone(), portal.binary))
        })?;
        let count = if max_rows == 0 { cursors::ALL } else { i64::from(max_rows) };
        let need_exec = cursors::runs_query(session, txn, name)?
            || self.masking().is_some()
            || cursors::is_kept_masked(session, txn, name)?;
        let (rows, processed) = if need_exec {
            self.set_output_left(true);
            let fetched = self.read_on(|cx| cursors::fetch(cx, name, cursors::Direction::Forward, count, true));
            self.set_output_left(false);
            fetched?
        } else {
            cursors::fetch_kept(session, txn, name, cursors::Direction::Forward, count, true)?
        };
        notices.append(&mut self.pending_notices);
        let env = self.refresh_env()?;
        let columns = self.column_infos(&env, &columns_desc)?;
        let formats = if binary {
            vec![FormatCode::Binary; columns.len()]
        } else {
            vec![FormatCode::Text; columns.len()]
        };
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        let encoded = rows
            .iter()
            .map(|row| encode_row_with(&ctx, &columns, &formats, row))
            .collect::<Result<Vec<EncodedRow>>>()?;
        let finished = max_rows == 0 || processed < u64::from(max_rows);
        let status = if finished {
            PortalStatus::Complete { tag: format!("SELECT {processed}") }
        } else {
            PortalStatus::Suspended
        };
        Ok(portal_output(encoded, status, notices, Vec::new()))
    }

    /// Before a commit: read the rest of the cursors WITH HOLD it leaves open. Returns whether there were any.
    pub(crate) fn hold_cursors(&mut self) -> Result<bool> {
        if !cursors::has_new_holdable(self.session_key()) {
            return Ok(false);
        }
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        loop {
            attempt += 1;
            self.pending_notices.truncate(queued);
            self.current_txn_mut()?.begin_statement()?;
            let env = self.refresh_env()?;
            match self.with_exec("COMMIT", &env, Vec::new(), Vec::new(), cursors::hold_declared) {
                Ok((held, side)) => {
                    self.pending_notices.extend(side.notices);
                    return Ok(held);
                }
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// SQL `FETCH` / `MOVE`.
    fn read_cursor(&mut self, name: &str, direction: Direction, moving: bool) -> Result<StatementResult> {
        let (session, txn) = (self.session_key(), self.cursor_txn());
        let (direction, count) = cursors::Direction::of(direction);
        let columns = cursors::with_portal(session, txn, name, |portal| Ok(portal.columns.clone()))?;
        let need_exec = cursors::runs_query(session, txn, name)?
            || self.masking().is_some()
            || cursors::is_kept_masked(session, txn, name)?;
        let (rows, processed) = if need_exec {
            self.read_on(|cx| cursors::fetch(cx, name, direction, count, !moving))?
        } else {
            cursors::fetch_kept(session, txn, name, direction, count, !moving)?
        };
        if moving {
            return Ok(StatementResult::Command { tag: format!("MOVE {processed}") });
        }
        let env = self.refresh_env()?;
        let columns = self.column_infos(&env, &columns)?;
        Ok(StatementResult::Rows { columns, rows, tag: format!("FETCH {processed}") })
    }

    /// The row description of FETCH from the named cursor; `None` when no such cursor is open (the
    /// statement then fails when it runs).
    pub(crate) fn cursor_columns(&mut self, name: &str) -> Result<Option<Vec<ColumnInfo>>> {
        if let Some(portal) = self.portals.get(name) {
            return Ok(portal.columns.clone());
        }
        let (session, txn) = (self.session_key(), self.cursor_txn());
        if !cursors::exists(session, txn, name) {
            return Ok(None);
        }
        let columns = cursors::with_portal(session, txn, name, |portal| Ok(portal.columns.clone()))?;
        let env = self.refresh_env()?;
        self.column_infos(&env, &columns).map(Some)
    }

    /// The protocol's Close of a portal that `DECLARE` made; a name that is not open is no error.
    pub(crate) fn close_cursor_if_open(&mut self, name: &str) -> Result<()> {
        let (session, txn) = (self.session_key(), self.cursor_txn());
        if cursors::exists(session, txn, name) {
            cursors::close(session, txn, name)?;
        }
        Ok(())
    }

    pub(crate) fn run_cursor(&mut self, stmt: &SimpleStatement) -> Result<StatementOutput> {
        self.run_cursor_with(stmt, &ParamValues::default())
    }

    /// [`Session::run_cursor`] with the parameters bound to the cursor's query.
    pub(crate) fn run_cursor_with(&mut self, stmt: &SimpleStatement, params: &ParamValues) -> Result<StatementOutput> {
        use crate::txn_block::BlockState;
        if self.block == BlockState::Failed {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        // Formats of the result rows; only a FETCH from a BINARY cursor is not text.
        let mut result_formats = Vec::new();
        let result = match stmt {
            SimpleStatement::Declare { name, query, hold, scroll, binary } => {
                if !*hold && let Err(outside) = self.require_any_block("DECLARE CURSOR") {
                    // The errors of the query come first.
                    self.analyze_statement(query, params)?;
                    return Err(outside);
                }
                if self.name_taken(name) {
                    self.analyze_statement(query, params)?;
                    return Err(cursors::already_exists(name));
                }
                self.declaring = Some(DeclaredQuery::default());
                let run = self.run_statement(query, params);
                let declared = self.declaring.take().unwrap_or_default();
                let mut output = run?;
                let StatementResult::Rows { rows, .. } = output.result else {
                    return Err(PgError::internal("cursor query returned no row descriptor"));
                };
                let source = declared.source.unwrap_or_else(|| cursors::Source::rows(rows));
                let scroll = scroll.unwrap_or(declared.backward);
                let mut portal = cursors::Portal::new(name, declared.columns, source, scroll, self.cursor_txn());
                let activity = self.handle.shared().activity();
                (portal.holdable, portal.binary, portal.statement) = (*hold, *binary, activity.query);
                portal.creation_ts = crate::engine_info::unix_us_to_timestamptz(activity.query_start_us.unwrap_or(0));
                cursors::open(self.session_key(), portal)?;
                output.result = StatementResult::Command { tag: "DECLARE CURSOR".into() };
                return Ok(output);
            }
            SimpleStatement::Read { name, direction, moving } => {
                if self.portals.contains(name) {
                    self.read_protocol_portal(name, *direction, *moving)?
                } else {
                    let read = self.read_cursor(name, *direction, *moving)?;
                    if cursors::with_portal(self.session_key(), self.cursor_txn(), name, |p| Ok(p.binary))? {
                        result_formats = vec![FormatCode::Binary];
                    }
                    read
                }
            }
            SimpleStatement::Close(Some(name)) => {
                if self.portals.remove(name).is_none() {
                    cursors::close(self.session_key(), self.cursor_txn(), name)?;
                }
                StatementResult::Command { tag: "CLOSE CURSOR".into() }
            }
            SimpleStatement::Close(None) => {
                cursors::close_all(self.session_key())?;
                StatementResult::Command { tag: "CLOSE CURSOR ALL".into() }
            }
            SimpleStatement::Ordinary(_) => return Err(PgError::internal("expected cursor command")),
        };
        Ok(StatementOutput {
            earlier: Vec::new(), result, notices: self.take_notices(), param_status: self.take_reported_changes(), result_formats,
        })
    }
}
