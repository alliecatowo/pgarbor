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

fn send_fatal(io: &mut ConnIo, reporter: &mut ParamReporter, error: &PgError) -> WireResult<()> {
    match result_encode::send_error_cycle(io, reporter, &[], error, &[]) {
        Ok(()) => io.flush(),
        Err(WireError::Pg(e)) if matches!(e.severity, Severity::Fatal | Severity::Panic) => io.flush(),
        Err(other) => Err(other),
    }
}

/// The command loop (module docs).
pub fn run(ctx: &mut SessionCtx<'_>, session: &mut Session) -> WireResult<()> {
    let mut idle_since = Instant::now();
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
            // Skip mid-pipeline notification checks/flushes and NotifyHub locks while pipelined
            // frames are already buffered; Sync queues notifications before ReadyForQuery.
            if !has_buffered && !ctx.skipping_until_sync && session.txn_status() == TxnStatus::Idle {
                notify_out::deliver(&mut io, session)?;
            }
            let timeout = if has_buffered && !partial_timeout {
                ctx.shared.config.idle_poll.max(Duration::from_millis(1))
            } else {
                notify_out::poll_interval(ctx.shared, session)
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
                if let Some(m) = &ctx.shared.config.metrics {
                    m.inc_errors();
                }
                let extended = ctx.skipping_until_sync || ctx.io.borrow().extended;
                let error = if ctx.skipping_until_sync { error } else { session.reject_message(error) };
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
mod tests {
    use super::*;

    #[test]
    fn duration_values() {
        for (input, expected) in [("0", 0), ("5000", 5000), ("5s", 5000), ("1min", 60_000),
            ("250ms", 250), ("1h", 3_600_000), ("1d", 86_400_000), ("garbage", 0)] {
            assert_eq!(parse_pg_duration_ms(input).ok(), Some(expected));
        }
    }

    #[test]
    fn dispatch_table_and_skip_until_sync() {
        let cases = [
            (Frontend::Query(String::new()), Action::Query),
            (Frontend::Parse { name: String::new(), query: String::new(), param_oids: vec![] }, Action::Extended),
            (Frontend::Bind { portal: String::new(), statement: String::new(), param_formats: vec![], params: vec![], result_formats: vec![] }, Action::Extended),
            (Frontend::Execute { portal: String::new(), max_rows: 0 }, Action::Extended),
            (Frontend::Describe { kind: crate::frontend::TargetKind::Statement, name: String::new() }, Action::Extended),
            (Frontend::Close { kind: crate::frontend::TargetKind::Portal, name: String::new() }, Action::Extended),
            (Frontend::Sync, Action::Sync), (Frontend::Flush, Action::Extended),
            (Frontend::Terminate, Action::Terminate), (Frontend::CopyData(vec![]), Action::Ignore),
            (Frontend::CopyDone, Action::Ignore), (Frontend::CopyFail(String::new()), Action::Ignore),
            (Frontend::FunctionCall(vec![]), Action::FunctionCall), (Frontend::Password(vec![]), Action::Password),
        ];
        for (msg, expected) in cases {
            assert_eq!(classify(&msg, false), expected);
            let skip_expected = match expected {
                Action::Sync => Action::Sync,
                Action::Terminate => Action::Terminate,
                _ => Action::Ignore,
            };
            assert_eq!(classify(&msg, true), skip_expected);
        }
    }

    #[test]
    fn pipelined_parse_bind_execute_sync_flushes_once_at_sync() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        fn push_frame(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
            buf.push(tag);
            buf.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
            buf.extend_from_slice(body);
        }

        let db = pgarbor::Database::in_memory().expect("db");
        let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
        let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
        io.codec = session.text_codec().expect("codec");
        let initial = session.startup_param_status().expect("startup params");
        let shared_io = Rc::new(RefCell::new(io));
        let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);

        let mut burst = Vec::new();
        push_frame(&mut burst, b'P', b"\0SELECT 1\0\0\0");
        push_frame(&mut burst, b'B', b"\0\0\0\0\0\0\0\0");
        push_frame(&mut burst, b'E', b"\0\0\0\0\0");
        push_frame(&mut burst, b'S', b"");
        push_frame(&mut burst, b'X', b"");
        client.write_all(&burst).expect("write burst");

        run(&mut ctx, &mut session).expect("run");
        session.close();
        drop(ctx);
        drop(shared_io);

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("read");
        // ParseComplete('1'), BindComplete('2'), DataRow('D'), CommandComplete('C'), ReadyForQuery('Z')
        let mut tags = Vec::new();
        let mut pos = 0;
        while pos < resp.len() {
            tags.push(resp[pos]);
            let len = u32::from_be_bytes(resp[pos + 1..pos + 5].try_into().expect("len")) as usize;
            pos += 1 + len;
        }
        assert_eq!(tags, vec![b'1', b'2', b'D', b'C', b'Z']);
    }

    fn push_frame(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
        buf.push(tag);
        buf.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        buf.extend_from_slice(body);
    }

    fn parse_frames(buf: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < buf.len() {
            let len = u32::from_be_bytes(buf[pos + 1..pos + 5].try_into().expect("len")) as usize;
            out.push((buf[pos], buf[pos + 5..pos + 1 + len].to_vec()));
            pos += 1 + len;
        }
        out
    }

    #[test]
    fn tx_pool_reset_syncs_parameter_status_and_codec() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: Duration::from_millis(200),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
        let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
        io.codec = session.text_codec().expect("codec");
        let initial = session.startup_param_status().expect("startup params");
        let shared_io = Rc::new(RefCell::new(io));
        let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
        ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool));

        let mut req = Vec::new();
        // First cycle enters a txn so LATIN1 is actually reported to the client before Z('T').
        push_frame(&mut req, b'Q', b"BEGIN; SET client_encoding = 'LATIN1'\0");
        // Second cycle commits to Idle, triggering DISCARD ALL which must emit UTF8 strictly before Z('I').
        push_frame(&mut req, b'Q', b"COMMIT\0");
        push_frame(&mut req, b'X', b"");
        client.write_all(&req).expect("write");
        run(&mut ctx, &mut session).expect("run");
        assert_eq!(shared_io.borrow().codec, session.text_codec().expect("utf8 codec"));
        drop(ctx);
        drop(shared_io);

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("read");
        let frames = parse_frames(&resp);
        let ready_idx = frames.iter().position(|(t, b)| *t == b'Z' && b == b"I").expect("ReadyForQuery I");
        let last_enc_idx = frames
            .iter()
            .rposition(|(t, b)| *t == b'S' && b == b"client_encoding\0UTF8\0")
            .expect("reset must emit client_encoding=UTF8");
        assert!(last_enc_idx < ready_idx, "ParameterStatus UTF8 must precede ReadyForQuery('I'): {frames:?}");
    }

    #[test]
    fn tx_pool_reset_select_leaks_zero_rows() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: Duration::from_millis(200),
                reset_sql: "SELECT 'leaked_secret'".into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
        let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
        io.codec = session.text_codec().expect("codec");
        let initial = session.startup_param_status().expect("startup params");
        let shared_io = Rc::new(RefCell::new(io));
        let row_sink = crate::row_sink::install(&mut session, &shared_io);
        let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
        ctx.rows = Some(row_sink);
        ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool));

        let mut req = Vec::new();
        push_frame(&mut req, b'Q', b"SELECT 'visible'\0");
        push_frame(&mut req, b'X', b"");
        client.write_all(&req).expect("write");
        run(&mut ctx, &mut session).expect("run");
        session.close();
        drop(ctx);
        drop(shared_io);

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("read");
        assert!(!resp.windows(13).any(|w| w == b"leaked_secret"), "reset_sql SELECT leaked row bytes");
        let frames = parse_frames(&resp);
        let tags: Vec<u8> = frames.iter().map(|(t, _)| *t).collect();
        assert_eq!(tags, vec![b'T', b'D', b'C', b'Z']);
    }

    #[test]
    fn tx_pool_reset_leaving_in_txn_discards_slot_and_fatals() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        let metrics = Arc::new(crate::metrics::MetricsRegistry::new());
        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: Duration::from_millis(200),
                reset_sql: "BEGIN".into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.metrics = Some(Arc::clone(&metrics));
        let shared = Arc::new(crate::shared::Shared::new(db, cfg));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
        let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
        io.codec = session.text_codec().expect("codec");
        let initial = session.startup_param_status().expect("startup params");
        let shared_io = Rc::new(RefCell::new(io));
        let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
        ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool.clone()));

        let mut req = Vec::new();
        push_frame(&mut req, b'Q', b"SELECT 1\0");
        client.write_all(&req).expect("write");
        let err = run(&mut ctx, &mut session).expect_err("run returns fatal error");
        match err {
            WireError::Pg(pg) => {
                assert_eq!(pg.severity, Severity::Fatal);
                assert_eq!(pg.sqlstate.code(), "25001");
            }
            other => panic!("expected fatal 25001, got {other:?}"),
        }
        drop(ctx);
        drop(shared_io);

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("read");
        assert!(!parse_frames(&resp).iter().any(|(t, b)| *t == b'Z' && b == b"I"), "must not send ReadyForQuery('I')");
        let snap = pool.stats().snapshot();
        assert_eq!(snap.active, 0);
        assert_eq!(snap.idle, 0, "slot must be discarded when reset leaves InTransaction");
        assert_eq!(snap.resets_total, 0);
    }

    #[test]
    fn tx_pool_sync_while_skipping_skips_checkout() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: Duration::from_millis(50),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let _held = pool.acquire().expect("hold only slot");

        let db = pgarbor::Database::in_memory().expect("db");
        let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
        let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
        io.codec = session.text_codec().expect("codec");
        let initial = session.startup_param_status().expect("startup params");
        let shared_io = Rc::new(RefCell::new(io));
        let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
        ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool.clone()));
        ctx.skipping_until_sync = true;

        let mut req = Vec::new();
        push_frame(&mut req, b'S', b"");
        push_frame(&mut req, b'X', b"");
        client.write_all(&req).expect("write");
        run(&mut ctx, &mut session).expect("run");
        assert!(!ctx.skipping_until_sync);
        drop(ctx);
        drop(shared_io);

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("read");
        assert!(!resp.windows(6).any(|w| w == b"C53300"), "Sync while skipping must not checkout");
        assert_eq!(parse_frames(&resp).last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
    }

    #[test]
    fn malformed_non_extended_frame_routes_through_finish_command_cycle() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: Duration::from_millis(200),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
        let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
        io.codec = session.text_codec().expect("codec");
        // Dirty session state so we verify DISCARD ALL runs on malformed non-extended Q frame.
        session.simple_query("SET work_mem = '128MB'").expect("set work_mem");
        let initial = session.startup_param_status().expect("startup params");
        let shared_io = Rc::new(RefCell::new(io));
        let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
        let mut pool_state = crate::pool::ClientPoolState::new(pool.clone());
        pool_state.begin_statement().expect("acquire slot");
        ctx.pool_state = Some(pool_state);

        // Send a malformed Query frame (missing NUL terminator) followed by Terminate.
        let mut req = Vec::new();
        push_frame(&mut req, b'Q', b"SELECT 1");
        push_frame(&mut req, b'X', b"");
        client.write_all(&req).expect("write");
        run(&mut ctx, &mut session).expect("run");

        let snap = pool.stats().snapshot();
        assert_eq!(snap.active, 0, "tx-pool slot must be released after malformed non-extended frame");
        assert_eq!(snap.idle, 1, "tx-pool slot must return to idle");
        assert_eq!(snap.resets_total, 1, "DISCARD ALL must run once");
        assert_ne!(session.setting("work_mem").expect("work_mem"), "128MB");

        drop(ctx);
        drop(shared_io);
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("read");
        let frames = parse_frames(&resp);
        assert!(frames.iter().any(|(t, _)| *t == b'E'), "expected error response: {frames:?}");
        assert_eq!(frames.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
    }
}
