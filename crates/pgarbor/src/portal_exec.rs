//! Portal execution state machine, streaming plan drivers, and planned DML execution.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::{open_plan, PlanStream, Row};
use pgarbor_plan::plan::PlanKind;
use pgarbor_sql::ir::BoundStatement;
use pgarbor_types::{Datum, TypeId};

use super::{column_formats, encode_row_with, no_rows_tag, plan_command, portal_output, status_for, Portal, PortalState};
use crate::guc_derive;
use crate::row_stream::Outlet;
use crate::run_stmt::MAX_CATALOG_ATTEMPTS;
use crate::session::Session;
use crate::types::{ColumnInfo, EncodedRow, PortalOutput, PortalStatus, StatementOutput, StatementResult};

impl Session {
    /// Run one Execute on a portal whose state is taken out of it. On error the portal is left `Done`
    /// with an empty tag (the caller aborts the transaction, which clears portals).
    pub(super) fn advance_with_state(&mut self, portal: &mut Portal, max_rows: u32) -> Result<PortalOutput> {
        let state = std::mem::replace(&mut portal.state, PortalState::Ready);
        match self.advance_portal(portal, state, max_rows) {
            Ok((next, output)) => {
                portal.state = next;
                Ok(output)
            }
            Err(e) => {
                portal.state = PortalState::Done { tag: String::new() };
                Err(e)
            }
        }
    }

    /// The state machine of module docs. Returns the next state and this Execute's output.
    fn advance_portal(
        &mut self,
        portal: &mut Portal,
        state: PortalState,
        max_rows: u32,
    ) -> Result<(PortalState, PortalOutput)> {
        let limit: Option<usize> = if max_rows == 0 { None } else { Some(max_rows as usize) };
        let notices: Vec<PgError> = std::mem::take(&mut self.pending_notices);
        match state {
            // PG `PortalRun`: only a portal that returns rows can be run again, finding none left;
            // any other finished command is done for good (an empty query answers as before).
            PortalState::Done { tag } => {
                if portal.columns.is_none() && !tag.is_empty() {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("portal \"{}\" cannot be run", portal.name),
                    ));
                }
                let output = portal_output(Vec::new(), status_for(&no_rows_tag(&tag)), notices, Vec::new());
                Ok((PortalState::Done { tag }, output))
            }
            PortalState::Buffered { rows, tag } => self.serve_buffered(portal, rows, tag, limit, notices, Vec::new()),
            PortalState::Streaming(stream) => {
                // Its first rows have left: what it meets from here on cannot start it again.
                self.set_output_left(true);
                let out = self.fetch_stream(portal, *stream, limit, notices, Vec::new());
                self.set_output_left(false);
                out
            }
            PortalState::Ready => match (portal.plan.as_ref(), portal.statement.as_ref()) {
                (Some(_), Some(BoundStatement::Query(_))) => self.start_stream(portal, limit, notices),
                (
                    Some(plan),
                    Some(
                        BoundStatement::Insert(_)
                        | BoundStatement::Update(_)
                        | BoundStatement::Delete(_),
                    ),
                ) if !plan.depends_on_role => self.start_planned_dml(portal, limit, notices),
                _ => self.run_once(portal, limit, notices),
            },
        }
    }

    /// Run a query's plan up to the first `limit` rows. Like any other statement of a READ COMMITTED
    /// transaction it starts again, bound to the new catalog, when it had to wait for DDL or finds that
    /// DDL committed after the portal was bound. No row has been sent then.
    fn start_stream(
        &mut self,
        portal: &mut Portal,
        limit: Option<usize>,
        notices: Vec<PgError>,
    ) -> Result<(PortalState, PortalOutput)> {
        let mut attempt = 0;
        self.forget_kept_members();
        let queued = self.pending_notices.len();
        self.rows_left = false;
        self.notices_sent = 0;
        let outcome = loop {
            attempt += 1;
            // Only the last attempt's notices are reported.
            self.pending_notices.truncate(queued);
            let mut raised = notices.clone();
            let run = self
                .open_stream(portal, limit.is_some(), &mut raised)
                .and_then(|stream| self.fetch_stream(portal, stream, limit, raised, Vec::new()));
            match run {
                Err(e)
                    if attempt < MAX_CATALOG_ATTEMPTS
                        && is_catalog_retry(&e)
                        && self.read_committed()
                        && !self.mid_statement_commit
                        && !self.rows_left => {}
                other => break other,
            }
        };
        let limits = guc_derive::wait_limits(&self.guc, pgarbor_common::time::Instant::now())?;
        self.settle_attempts(outcome, &limits)
    }

    /// Execute a planned `INSERT` / `UPDATE` / `DELETE` portal directly from its bound statement
    /// and cached plan, avoiding the full re-bind and re-plan in `run_once` -> `run_statement`.
    /// Falls back to `run_once` if catalog invalidation turns the statement into a rewritten or
    /// non-DML command, and preserves `pg_stat_activity.query_id` clearing when `track_activities`
    /// is off, statement timeouts, catalog retries, notices, and `RETURNING` row suspension.
    fn start_planned_dml(
        &mut self,
        portal: &mut Portal,
        limit: Option<usize>,
        mut notices: Vec<PgError>,
    ) -> Result<(PortalState, PortalOutput)> {
        self.follow_server_settings()?;
        let guc_snap = self.plan_cache_guc_snapshot();
        let limits = guc_snap.wait_limits();
        if self.handle.shared().interrupts.take_memory_log() {
            self.log_memory_contexts();
        }
        let started = pgarbor_common::time::SystemTime::now()
            .duration_since(pgarbor_common::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        let query_id = guc_snap.identifies_queries.then_some(portal.query_id).flatten();
        let max_query_bytes = self.stmt_log_config().track_activity_query_size;
        let activity_text = crate::stmt_log::truncate_utf8_bytes(&portal.text, max_query_bytes);
        {
            let shared = self.handle.shared();
            shared.update_activity(|a| {
                a.query_id = query_id;
                a.state = pgarbor_core::BackendState::Active;
                if a.query != activity_text {
                    a.query.clear();
                    a.query.push_str(activity_text);
                }
                a.query_start_us = Some(started);
                a.state_change_ms = started / 1000;
            });
            shared.interrupts.begin_statement(limits.statement_deadline);
            shared.interrupts.set_log_lock_waits(guc_derive::log_lock_waits(&self.guc).unwrap_or(false));
            shared.interrupts.set_log_lock_failures(self.guc.show("log_lock_failures").ok().and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false));
        }
        if let Some(txn) = self.txn.as_mut() {
            txn.set_limits(limits);
        }
        self.notices_sent = 0;
        self.mid_statement_commit = false;
        self.rows_left = false;
        self.copied = false;
        self.forget_kept_members();
        let queued = self.pending_notices.len();

        let mut attempt = 0u32;
        let mut fallback = false;
        let mut retry_notices = Vec::new();
        let outcome = loop {
            attempt += 1;
            retry_notices.clear();
            self.pending_notices.truncate(queued);
            let run = (|| -> Result<Option<pgarbor_exec::ExecResult>> {
                let txn = self
                    .txn
                    .as_mut()
                    .ok_or_else(|| PgError::internal("portal executed outside a transaction"))?;
                txn.begin_statement()?;
                if !portal.views.is_empty() {
                    self.lock_views(&portal.views)?;
                }
                let env = self.fast_refresh_env(guc_snap.planner_guc_epoch)?;
                if attempt == 1 {
                    let unchanged = portal.bound_with.as_ref().is_some_and(|old| {
                        old.ptr_eq(env.snapshot()) && old.reads_same_partitions(env.snapshot())
                    });
                    if !unchanged {
                        self.replan_portal(portal, &env)?;
                    }
                } else {
                    let Some(raw) = portal.raw.as_ref() else {
                        return Ok(None);
                    };
                    let types = portal.params.types.clone();
                    let (rebound, columns) =
                        self.rebind(&env, raw, types.clone(), portal.from_sql, portal.columns.as_deref())?;
                    let values = Some(portal.params.values.clone()).filter(|v| !v.is_empty());
                    portal.query_id = crate::prepared::statement_query_id(Some(&rebound.statement));
                    portal.plan = Some(self.build_plan(&rebound.statement, types, values)?.plan);
                    portal.statement = Some(rebound.statement);
                    portal.views = rebound.views;
                    portal.columns = columns;
                    portal.bound_with = Some(env.snapshot().clone());
                }
                if !matches!(
                    portal.statement.as_ref(),
                    Some(
                        BoundStatement::Insert(_)
                            | BoundStatement::Update(_)
                            | BoundStatement::Delete(_)
                    )
                ) || portal.plan.as_ref().is_some_and(|p| p.depends_on_role)
                {
                    return Ok(None);
                }
                let stmt = portal
                    .statement
                    .take()
                    .ok_or_else(|| PgError::internal("the portal has no statement"))?;
                let plan = portal
                    .plan
                    .take()
                    .ok_or_else(|| PgError::internal("the portal has no plan"))?;
                let command = plan_command(plan.kind);
                // Move params into `with_exec` without cloning; restore them only if execution
                // requests a catalog retry (portal params are never read again after completion).
                let param_values = std::mem::take(&mut portal.params.values);
                let param_types = std::mem::take(&mut portal.params.types);
                let mut saved_params: Option<(Vec<Datum>, Vec<TypeId>)> = None;
                let mut channel = self.copy_channel.take();
                let exec = self.with_exec(command, &env, param_values, param_types, |cx| {
                    cx.stmt.for_cursor = false;
                    cx.stmt.rule_rows = None;
                    cx.stmt.generic_plan = None;
                    let res = match channel.as_deref_mut() {
                        Some(chan) => pgarbor_exec::execute_with_channel(&stmt, Some(&plan), cx, chan),
                        None => pgarbor_exec::execute_with_channel(
                            &stmt,
                            Some(&plan),
                            cx,
                            &mut pgarbor_exec::execute::NoCopyChannel,
                        ),
                    };
                    if matches!(&res, Err(e) if is_catalog_retry(e)) {
                        saved_params = Some((
                            std::mem::take(&mut cx.se.params),
                            std::mem::take(&mut cx.se.param_types),
                        ));
                    }
                    res
                });
                self.copy_channel = channel;
                portal.statement = Some(stmt);
                portal.plan = Some(plan);
                if let Some((vals, types)) = saved_params {
                    portal.params.values = vals;
                    portal.params.types = types;
                }
                let (exec_result, side) = exec?;
                retry_notices.extend(side.notices);
                Ok(Some(exec_result))
            })();
            match run {
                Ok(Some(exec_result)) => break Ok(exec_result),
                Ok(None) => {
                    fallback = true;
                    break Err(PgError::internal("fallback to run_once"));
                }
                Err(e)
                    if attempt < MAX_CATALOG_ATTEMPTS
                        && is_catalog_retry(&e)
                        && self.read_committed()
                        && !self.mid_statement_commit
                        && !self.rows_left
                        && !self.copied => {}
                Err(e) => break Err(e),
            }
        };

        if let Some(txn) = self.txn.as_mut() {
            txn.unpin_snapshot();
        }
        let finished = pgarbor_common::time::SystemTime::now()
            .duration_since(pgarbor_common::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let state = match &outcome {
            Err(_) if self.block == crate::txn_block::BlockState::InBlock => {
                pgarbor_core::BackendState::IdleInTransactionAborted
            }
            _ => pgarbor_core::BackendState::after_statement(
                self.txn.as_ref().map_or(pgarbor_core::types::TxnState::Idle, |t| t.state()),
            ),
        };
        {
            let shared = self.handle.shared();
            shared.interrupts.end_statement();
            shared.update_activity(|a| {
                a.state = state;
                a.state_change_ms = finished;
                a.wait = None;
            });
        }

        if fallback {
            self.pending_notices.truncate(queued);
            return self.run_once(portal, limit, notices);
        }

        let exec_result = self.settle_attempts(outcome, &limits)?;
        notices.extend(retry_notices);
        notices.append(&mut self.pending_notices);
        let param_status = self.take_reported_changes();
        match exec_result {
            pgarbor_exec::ExecResult::Empty => Ok((
                PortalState::Done { tag: String::new() },
                portal_output(Vec::new(), PortalStatus::Empty, notices, param_status),
            )),
            pgarbor_exec::ExecResult::Command { tag } => {
                let status = status_for(&tag);
                Ok((PortalState::Done { tag }, portal_output(Vec::new(), status, notices, param_status)))
            }
            pgarbor_exec::ExecResult::Rows { rows, tag, .. } => {
                let queue: VecDeque<Row> = rows.into();
                self.serve_buffered(portal, queue, tag, limit, notices, param_status)
            }
        }
    }

    /// The bound plan stays, whatever names mean by now. Only if an object it uses was changed since Bind,
    /// which nothing holds back here, is the statement bound and planned again.
    fn replan_portal(&mut self, portal: &mut Portal, env: &CatalogEnv) -> Result<()> {
        let (Some(raw), Some(plan), Some(old)) = (portal.raw.as_ref(), portal.plan.as_ref(), portal.bound_with.as_ref()) else {
            return Ok(());
        };
        let new = env.snapshot();
        if !crate::plancache::portal_needs_replan(&plan.deps, old, new) {
            return Ok(());
        }
        let types = portal.params.types.clone();
        let (statement, columns) = self.rebind(env, raw, types.clone(), portal.from_sql, portal.columns.as_deref())?;
        let values = Some(portal.params.values.clone()).filter(|values| !values.is_empty());
        portal.plan = Some(self.build_plan(&statement.statement, types, values)?.plan);
        portal.statement = Some(statement.statement);
        portal.columns = columns;
        portal.bound_with = Some(new.clone());
        Ok(())
    }

    /// Start the plan of `portal`. `suspendable`: other statements may run before its last row is read.
    pub(super) fn open_stream(
        &mut self,
        portal: &mut Portal,
        suspendable: bool,
        notices: &mut Vec<PgError>,
    ) -> Result<PlanStream> {
        let txn = self.txn.as_mut().ok_or_else(|| PgError::internal("portal executed outside a transaction"))?;
        txn.begin_statement()?;
        // Bind took no lock that lasts: each execution holds the views to the end of the transaction.
        self.lock_views(&portal.views)?;
        let env = self.refresh_env()?;
        self.replan_portal(portal, &env)?;
        let plan = portal.plan.clone().ok_or_else(|| PgError::internal("the portal has no plan"))?;
        let plan = plan.as_ref();
        let (stream, side) = self.with_exec(
            plan_command(plan.kind),
            &env,
            portal.params.values.clone(),
            portal.params.types.clone(),
            |cx| {
                let mut stream = open_plan(plan, cx)?;
                if suspendable {
                    stream.pin_snapshot(cx)?;
                }
                Ok(stream)
            },
        )?;
        notices.extend(side.notices);
        Ok(stream)
    }

    pub(super) fn set_output_left(&mut self, left: bool) {
        if let Some(txn) = self.txn.as_mut() {
            txn.set_output_left(left);
        }
    }

    pub(super) fn pull_stream(
        &mut self,
        portal: &Portal,
        stream: &mut PlanStream,
        limit: Option<usize>,
        notices: &mut Vec<PgError>,
        outlet: Option<&Rc<RefCell<Outlet>>>,
    ) -> Result<Vec<Row>> {
        let env = self.refresh_env()?;
        let mut queued = outlet.map(|_| std::mem::take(notices)).unwrap_or_default();
        let done = self.with_exec(
            plan_command(stream.kind),
            &env,
            portal.params.values.clone(),
            portal.params.types.clone(),
            |cx| match outlet {
                Some(outlet) if stream.kind == PlanKind::Select => {
                    cx.se.notices.borrow_mut().append(&mut queued);
                    pgarbor_exec::outlet::fetch_through(stream, cx, limit, &crate::row_stream::as_exec(outlet))
                }
                _ => stream.fetch(cx, limit),
            },
        );
        self.rows_left |= outlet.is_some_and(|o| o.borrow().sent);
        let (rows, side) = done?;
        notices.extend(side.notices);
        Ok(rows)
    }

    /// Up to `limit` further rows of a query's portal as values, and whether it has ended: what an
    /// internal session reads. Notices are dropped.
    pub(crate) fn portal_rows(&mut self, name: &str, limit: usize) -> Result<(Vec<Row>, bool)> {
        let mut portal = self.portals.remove(name).ok_or_else(|| PgError::internal("the portal is gone"))?;
        let mut notices = Vec::new();
        let mut stream = match std::mem::replace(&mut portal.state, PortalState::Ready) {
            PortalState::Streaming(stream) => *stream,
            PortalState::Ready => {
                self.open_stream(&mut portal, false, &mut notices)?
            }
            _ => return Err(PgError::internal("the portal does not stream rows")),
        };
        let rows = self.pull_stream(&portal, &mut stream, Some(limit), &mut notices, None)?;
        let done = stream.is_done();
        if !done {
            portal.state = PortalState::Streaming(Box::new(stream));
            self.portals.insert(portal);
        }
        Ok((rows, done))
    }

    /// Pull up to `limit` rows from a running plan (PG `PortalRunSelect`: the portal is at its end only
    /// when fewer rows than requested came back, which `PlanStream::is_done` reports).
    fn fetch_stream(
        &mut self,
        portal: &Portal,
        mut stream: PlanStream,
        limit: Option<usize>,
        mut notices: Vec<PgError>,
        param_status: Vec<(String, String)>,
    ) -> Result<(PortalState, PortalOutput)> {
        let outlet = match portal.columns.as_ref() {
            Some(columns) if self.row_sink.is_some() => self.row_outlet(columns.clone(), &portal.result_formats, false)?,
            _ => None,
        };
        let rows = self.pull_stream(portal, &mut stream, limit, &mut notices, outlet.as_ref())?;
        let left = outlet.map_or(0, |o| o.borrow().rows);
        let encoded = self.encode_portal_rows(portal, &rows)?;
        if stream.is_done() {
            // PG `PortalRunSelect`: a SELECT is tagged with the rows of this Execute only, and running
            // a finished portal again returns none.
            let (tag, done) = match stream.kind {
                PlanKind::Select => (format!("SELECT {}", left + rows.len()), "SELECT 0".to_string()),
                _ => (stream.command_tag(), stream.command_tag()),
            };
            Ok((PortalState::Done { tag: done }, portal_output(encoded, status_for(&tag), notices, param_status)))
        } else {
            Ok((
                PortalState::Streaming(Box::new(stream)),
                portal_output(encoded, PortalStatus::Suspended, notices, param_status),
            ))
        }
    }

    /// Serve up to `limit` buffered rows (PG completion rule: finished only if fewer than `limit` rows
    /// were returned).
    fn serve_buffered(
        &self,
        portal: &Portal,
        mut rows: VecDeque<Row>,
        tag: String,
        limit: Option<usize>,
        notices: Vec<PgError>,
        param_status: Vec<(String, String)>,
    ) -> Result<(PortalState, PortalOutput)> {
        let take = match limit {
            Some(n) => n.min(rows.len()),
            None => rows.len(),
        };
        let chunk: Vec<Row> = rows.drain(..take).collect();
        let encoded = self.encode_portal_rows(portal, &chunk)?;
        let finished = match limit {
            Some(n) => chunk.len() < n,
            None => true,
        };
        if finished {
            let status = status_for(&tag);
            Ok((PortalState::Done { tag }, portal_output(encoded, status, notices, param_status)))
        } else {
            Ok((
                PortalState::Buffered { rows, tag },
                portal_output(encoded, PortalStatus::Suspended, notices, param_status),
            ))
        }
    }

    /// Run a non-streamed statement once through the statement pipeline and buffer its rows.
    fn run_once(
        &mut self,
        portal: &Portal,
        limit: Option<usize>,
        mut notices: Vec<PgError>,
    ) -> Result<(PortalState, PortalOutput)> {
        let out: StatementOutput = match &portal.cursor {
            Some(command) => self.run_cursor_with(command, &portal.params)?,
            None => {
                let Some(raw) = portal.raw.as_ref() else {
                    return Ok((
                        PortalState::Done { tag: String::new() },
                        portal_output(Vec::new(), PortalStatus::Empty, notices, Vec::new()),
                    ));
                };
                // An Execute has no RowDescription to send: what runs here returns its rows whole.
                let sink = self.row_sink.take();
                let run = self.run_statement(raw, &portal.params);
                self.row_sink = sink;
                run?
            }
        };
        notices.extend(out.notices);
        let param_status = out.param_status;
        match out.result {
            StatementResult::Empty => Ok((
                PortalState::Done { tag: String::new() },
                portal_output(Vec::new(), PortalStatus::Empty, notices, param_status),
            )),
            StatementResult::Command { tag } => {
                let status = status_for(&tag);
                Ok((PortalState::Done { tag }, portal_output(Vec::new(), status, notices, param_status)))
            }
            StatementResult::Rows { rows, tag, .. } => {
                let queue: VecDeque<Row> = rows.into();
                self.serve_buffered(portal, queue, tag, limit, notices, param_status)
            }
        }
    }

    /// Encode rows with the portal's columns and result formats. Only the rows of this Execute are
    /// encoded, one I/O context for all of them.
    fn encode_portal_rows(&self, portal: &Portal, rows: &[Row]) -> Result<Vec<EncodedRow>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let columns: &[ColumnInfo] = match portal.columns.as_ref() {
            Some(c) => c.as_slice(),
            None => &[],
        };
        let formats = match portal.columns {
            Some(_) => column_formats(columns.len(), &portal.result_formats)?,
            None => Vec::new(),
        };
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        rows.iter().map(|row| encode_row_with(&ctx, columns, &formats, row)).collect()
    }
}
