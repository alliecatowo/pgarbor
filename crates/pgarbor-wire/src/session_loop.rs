//! The per-connection command loop (lease WIR-16). PG: `tcop/postgres.c` `PostgresMain`.
//!
//! [`run`] is entered after ReadyForQuery('I') was sent and returns when the connection ends.
//! `Ok(())` = orderly end (Terminate, EOF, shutdown with FATAL already sent); `Err` = abnormal end
//! (the caller just closes).
//!
//! ## Loop body
//! 1. **Shutdown**: if `shared.is_stopping()`: queue FATAL `57P01` `terminating connection due to
//!    administrator command`, flush, return Ok.
//! 2. **Notifications** (only when idle): `notify_out::deliver(io, session)` when
//!    `session.txn_status() == Idle` and not skipping until Sync.
//! 3. **Poll** `io.poll(Some(notify_out::poll_interval(shared, session)))`:
//!    * `Eof` -> return Ok (client vanished; the caller closes, session rollback happens on drop);
//!    * `TimedOut` -> idle timeouts: track `idle_since` (reset after each message); in an open
//!      transaction block (`InTransaction`/`Failed`) compare against
//!      `idle_in_transaction_session_timeout`; when idle against `idle_session_timeout` (both read with
//!      `session.setting(name)`, SHOW form parsed by [`parse_pg_duration_ms`], `0` = disabled);
//!      expiry sends FATAL `25P03` `terminating connection due to idle-in-transaction timeout` or FATAL
//!      `57P05` `terminating connection due to idle-session timeout` and returns Ok;
//!    * `Ready(msg)` -> step 4.
//!      A decode error (`WireError::Pg`, non-fatal 08P01) is reported with `send_error_cycle`; in the
//!      simple-protocol state it is followed by ReadyForQuery, in extended state it enters
//!      skip-until-Sync. Fatal framing errors propagate.
//! 4. **Dispatch** (`msg`):
//!    * while `ctx.skipping_until_sync` (an extended-protocol error happened): ignore EVERYTHING except
//!      `Sync` and `Terminate` (PG 18.7 `tcop/postgres.c`: `PqMsg_Terminate` clears `ignore_till_sync`);
//!    * `Query(sql)` -> `simple_query::handle`; extended messages `Parse/Bind/Describe/Execute/Close/Sync/
//!      Flush` -> `extended::handle`;
//!    * `Terminate` -> return Ok;
//!    * `CopyData/CopyDone/CopyFail` outside COPY mode -> ignored (PG accepts and ignores them);
//!    * `FunctionCall` -> `function_call::handle` (FunctionCallResponse or ErrorResponse, then
//!      ReadyForQuery);
//!    * `Password` -> FATAL `08P01` `invalid frontend message type 112`.
//! 5. After every Query and every Sync, notifications go out before ReadyForQuery when idle, as PG does
//!    (`notify_out::queue`); `notify_out::deliver` sends those that arrive later.
//!
//! ## Panics
//! A panic inside `Session` code must not take the server down: the connection thread
//! (`connection.rs`) wraps `run` in `catch_unwind`; the client gets FATAL `XX000` `internal error`
//! and the connection closes.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use pgarbor::{FormatCode, Session, TxnStatus};
use pgarbor_common::{PgError, Severity, SqlState};

use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::frontend::Frontend;
use crate::param_report::ParamReporter;
use crate::shared::Shared;
use crate::framing::Polled;
use crate::{extended, function_call, notify_out, result_encode, simple_query};

/// Connection I/O shared with the COPY channel (single-threaded: `Rc<RefCell<..>>`).
pub type SharedIo = Rc<RefCell<ConnIo>>;

/// Mutable protocol state of one connection.
pub struct SessionCtx<'a> {
    pub io: SharedIo,
    pub shared: &'a Shared,
    pub reporter: ParamReporter,
    /// Result formats recorded at Bind, by portal name (Describe portal needs them; `ColumnInfo`
    /// has no format). Entries are overwritten by the next Bind of the same name and removed by
    /// Close portal.
    pub portal_formats: HashMap<String, Vec<FormatCode>>,
    /// An extended-protocol error happened: discard everything until Sync.
    pub skipping_until_sync: bool,
    /// Handle to the COPY channel installed in the session (set at connection start; see `copy.rs`).
    pub copy: Option<crate::copy::CopyHandle>,
    /// The row sink installed in the session (see `row_sink.rs`).
    pub rows: Option<crate::row_sink::SharedRowSink>,
    /// Per-client transaction-boundary pool lease state (`PoolMode::Transaction`).
    pub pool_state: Option<crate::pool::ClientPoolState<crate::pool::PoolSlot>>,
    /// Suppresses forwarding notices to the client socket while running silent pool resets.
    pub suppress_notices: Option<Rc<std::cell::Cell<bool>>>,
    /// Resolved branch id for mid-session quota checks.
    pub branch_id: Option<pgarbor_common::BranchId>,
    /// Last container `commit_seq` checked against `branch_session_check`.
    pub last_quota_commit_seq: u64,
}

impl<'a> SessionCtx<'a> {
    pub fn new(io: SharedIo, shared: &'a Shared, initial_params: &[(String, String)]) -> SessionCtx<'a> {
        SessionCtx {
            io,
            shared,
            reporter: ParamReporter::new(initial_params),
            portal_formats: HashMap::new(),
            skipping_until_sync: false,
            copy: None,
            rows: None,
            pool_state: None,
            suppress_notices: None,
            branch_id: None,
            last_quota_commit_seq: 0,
        }
    }
    /// Finish a command cycle: queue pending `NOTIFY`s before any silent pool reset (`DISCARD ALL`
    /// runs `UNLISTEN *`), run `reset_sql` silently with notices and rows suppressed when returning
    /// to `Idle`, and emit `ParameterStatus` strictly before `ReadyForQuery`.
    pub fn finish_command_cycle(
        &mut self,
        session: &mut Session,
        status: TxnStatus,
        queue_notify: bool,
    ) -> WireResult<()> {
        if queue_notify {
            let mut io = self.io.borrow_mut();
            notify_out::queue(&mut io, session)?;
        }
        if let Some(pool_state) = self.pool_state.as_mut() {
            if pool_state.has_backend() && status == TxnStatus::Idle {
                let reset_sql = pool_state.reset_sql().to_owned();
                if !reset_sql.is_empty() {
                    let post = reset_session_silently(
                        session,
                        &reset_sql,
                        self.suppress_notices.as_deref(),
                        self.rows.clone(),
                        &mut self.portal_formats,
                    )
                    .and_then(|changed| {
                        if session.txn_status() != TxnStatus::Idle {
                            return Err(PgError::new(
                                SqlState::ACTIVE_SQL_TRANSACTION,
                                "pool reset_sql left session in transaction",
                            ));
                        }
                        let codec = session.text_codec()?;
                        Ok((changed, codec))
                    });
                    match post {
                        Ok((changed, codec)) => {
                            if !changed.is_empty() {
                                self.reporter.note_all(&changed);
                            }
                            let mut io = self.io.borrow_mut();
                            if io.codec != codec {
                                io.codec = codec;
                                if let Ok(enc_name) = session.setting("client_encoding") {
                                    self.reporter.note("client_encoding", &enc_name);
                                }
                            }
                            pool_state.release_with_reset(true, false);
                            return result_encode::finish_cycle(&mut io, &mut self.reporter, status);
                        }
                        Err(err) => {
                            pool_state.release_with_reset(false, true);
                            return Err(WireError::Pg(err.with_severity(Severity::Fatal)));
                        }
                    }
                }
                pool_state.on_ready_for_query(TxnStatus::Idle);
            } else {
                pool_state.on_ready_for_query(status);
            }
        }
        let mut io = self.io.borrow_mut();
        result_encode::finish_cycle(&mut io, &mut self.reporter, status)
    }
}

struct NoticeSuppressGuard<'a>(Option<&'a std::cell::Cell<bool>>);

impl<'a> NoticeSuppressGuard<'a> {
    fn new(flag: Option<&'a std::cell::Cell<bool>>) -> Self {
        if let Some(f) = flag {
            f.set(true);
        }
        Self(flag)
    }
}

impl Drop for NoticeSuppressGuard<'_> {
    fn drop(&mut self) {
        if let Some(f) = self.0 {
            f.set(false);
        }
    }
}

struct RowSinkSuppressGuard<'a> {
    session: &'a mut Session,
    restore: Option<crate::row_sink::SharedRowSink>,
}

impl<'a> RowSinkSuppressGuard<'a> {
    fn new(session: &'a mut Session, restore: Option<crate::row_sink::SharedRowSink>) -> Self {
        session.set_row_sink(None);
        Self { session, restore }
    }
}

impl Drop for RowSinkSuppressGuard<'_> {
    fn drop(&mut self) {
        match self.restore.take() {
            Some(sink) => self.session.set_row_sink(Some(sink)),
            None => self.session.set_row_sink(None),
        }
    }
}

fn reset_session_silently(
    session: &mut Session,
    reset_sql: &str,
    suppress_notices: Option<&std::cell::Cell<bool>>,
    restore_rows: Option<crate::row_sink::SharedRowSink>,
    portal_formats: &mut HashMap<String, Vec<FormatCode>>,
) -> Result<Vec<(String, String)>, PgError> {
    let _suppress_notices = NoticeSuppressGuard::new(suppress_notices);
    let _suppress_rows = RowSinkSuppressGuard::new(session, restore_rows);
    portal_formats.clear();
    let result = _suppress_rows.session.simple_query(reset_sql);
    let _ = _suppress_rows.session.take_client_notices();
    let outputs = result?;
    let mut changed = Vec::new();
    for out in outputs {
        changed.extend(out.param_status);
    }
    changed.extend(_suppress_rows.session.take_reported_changes());
    Ok(changed)
}

/// Parse a GUC value in SHOW form into milliseconds: plain integer (`"0"`, `"5000"` = ms) or integer
/// with unit `us|ms|s|min|h|d` (`"5s"` -> 5000, `"1min"` -> 60000, `"1h"`, `"1d"`). Returns 0 for
/// unparsable input (treated as disabled).
pub fn parse_pg_duration_ms(value: &str) -> pgarbor_common::Result<u64> {
    let value = value.trim();
    let split = value.find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len());
    if split == 0 { return Ok(0); }
    let Ok(number) = value[..split].parse::<u64>() else { return Ok(0); };
    let unit = value[split..].trim();
    let multiplier: u64 = match unit {
        "" | "ms" => 1,
        "us" => return Ok(number / 1000),
        "s" => 1_000,
        "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Ok(0),
    };
    Ok(number.checked_mul(multiplier).unwrap_or(0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action { Ignore, Sync, Query, Extended, Terminate, FunctionCall, Password }

fn classify(msg: &Frontend, skipping: bool) -> Action {
    if skipping {
        return match msg {
            Frontend::Sync => Action::Sync,
            Frontend::Terminate => Action::Terminate,
            _ => Action::Ignore,
        };
    }
    match msg {
        Frontend::Query(_) => Action::Query,
        Frontend::Parse { .. } | Frontend::Bind { .. } | Frontend::Describe { .. }
        | Frontend::Execute { .. } | Frontend::Close { .. } | Frontend::Flush => Action::Extended,
        Frontend::Sync => Action::Sync,
        Frontend::Terminate => Action::Terminate,
        Frontend::CopyData(_) | Frontend::CopyDone | Frontend::CopyFail(_) => Action::Ignore,
        Frontend::FunctionCall(_) => Action::FunctionCall,
        Frontend::Password(_) => Action::Password,
    }
}

/// Returns `true` when `exit_on_error` is enabled on `session`.
pub(crate) fn exit_on_error(session: &Session) -> bool {
    session
        .setting("exit_on_error")
        .ok()
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .unwrap_or(false)
}

fn send_fatal(io: &mut ConnIo, reporter: &mut ParamReporter, error: &PgError) -> WireResult<()> {
    match result_encode::send_error_cycle(io, reporter, &[], error, &[]) {
        Ok(()) => io.flush(),
        Err(WireError::Pg(e)) if matches!(e.severity, Severity::Fatal | Severity::Panic) => io.flush(),
        Err(other) => Err(other),
    }
}

/// Returns the configured `client_connection_check_interval` (`Duration::ZERO` when disabled).
fn client_connection_check_interval(session: &Session) -> Duration {
    let ms = session
        .setting("client_connection_check_interval")
        .ok()
        .and_then(|v| parse_pg_duration_ms(&v).ok())
        .unwrap_or(0);
    Duration::from_millis(ms)
}

/// The command loop (module docs).
pub fn run(ctx: &mut SessionCtx<'_>, session: &mut Session) -> WireResult<()> {
    let mut idle_since = Instant::now();
    let mut last_conn_check = Instant::now();
    let mut partial_timeout = false;
    loop {
        if ctx.shared.is_stopping() {
            let error = PgError::new(SqlState::ADMIN_SHUTDOWN, "terminating connection due to administrator command")
                .with_severity(Severity::Fatal);
            let mut io = ctx.io.borrow_mut();
            send_fatal(&mut io, &mut ctx.reporter, &error)?;
            return Ok(());
        }

        let polled = {
            let mut io = ctx.io.borrow_mut();
            let has_buffered = io.has_buffered_input();
            let check_interval = client_connection_check_interval(session);
            if !has_buffered && !check_interval.is_zero() && last_conn_check.elapsed() >= check_interval {
                last_conn_check = Instant::now();
                if io.check_peer_disconnected() {
                    return Ok(());
                }
            }
            // Skip mid-pipeline notification checks/flushes and NotifyHub locks while pipelined
            // frames are already buffered; Sync queues notifications before ReadyForQuery.
            if !has_buffered && !ctx.skipping_until_sync && session.txn_status() == TxnStatus::Idle {
                notify_out::deliver(&mut io, session)?;
            }
            let base_timeout = if has_buffered && !partial_timeout {
                ctx.shared.config.idle_poll.max(Duration::from_millis(1))
            } else {
                notify_out::poll_interval(ctx.shared, session)
            };
            let timeout = if !has_buffered && !check_interval.is_zero() {
                base_timeout.min(check_interval)
            } else {
                base_timeout
            };
            io.poll(Some(timeout))
        };
        match polled {
            Ok(Polled::Eof) => return Ok(()),
            Ok(Polled::TimedOut) => {
                partial_timeout = true;
                let status = session.txn_status();
                let (setting, state, message) = if status != TxnStatus::Idle {
                    ("idle_in_transaction_session_timeout", SqlState(*b"25P03"), "terminating connection due to idle-in-transaction timeout")
                } else {
                    ("idle_session_timeout", SqlState(*b"57P05"), "terminating connection due to idle-session timeout")
                };
                let configured = session.setting(setting).ok().and_then(|v| parse_pg_duration_ms(&v).ok()).unwrap_or(0);
                if configured > 0 && idle_since.elapsed() >= Duration::from_millis(configured) {
                    let err = PgError::new(state, message).with_severity(Severity::Fatal);
                    let mut io = ctx.io.borrow_mut();
                    send_fatal(&mut io, &mut ctx.reporter, &err)?;
                    return Ok(());
                }
                continue;
            }
            Err(WireError::Pg(error)) => {
                if matches!(error.severity, Severity::Fatal | Severity::Panic) {
                    return Err(WireError::Pg(error));
                }
                let error = if ctx.skipping_until_sync { error } else { session.reject_message(error) };
                if exit_on_error(session) {
                    return Err(WireError::Pg(error.with_severity(Severity::Fatal)));
                }
                if let Some(m) = &ctx.shared.config.metrics {
                    m.inc_errors();
                }
                let extended = ctx.skipping_until_sync || ctx.io.borrow().extended;
                // The failed message can have set parameters back.
                let changed = session.take_reported_changes();
                {
                    let mut io = ctx.io.borrow_mut();
                    // `client_encoding` can be one of them.
                    io.codec = session.text_codec()?;
                    result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &error, &changed)?;
                }
                if extended {
                    ctx.skipping_until_sync = true;
                } else {
                    ctx.finish_command_cycle(session, session.txn_status(), false)?;
                }
                continue;
            }
            Err(e) => return Err(e),
            Ok(Polled::Ready(msg)) => {
                partial_timeout = false;
                idle_since = Instant::now();
                let action = classify(&msg, ctx.skipping_until_sync);
                match action {
                    Action::Ignore => continue,
                    Action::Terminate => return Ok(()),
                    Action::Password => {
                        let err = PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid frontend message type 112").with_severity(Severity::Fatal);
                        let mut io = ctx.io.borrow_mut();
                        send_fatal(&mut io, &mut ctx.reporter, &err)?;
                        return Ok(());
                    }
                    Action::Query | Action::Extended | Action::Sync | Action::FunctionCall => {
                        let skip_checkout = matches!(msg, Frontend::Flush)
                            || (action == Action::Sync && ctx.skipping_until_sync);
                        if let Some(pool_state) = ctx.pool_state.as_mut()
                            && !skip_checkout
                            && let Err(pool_err) = pool_state.begin_statement()
                        {
                            let err = pool_err.to_pg_error();
                            if let Some(m) = &ctx.shared.config.metrics { m.inc_errors(); }
                            if matches!(pool_err, crate::pool::PoolError::Closed) {
                                let fatal = err.with_severity(Severity::Fatal);
                                let mut io = ctx.io.borrow_mut();
                                send_fatal(&mut io, &mut ctx.reporter, &fatal)?;
                                return Ok(());
                            }
                            let mut io = ctx.io.borrow_mut();
                            result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &err, &[])?;
                            match action {
                                Action::Extended => ctx.skipping_until_sync = true,
                                Action::Sync => {
                                    ctx.skipping_until_sync = false;
                                    result_encode::finish_cycle(&mut io, &mut ctx.reporter, session.txn_status())?;
                                }
                                _ => result_encode::finish_cycle(&mut io, &mut ctx.reporter, session.txn_status())?,
                            }
                            continue;
                        }
                        match action {
                            Action::Sync => extended::handle(ctx, session, msg)?,
                            Action::Query => {
                                if let Frontend::Query(sql) = msg { simple_query::handle(ctx, session, &sql)?; }
                            }
                            Action::Extended => extended::handle(ctx, session, msg)?,
                            Action::FunctionCall => {
                                if let Frontend::FunctionCall(body) = msg { function_call::handle(ctx, session, &body)?; }
                            }
                            _ => {}
                        }
                        if matches!(action, Action::Query | Action::Sync | Action::FunctionCall)
                            && let (Some(check), Some(branch_id)) =
                                (&ctx.shared.config.branch_session_check, ctx.branch_id.as_ref())
                        {
                            let cur_seq = ctx.shared.db.engine().container().commit_seq().0;
                            if cur_seq > ctx.last_quota_commit_seq {
                                ctx.last_quota_commit_seq = cur_seq;
                                if let Err(quota_err) = check(branch_id) {
                                    if let Some(m) = &ctx.shared.config.metrics {
                                        m.inc_errors();
                                    }
                                    let fatal = quota_err.with_severity(Severity::Fatal);
                                    let mut io = ctx.io.borrow_mut();
                                    send_fatal(&mut io, &mut ctx.reporter, &fatal)?;
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                // Notifications queued during Query/Sync are already sent before ReadyForQuery,
                // and any that arrive afterwards are delivered at the top of the next iteration.
            }
        }
    }
}

#[cfg(test)]
#[path = "session_loop_tests.rs"]
mod tests;
