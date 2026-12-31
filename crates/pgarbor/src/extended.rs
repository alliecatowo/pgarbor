//! Extended query protocol primitives (lease API-10, north-star). The wire layer maps each frontend
//! message to one method and sends the backend messages described here.
//!
//! | message | method | backend answer |
//! |---|---|---|
//! | Parse(name, query, param OIDs) | [`Session::parse`] | ParseComplete |
//! | Bind(portal, stmt, formats, params, result formats) | [`Session::bind`] | BindComplete |
//! | Describe('S', name) | [`Session::describe_statement`] | ParameterDescription + RowDescription/NoData |
//! | Describe('P', name) | [`Session::describe_portal`] | RowDescription/NoData |
//! | Execute(portal, max_rows) | [`Session::execute`] | DataRow*, then CommandComplete / EmptyQueryResponse / PortalSuspended |
//! | Close('S'/'P', name) | [`Session::close_statement`] / [`Session::close_portal`] | CloseComplete (closing a missing object is NOT an error) |
//! | Sync | [`Session::sync`] | ReadyForQuery(status) |
//! | Flush | (wire only) | - |
//!
//! ## Transactions (PG `exec_*_message`, `finish_xact_command` at Sync)
//! * Every message first calls `ensure_txn()` (Idle -> Started: an implicit transaction that lasts until
//!   Sync). After the FIRST Execute completes while still `Started`, switch to the implicit block
//!   (`begin_implicit_block`, `pipelining = true`) so later statements before Sync share the transaction
//!   (PG pipelining semantics).
//! * An error in ANY message: `abort_after_error(&err)` immediately (implicit transaction rolled back;
//!   explicit block -> `Failed`), set `error_since_sync = true`, return the error. The wire layer discards
//!   messages until Sync.
//! * [`Session::sync`]: `end_implicit_block()`, `finish_command()` (commit if the transaction is still
//!   `Started` and no error happened; with `error_since_sync` it was already aborted), clear
//!   `error_since_sync`/`pipelining`, drop the unnamed portal if finished, return `txn_status()`. A commit
//!   error is returned as `Err` (the wire layer sends ErrorResponse before ReadyForQuery).
//!
//! ## Parse
//! `prepare_statement(name, query, declared types from OIDs (0 = unspecified), from_sql=false)`.
//! A named statement that already exists: 42P05 `prepared statement "x" already exists`; the unnamed statement
//! is replaced. Transaction-control statements can be prepared. An empty query is allowed (EmptyQueryResponse at
//! Execute).
//! ## Bind
//! Look up the statement (26000 `prepared statement "x" does not exist`). Parameter count mismatch 08P01
//! `bind message supplies {n} parameters, but prepared statement "{name}" requires {m}`. Parameter format
//! codes: empty = all text, one = all, else one per parameter (mismatch 08P01 `bind message has {a}
//! parameter formats but {b} parameters`). Decode each parameter with `decode_param` (text: `io::input`
//! with the parameter type, error 22P02 etc.; binary: `io::recv`). Result formats likewise validated
//! against the column count. Then `open_portal`.
//! ## Describe
//! Statement: `StatementDescription{param_oids, columns}` from the prepared statement (revalidated with
//! `ensure_current`, so a dropped table errors here as in PG). Portal: its `columns`. Unknown names: 26000
//! `prepared statement "x" does not exist` / 34000 `portal "x" does not exist`.
//! ## Execute
//! `run_portal(portal, max_rows)`; unknown portal 34000 `portal "x" does not exist`.
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};

use crate::portal::PortalState;
use crate::prepared::PreparedStatement;
use crate::prepared::missing_statement;
use crate::run_stmt::ParamValues;
use crate::session::Session;
use crate::txn_block::{allowed_in_failed_block, BlockState};
use crate::types::{ColumnInfo, Datum, FormatCode, PortalOutput, StatementDescription, TxnStatus, TypeId};

/// `portal "x" does not exist` (34000).
fn no_portal(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_NAME, format!("portal \"{name}\" does not exist"))
}

/// `bind message supplies {n} parameters, but prepared statement "{name}" requires {m}` (08P01).
fn check_param_count(supplied: usize, required: usize, stmt_name: &str) -> Result<()> {
    if supplied != required {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message supplies {supplied} parameters, but prepared statement \"{stmt_name}\" requires {required}"),
        ));
    }
    Ok(())
}

/// `bind message has {a} parameter formats but {b} parameters` (08P01): zero, one or one-per-parameter.
fn check_param_formats(nformats: usize, nparams: usize) -> Result<()> {
    if nformats > 1 && nformats != nparams {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message has {nformats} parameter formats but {nparams} parameters"),
        ));
    }
    Ok(())
}

/// `bind message has {a} result formats but query has {b} columns` (08P01). Only statements that return
/// rows have a tuple descriptor, so the caller checks `columns` first (PG `PortalSetResultFormat`).
fn check_result_formats(nformats: usize, ncols: usize) -> Result<()> {
    if nformats > 1 && nformats != ncols {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message has {nformats} result formats but query has {ncols} columns"),
        ));
    }
    Ok(())
}

/// Format code of parameter `index`: empty list = all text, one entry = all, else one per parameter.
/// Callers validate the count with [`check_param_formats`] first.
fn param_format(formats: &[FormatCode], index: usize) -> FormatCode {
    if formats.len() <= 1 {
        return formats.first().copied().unwrap_or(FormatCode::Text);
    }
    formats.get(index).copied().unwrap_or(FormatCode::Text)
}

impl Session {
    /// Run one extended-protocol message body: `ensure_txn()` first, and on any error roll back per the
    /// transaction state (`abort_after_error`) and mark `error_since_sync` (module docs). A failure of the
    /// cleanup itself does not replace the original error, as in PG where the first error is reported.
    pub(crate) fn message<T>(&mut self, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let outcome = match self.ensure_txn() {
            Ok(()) => f(self),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(value) => Ok(value),
            Err(err) => {
                let _cleanup = self.abort_after_error(&err);
                self.error_since_sync = true;
                Err(err)
            }
        }
    }

    /// The prepared statement `name` as stored (no revalidation), or 26000.
    fn statement_ref(&self, name: &str) -> Result<&PreparedStatement> {
        self.prepared.get(name).ok_or_else(|| missing_statement(name))
    }

    /// PG `exec_describe_*_message`: a failed block cannot describe a result set.
    fn check_describe_allowed(&self, returns_rows: bool) -> Result<()> {
        if self.block == BlockState::Failed && returns_rows {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        Ok(())
    }

    /// Bind message body (module docs, "Bind").
    pub(crate) fn bind_message(
        &mut self,
        portal: &str,
        statement: &str,
        param_formats: &[FormatCode],
        params: &[Option<Vec<u8>>],
        result_formats: &[FormatCode],
    ) -> Result<()> {
        let (required, exit_stmt) = {
            let ps = self.statement_ref(statement)?;
            (ps.param_types.len(), ps.bound.as_ref().is_some_and(allowed_in_failed_block))
        };
        // PG `exec_bind_message` order: parameter formats, parameter count, failed-block check, portal.
        check_param_formats(param_formats.len(), params.len())?;
        check_param_count(params.len(), required, statement)?;
        if self.block == BlockState::Failed && (!exit_stmt || !params.is_empty()) {
            return Err(PgError::new(
                SqlState::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted, commands ignored until end of transaction block",
            ));
        }
        if !portal.is_empty() && self.name_taken(portal) {
            return Err(PgError::new(SqlState(*b"42P03"), format!("cursor \"{portal}\" already exists")));
        }

        // Revalidate after catalog changes (PG plans the bound statement here), then decode the values.
        let guc_snap = self.plan_cache_guc_snapshot();
        // Refresh `self.env` via the fast catalog-snapshot check so (1) cross-session DDL is always
        // observed on every Bind and (2) `env_guc_epoch` is populated for named prepared statements,
        // avoiding double `ensure_current()` + `refresh_env()` + `PreparedStatement::clone()`.
        let is_query_raw = self
            .prepared
            .get(statement)
            .is_some_and(|ps| ps.raw.is_some() && ps.bound.as_ref().is_some_and(|b| b.starts_query()));
        if is_query_raw && self.block != BlockState::Failed {
            if let Some(txn) = self.txn.as_mut() {
                txn.begin_statement()?;
            }
            let _ = self.fast_refresh_env(guc_snap.planner_guc_epoch)?;
        }
        let fast_current = self.prepared_is_current_with_guc(statement, &guc_snap);
        let (param_types, col_len, cached_sql) = if fast_current {
            let ps = self.statement_ref(statement)?;
            let cached_sql = (statement.is_empty() && ps.generic_plan.is_none() && ps.generic_cost.is_none())
                .then(|| (ps.text.clone(), ps.declared.clone()));
            (ps.param_types.clone(), ps.columns.as_ref().map(Vec::len), cached_sql)
        } else {
            let ps = self.ensure_current(statement)?;
            let cached_sql = (statement.is_empty() && ps.generic_plan.is_none() && ps.generic_cost.is_none())
                .then(|| (ps.text.clone(), ps.declared.clone()));
            (ps.param_types, ps.columns.as_ref().map(Vec::len), cached_sql)
        };
        if !fast_current {
            check_param_count(params.len(), param_types.len(), statement)?;
        }
        let mut values: Vec<Datum> = Vec::with_capacity(params.len());
        for (index, (ty, bytes)) in param_types.iter().zip(params.iter()).enumerate() {
            let format = param_format(param_formats, index);
            let decoded = self.decode_param(*ty, bytes.as_deref(), format);
            let checked = decoded.and_then(|value| self.check_param_domains(*ty, &value).map(|()| value));
            let value = checked.map_err(|mut error| {
                if pgarbor_types::io::is_unread_binary(&error) {
                    error.message = format!("incorrect binary data format in bind parameter {}", index + 1);
                }
                let text = bytes.as_deref().filter(|_| format == FormatCode::Text);
                self.parameter_context(error, portal, index, text)
            })?;
            values.push(value);
        }
        if let Some(ncols) = col_len {
            check_result_formats(result_formats.len(), ncols)?;
        }
        let custom_cost_before = cached_sql
            .as_ref()
            .and_then(|_| self.prepared.get(statement))
            .map(|ps| (ps.custom_plans, ps.total_custom_cost));
        let res = self.open_portal_with_guc(
            portal,
            statement,
            ParamValues { types: param_types, values },
            result_formats.to_vec(),
            Some(&guc_snap),
        );
        if res.is_ok()
            && let Some((sql, declared)) = cached_sql {
                if let Some((prev_n, prev_cost)) = custom_cost_before
                    && let Some(ps) = self.prepared.get(statement)
                        && ps.custom_plans > prev_n {
                            self.record_extended_custom_plan(
                                &sql,
                                &declared,
                                ps.total_custom_cost - prev_cost,
                            );
                        }
                self.maybe_populate_extended_generic_plan(&sql, &declared, &guc_snap);
            }
        res
    }

    /// PG `bind_param_error_callback`: name the parameter whose value was rejected. A text value is
    /// shown cut to `log_parameter_max_length_on_error` bytes (default 0: only "..."; -1: in full).
    fn parameter_context(&self, error: PgError, portal: &str, index: usize, text: Option<&[u8]>) -> PgError {
        let subject = if portal.is_empty() { "unnamed portal".to_string() } else { format!("portal \"{portal}\"") };
        let number = index + 1;
        let line = match text.and_then(|bytes| self.text_codec().ok()?.decode(bytes).ok()).as_deref() {
            Some(value) => {
                // SHOW prints the setting with a unit (`1kB`). If it cannot be read, show nothing
                // of the value rather than all of it.
                let limit = crate::guc_derive::int_setting(&self.guc, "log_parameter_max_length_on_error").unwrap_or(0);
                format!("{subject} parameter ${number} = {}", quoted_parameter(value, limit))
            }
            None => format!("{subject} parameter ${number}"),
        };
        error.with_context_line(line)
    }

    /// Parse message.
    pub fn parse(&mut self, name: &str, query: &str, param_oids: &[Oid]) -> Result<()> {
        stack::deep(|| self.parse_deep(name, query, param_oids))
    }

    fn parse_deep(&mut self, name: &str, query: &str, param_oids: &[Oid]) -> Result<()> {
        self.message(|s: &mut Session| {
            if !name.is_empty() && s.prepared.get(name).is_some() {
                return Err(PgError::new(
                    SqlState::DUPLICATE_PREPARED_STATEMENT,
                    format!("prepared statement \"{name}\" already exists"),
                ));
            }
            let declared: Vec<TypeId> = param_oids.iter().map(|&oid| TypeId::of(oid)).collect();
            let (name, query) = (s.database_text(name)?, s.database_text(query)?);
            if name.is_empty() {
                if s.try_restore_cached_extended(&query, &declared)? {
                    return Ok(());
                }
                let notices_before = s.pending_notices.len();
                s.prepare_statement(&name, &query, &declared, false)?;
                s.record_plan_cache_miss();
                if s.pending_notices.len() == notices_before {
                    s.maybe_cache_extended_unnamed(&query, &declared);
                }
                return Ok(());
            }
            s.prepare_statement(&name, &query, &declared, false)
        })
    }

    /// Bind message. `params[i] == None` is SQL NULL.
    pub fn bind(
        &mut self,
        portal: &str,
        statement: &str,
        param_formats: &[FormatCode],
        params: &[Option<Vec<u8>>],
        result_formats: &[FormatCode],
    ) -> Result<()> {
        stack::deep(|| {
            self.message(|s: &mut Session| s.bind_message(portal, statement, param_formats, params, result_formats))
        })
    }

    /// Describe statement.
    pub fn describe_statement(&mut self, name: &str) -> Result<StatementDescription> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                let returns_rows = s.statement_ref(name)?.columns.is_some();
                s.check_describe_allowed(returns_rows)?;
                let ps = s.ensure_current(name)?;
                let param_oids: Vec<Oid> = ps.param_types.iter().map(|t| t.oid).collect();
                let columns: Option<Vec<ColumnInfo>> = ps.columns;
                Ok(StatementDescription { param_oids, columns })
            })
        })
    }

    /// Describe portal: `None` = NoData.
    pub fn describe_portal(&mut self, name: &str) -> Result<Option<Vec<ColumnInfo>>> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                // A cursor made by DECLARE is a portal too (libpq describes it by name).
                let columns = match s.portals.get(name) {
                    Some(portal) => portal.columns.clone(),
                    None => Some(s.cursor_columns(name)?.ok_or_else(|| no_portal(name))?),
                };
                s.check_describe_allowed(columns.is_some())?;
                Ok(columns)
            })
        })
    }

    /// Execute message (`max_rows == 0` = no limit).
    pub fn execute(&mut self, portal: &str, max_rows: u32) -> Result<PortalOutput> {
        stack::deep(|| self.execute_deep(portal, max_rows))
    }

    fn execute_deep(&mut self, portal: &str, max_rows: u32) -> Result<PortalOutput> {
        self.message(|s: &mut Session| {
            let pgss = crate::pg_stat_statements::global();
            let pgss_enabled = pgss.is_enabled();
            let stmt_log = s.stmt_log_config();
            let txn_sampled = s.txn_sampled.get();
            let log_active = stmt_log.is_active() || txn_sampled;
            let need_text = pgss_enabled || log_active;
            let query_text = match s.portals.get(portal) {
                Some(bound) => {
                    // PG `exec_execute_message`: a failed block runs only the statements that leave it.
                    if let Some(statement) = bound.statement.as_ref() {
                        s.check_statement_allowed(statement)?;
                    } else if bound.cursor.is_some() && s.block == BlockState::Failed {
                        // No cursor command leaves the block, even one whose portal has already run.
                        return Err(pgarbor_core::error::in_failed_transaction());
                    }
                    if need_text { bound.text.clone() } else { String::new() }
                }
                None if s.has_declared_cursor(portal) => {
                    // A portal created by SQL DECLARE never exits a failed transaction block.
                    if s.block == BlockState::Failed {
                        return Err(pgarbor_core::error::in_failed_transaction());
                    }
                    if need_text { s.declared_cursor_text(portal).unwrap_or_default() } else { String::new() }
                }
                None => return Err(no_portal(portal)),
            };
            let params_detail = if log_active && stmt_log.might_log_statement(txn_sampled) {
                s.portals.get(portal).and_then(|p| s.format_portal_params(p, stmt_log.parameter_max_length))
            } else {
                None
            };
            let logged_stmt = stmt_log.log_before_text_with_params(&s.db, &query_text, params_detail.as_deref());
            let track = (pgss_enabled && !query_text.is_empty())
                || stmt_log.needs_timer()
                || stmt_log.log_executor_stats
                || stmt_log.log_statement_stats
                || txn_sampled;
            let started = track.then(pgarbor_common::time::Instant::now);
            let mut output = s.run_portal(portal, max_rows)?;
            if let Some(t0) = started {
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if stmt_log.log_executor_stats {
                    stmt_log.log_phase_stats(&s.db, "EXECUTOR STATISTICS", elapsed_ms);
                }
                if stmt_log.log_statement_stats {
                    stmt_log.log_phase_stats(&s.db, "QUERY STATISTICS", elapsed_ms);
                }
                if pgss_enabled && !query_text.is_empty() {
                    let qid = crate::query_id::query_id(&query_text);
                    let rows = output.rows.len() as i64;
                    let key = crate::pg_stat_statements::PgssKey {
                        userid: s.user_oid,
                        dbid: s.database_oid,
                        queryid: qid,
                        toplevel: true,
                    };
                    pgss.record_exec(key, &query_text, elapsed_ms, rows);
                }
                let event = crate::stmt_log::StmtLogEvent {
                    elapsed_ms,
                    sql: &query_text,
                    already_logged: logged_stmt,
                    txn_sampled,
                    params_detail: params_detail.as_deref(),
                };
                stmt_log.log_after(&s.db, event, &s.log_rng);
            }
            s.filter_client_notices(&mut output.notices);
            // PG pipelining: after the first Execute the implicit transaction lasts until Sync.
            if s.block == BlockState::Started {
                s.begin_implicit_block();
                s.pipelining = true;
            }
            Ok(output)
        })
    }

    /// Close statement (missing = Ok).
    pub fn close_statement(&mut self, name: &str) -> Result<()> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                let _removed = s.prepared.remove(name);
                Ok(())
            })
        })
    }

    /// Close portal (missing = Ok).
    pub fn close_portal(&mut self, name: &str) -> Result<()> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                if s.portals.remove(name).is_none() {
                    s.close_cursor_if_open(name)?;
                }
                Ok(())
            })
        })
    }

    /// Sync message.
    pub fn sync(&mut self) -> Result<TxnStatus> {
        stack::deep(|| self.sync_deep())
    }

    fn sync_deep(&mut self) -> Result<TxnStatus> {
        self.end_implicit_block();
        // After an error the transaction was already aborted by `abort_after_error`; otherwise an
        // implicit transaction still `Started` is committed here (PG `finish_xact_command`).
        let commit = if self.error_since_sync { Ok(()) } else { self.finish_command().map(|_| ()) };
        self.error_since_sync = false;
        self.pipelining = false;
        let unnamed_done = self.portals.get("").is_some_and(|p| matches!(p.state, PortalState::Done { .. }));
        if unnamed_done {
            let _removed = self.portals.remove("");
        }
        commit?;
        Ok(self.txn_status())
    }

    /// Format bound portal parameters for statement logging (`DETAIL:  parameters: $1 = ...`),
    /// respecting `log_parameter_max_length` (-1 = full, 0 = omit line per PG `BuildParamLogString`).
    pub(crate) fn format_portal_params(&self, portal: &crate::portal::Portal, limit: i64) -> Option<String> {
        if portal.params.values.is_empty() || limit == 0 {
            return None;
        }
        let mut parts = Vec::with_capacity(portal.params.values.len());
        for (i, (ty, val)) in portal.params.types.iter().zip(portal.params.values.iter()).enumerate() {
            let formatted = if val.is_null() {
                "NULL".to_string()
            } else {
                let text = self
                    .encode_value(*ty, val, FormatCode::Text)
                    .ok()
                    .flatten()
                    .and_then(|bytes| self.text_codec().ok()?.decode(&bytes).ok().map(std::borrow::Cow::into_owned));
                match text {
                    Some(s) => sanitize_log_controls(&quoted_parameter(&s, limit)),
                    None => "...".to_string(),
                }
            };
            parts.push(format!("${} = {formatted}", i + 1));
        }
        Some(parts.join(", "))
    }

    /// True after an error until the next `sync` (the wire layer skips messages meanwhile).
    pub fn in_error_state(&self) -> bool {
        self.error_since_sync
    }
}

/// Replace ASCII control characters, bidi/format overrides, and line breaks so bound parameters
/// cannot forge server log lines when emitted under `DETAIL:  parameters:`.
fn sanitize_log_controls(s: &str) -> String {
    if !s.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') => {
                out.push('?');
            }
            c => out.push(c),
        }
    }
    out
}

/// `appendStringInfoStringQuoted`: single quotes doubled, "..." after a value cut at `limit` bytes.
/// `None` or a negative limit keeps the whole value.
pub(crate) fn quoted_parameter(value: &str, limit: i64) -> String {
    // A negative limit (-1) means the whole value.
    let limit = usize::try_from(limit).unwrap_or(value.len());
    let mut end = limit.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let ellipsis = if end < value.len() { "..." } else { "" };
    format!("'{}{ellipsis}'", value[..end].replace('\'', "''"))
}

#[path = "extended_cache.rs"]
mod extended_cache;

#[cfg(test)]
#[path = "extended_tests.rs"]
mod tests;
