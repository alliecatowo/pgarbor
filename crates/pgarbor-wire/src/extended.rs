//! Extended Query protocol (lease WIR-12). PG: `tcop/postgres.c` `exec_parse_message`,
//! `exec_bind_message`, `exec_describe_*_message`, `exec_execute_message`, `finish_xact_command`,
//! `protocol.sgml` "Extended Query".
//!
//! [`handle`] processes ONE already-decoded message among `Parse, Bind, Describe, Execute, Close,
//! Sync, Flush`. Responses are queued; they are flushed only at `Sync`, `Flush`, or when the writer
//! auto-flushes (pipelining clients rely on this).
//!
//! | message | session call | queued answer |
//! |---|---|---|
//! | Parse | `session.parse(name, query, &oids)` | `ParseComplete` |
//! | Bind | convert `param_formats`/`result_formats` with `FormatCode::from_i16` (error `08P01 unsupported format code: N`), then `session.bind(portal, statement, &pf, &params, &rf)`; remember `rf` in `ctx.portal_formats[portal]` | `BindComplete` |
//! | Describe `S` | `session.describe_statement(name)` | `ParameterDescription(param_oids)` then `RowDescription` (formats all 0) or `NoData` |
//! | Describe `P` | `session.describe_portal(name)` | `RowDescription` with the formats recorded at Bind (`result_encode::row_fields(cols, &formats)`) or `NoData` |
//! | Execute | `session.execute(portal, max_rows)`; `max_rows <= 0` -> 0 (unlimited) | notices, `DataRow*` (rows are already encoded in the portal's formats), then `CommandComplete{tag}` / `EmptyQueryResponse` / `PortalSuspended`; `param_status` -> reporter |
//! | Close `S` / `P` | `close_statement` / `close_portal` (missing object is NOT an error); `P` also removes `ctx.portal_formats[name]` | `CloseComplete` |
//! | Sync | `session.sync()` | pending ParameterStatus, `ReadyForQuery(status)`, flush; clears `ctx.skipping_until_sync` |
//! | Flush | - | flush only |
//!
//! ## COPY via Execute
//! `COPY ... FROM STDIN / TO STDOUT` executed through a portal uses the same `copy` channel as the
//! simple protocol: after `session.execute(..)` returns call `ctx.copy.finish_statement(ok)` before
//! queueing the portal's CommandComplete.
//!
//! ## Error handling (PG `ignore_till_sync`)
//! When a session call fails with `e` (and for protocol decode errors of these messages):
//! 1. queue `ErrorResponse(e)` (via `result_encode::send_error_cycle`; a FATAL error is flushed and
//!    returned as `Err(WireError::Pg(e))`, closing the connection);
//! 2. set `ctx.skipping_until_sync = true`; send NO ReadyForQuery now;
//! 3. everything up to the next `Sync` is discarded by `session_loop`; `Sync` then goes through the
//!    normal Sync path above (`session.sync()` returns the status; its own error, e.g. a commit
//!    failure, is sent as ErrorResponse before ReadyForQuery).
//!    The session has already rolled the implicit transaction back (`abort_after_error`).
//!
//! ## Format conventions
//! * Bind parameter format list: empty = all text, one = applies to all, else one per parameter
//!   (validated by `session.bind`).
//! * Describe statement ALWAYS reports format 0 for every column (the statement has no portal yet).
//! * Unnamed statement/portal semantics belong to `Session` (replacement, destruction at Sync/commit).
use pgarbor::{FormatCode, PortalStatus, Session};
use pgarbor_common::{PgError, Severity};

use crate::backend::Backend;
use crate::error::{WireError, WireResult};
use crate::frontend::{Frontend, TargetKind};
use crate::result_encode;
use crate::session_loop::SessionCtx;

/// Handle one extended-protocol message (module docs). Any other `Frontend` variant is a
/// programming error and returns `PgError::internal`.
pub fn handle(ctx: &mut SessionCtx<'_>, session: &mut Session, msg: Frontend) -> WireResult<()> {
    match msg {
        Frontend::Parse { name, query, param_oids } => {
            if let Err(e) = session.parse(&name, &query, &param_oids) {
                session.log_error_statement(&e, &query, None);
                return report_error(ctx, session, e);
            }
            send(ctx, Backend::ParseComplete)
        }
        Frontend::Bind { portal, statement, param_formats, params, result_formats } => {
            let pf = match SmallFormats::from_raw(&param_formats) {
                Ok(v) => v,
                Err(e) => {
                    log_prepared_error(session, &statement, &e);
                    return report_error(ctx, session, e);
                }
            };
            let rf = match SmallFormats::from_raw(&result_formats) {
                Ok(v) => v,
                Err(e) => {
                    log_prepared_error(session, &statement, &e);
                    return report_error(ctx, session, e);
                }
            };
            if let Err(e) = session.bind(&portal, &statement, pf.as_slice(), &params, rf.as_slice()) {
                log_prepared_error(session, &statement, &e);
                return report_error(ctx, session, e);
            }
            if rf.is_empty() {
                if !ctx.portal_formats.is_empty() {
                    ctx.portal_formats.remove(&portal);
                }
            } else if let Some(existing) = ctx.portal_formats.get_mut(&portal) {
                existing.clear();
                existing.extend_from_slice(rf.as_slice());
            } else {
                ctx.portal_formats.insert(portal, rf.into_vec());
            }
            send(ctx, Backend::BindComplete)
        }
        Frontend::Describe { kind: TargetKind::Statement, name } => {
            let desc = match session.describe_statement(&name) {
                Ok(v) => v,
                Err(e) => {
                    log_prepared_error(session, &name, &e);
                    return report_error(ctx, session, e);
                }
            };
            let mut io = ctx.io.borrow_mut();
            io.send(&Backend::ParameterDescription(desc.param_oids))?;
            match desc.columns {
                Some(cols) => io.send_row_description(&cols, &[]),
                None => io.send(&Backend::NoData),
            }
        }
        Frontend::Describe { kind: TargetKind::Portal, name } => {
            let portal_sql = session.portal_sql(&name).map(str::to_owned);
            let cols = match session.describe_portal(&name) {
                Ok(v) => v,
                Err(e) => {
                    if let Some(sql) = portal_sql.as_deref() {
                        let params_detail = session.portal_params_detail(&name);
                        session.log_error_statement(&e, sql, params_detail.as_deref());
                    }
                    return report_error(ctx, session, e);
                }
            };
            let mut io = ctx.io.borrow_mut();
            match cols {
                Some(cols) => {
                    let fmts = ctx.portal_formats.get(&name).map(Vec::as_slice).unwrap_or(&[]);
                    io.send_row_description(&cols, fmts)
                }
                None => io.send(&Backend::NoData),
            }
        }
        Frontend::Execute { portal, max_rows } => {
            let before_head = crate::logical_repl::capture_before_head(ctx.shared, session);
            let started = ctx.shared.config.metrics.as_ref().map(|_| std::time::Instant::now());
            let exec_sql = session.portal_sql(&portal).map(str::to_owned);
            let exec_result = session.execute(&portal, if max_rows <= 0 { 0 } else { max_rows as u32 });
            if let Some(m) = &ctx.shared.config.metrics {
                m.inc_queries();
                if let Some(t) = started {
                    m.observe_query_duration(t.elapsed());
                }
            }
            let output = match exec_result {
                Ok(v) => v,
                Err(e) => {
                    if let Some(sql) = exec_sql.as_deref() {
                        let params_detail = session.portal_params_detail(&portal);
                        session.log_error_statement(&e, sql, params_detail.as_deref());
                    }
                    return report_error(ctx, session, e);
                }
            };
            crate::logical_repl::after_sql_statement(ctx.shared, session, before_head, "");
            let codec = session.text_codec()?;
            if !output.param_status.is_empty() {
                ctx.reporter.note_all(&output.param_status);
            }
            // Notices raised while a COPY ran went out with its data; the rest follow CopyDone.
            if let Some(copy) = &ctx.copy {
                copy.finish_statement(true, &ctx.io)?;
            }
            let mut io = ctx.io.borrow_mut();
            if io.codec != codec {
                io.codec = codec;
            }
            if !output.notices.is_empty() {
                result_encode::send_notices(&mut io, &output.notices)?;
            }
            for row in output.rows { io.send(&Backend::DataRow(row))?; }
            match output.status {
                PortalStatus::Suspended => io.send(&Backend::PortalSuspended),
                PortalStatus::Complete { tag } => io.send_command_complete(&tag),
                PortalStatus::Empty => io.send(&Backend::EmptyQueryResponse),
            }
        }
        Frontend::Close { kind, name } => {
            let result = match kind {
                TargetKind::Statement => session.close_statement(&name),
                TargetKind::Portal => session.close_portal(&name),
            };
            if let Err(e) = result { return report_error(ctx, session, e); }
            if kind == TargetKind::Portal && !ctx.portal_formats.is_empty() {
                ctx.portal_formats.remove(&name);
            }
            send(ctx, Backend::CloseComplete)
        }
        Frontend::Sync => {
            let before_head = crate::logical_repl::capture_before_head(ctx.shared, session);
            let result = session.sync();
            let codec = session.text_codec()?;
            let notices = session.take_client_notices();
            let changed = session.take_reported_changes();
            let mut io = ctx.io.borrow_mut();
            if io.codec != codec {
                io.codec = codec;
            }
            // What the commit raised (deferred triggers).
            if !notices.is_empty() {
                result_encode::send_notices(&mut io, &notices)?;
            }
            let status = match result {
                Ok(status) => {
                    if !changed.is_empty() {
                        ctx.reporter.note_all(&changed);
                    }
                    status
                }
                Err(e) => {
                    if e.severity == Severity::Fatal || e.severity == Severity::Panic {
                        ctx.skipping_until_sync = false;
                        return Err(WireError::Pg(e));
                    }
                    if crate::session_loop::exit_on_error(session) {
                        ctx.skipping_until_sync = false;
                        return Err(WireError::Pg(e.with_severity(Severity::Fatal)));
                    }
                    if let Some(m) = &ctx.shared.config.metrics {
                        m.inc_errors();
                    }
                    result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &e, &changed)?;
                    session.txn_status()
                }
            };
            ctx.skipping_until_sync = false;
            if status == pgarbor::TxnStatus::Idle {
                ctx.portal_formats.clear();
            }
            crate::logical_repl::after_sql_statement(ctx.shared, session, before_head, "");
            drop(io);
            ctx.finish_command_cycle(session, status, true)
        }
        Frontend::Flush => ctx.io.borrow_mut().flush(),
        _ => Err(WireError::Pg(PgError::internal("unexpected message passed to extended protocol handler"))),
    }
}

enum SmallFormats {
    Inline { buf: [FormatCode; 8], len: usize },
    Heap(Vec<FormatCode>),
}

impl SmallFormats {
    fn from_raw(raw: &[i16]) -> Result<Self, PgError> {
        if raw.len() <= 8 {
            let mut buf = [FormatCode::Text; 8];
            for (i, &code) in raw.iter().enumerate() {
                buf[i] = FormatCode::from_i16(code)?;
            }
            Ok(SmallFormats::Inline { buf, len: raw.len() })
        } else {
            Ok(SmallFormats::Heap(formats(raw)?))
        }
    }

    fn as_slice(&self) -> &[FormatCode] {
        match self {
            SmallFormats::Inline { buf, len } => &buf[..*len],
            SmallFormats::Heap(v) => v.as_slice(),
        }
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    fn into_vec(self) -> Vec<FormatCode> {
        match self {
            SmallFormats::Inline { buf, len } => buf[..len].to_vec(),
            SmallFormats::Heap(v) => v,
        }
    }
}

fn formats(raw: &[i16]) -> Result<Vec<FormatCode>, PgError> {
    raw.iter().copied().map(FormatCode::from_i16).collect()
}

fn log_prepared_error(session: &Session, name: &str, err: &PgError) {
    if let Some(sql) = session.prepared_statement_sql(name) {
        session.log_error_statement(err, sql, None);
    }
}

fn send(ctx: &mut SessionCtx<'_>, msg: Backend) -> WireResult<()> {
    ctx.io.borrow_mut().send(&msg)
}

/// Report a failed message and skip to Sync. A FATAL error is returned: the connection sends it and closes.
fn report_error(ctx: &mut SessionCtx<'_>, session: &mut Session, err: PgError) -> WireResult<()> {
    // A failed COPY leaves no channel state behind for the next one.
    if let Some(copy) = &ctx.copy {
        copy.finish_statement(false, &ctx.io)?;
    }
    let fatal = matches!(err.severity, Severity::Fatal | Severity::Panic)
        || crate::session_loop::exit_on_error(session);
    if let Some(m) = &ctx.shared.config.metrics
        && !fatal
    {
        m.inc_errors();
    }
    ctx.skipping_until_sync = true;
    let mut io = ctx.io.borrow_mut();
    io.codec = session.text_codec()?;
    let notices = session.take_client_notices();
    if fatal {
        result_encode::send_notices(&mut io, &notices)?;
        return Err(WireError::Pg(if matches!(err.severity, Severity::Fatal | Severity::Panic) {
            err
        } else {
            err.with_severity(Severity::Fatal)
        }));
    }
    result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &notices, &err, &session.take_reported_changes())?;
    match &ctx.copy {
        Some(copy) => copy.check_sync(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_format_codes_and_rejects_unknown_values() {
        assert_eq!(formats(&[]).expect("empty formats"), Vec::<FormatCode>::new());
        assert_eq!(formats(&[0, 1]).expect("valid formats"), vec![FormatCode::Text, FormatCode::Binary]);
        let err = formats(&[2]).expect_err("invalid format code");
        assert_eq!(err.sqlstate.code(), "08P01");
        assert_eq!(err.message, "unsupported format code: 2");
        let small = SmallFormats::from_raw(&[0, 1, 0]).expect("inline formats");
        assert!(matches!(small, SmallFormats::Inline { len: 3, .. }));
        assert_eq!(small.as_slice(), &[FormatCode::Text, FormatCode::Binary, FormatCode::Text]);
        let wide = SmallFormats::from_raw(&[0, 1, 0, 1, 0, 1, 0, 1, 0]).expect("heap formats");
        assert!(matches!(wide, SmallFormats::Heap(_)));
        assert_eq!(wide.into_vec().len(), 9);
    }

    fn read_frames(stream: &mut std::net::TcpStream) -> Vec<(u8, Vec<u8>)> {
        use std::io::Read;
        let mut out = Vec::new();
        loop {
            let mut hdr = [0u8; 5];
            stream.read_exact(&mut hdr).expect("read header");
            let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).expect("read body");
            let tag = hdr[0];
            out.push((tag, body));
            if tag == b'Z' {
                return out;
            }
        }
    }

    fn row_desc_formats(body: &[u8]) -> Vec<i16> {
        let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
        let mut pos = 2;
        let mut formats = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            let end = body[pos..].iter().position(|&b| b == 0).expect("cstr") + pos;
            pos = end + 1 + 16;
            formats.push(i16::from_be_bytes([body[pos], body[pos + 1]]));
            pos += 2;
        }
        formats
    }

    fn setup_ctx() -> (pgarbor::Database, Session, std::sync::Arc<crate::shared::Shared>, std::net::TcpStream, crate::session_loop::SharedIo) {
        use std::cell::RefCell;
        use std::net::{TcpListener, TcpStream};
        use std::rc::Rc;
        use std::time::Duration;
        let db = pgarbor::Database::in_memory().expect("db");
        let cfg = crate::config::ServerConfig::loopback("main");
        let shared = crate::shared::Shared::new(db.clone(), cfg.clone());
        let session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let io = Rc::new(RefCell::new(crate::conn_io::ConnIo::new(crate::transport::Stream::Tcp(server), 1, &cfg).expect("conn_io")));
        (db, session, shared, client, io)
    }

    #[test]
    fn sync_clears_portal_formats_when_idle_and_keeps_them_in_txn() {
        let (_db, mut session, shared, mut client, io) = setup_ctx();
        let mut ctx = SessionCtx::new(io, &shared, &[]);
        session.simple_query("BEGIN").expect("begin");

        handle(&mut ctx, &mut session, Frontend::Parse { name: "sp".into(), query: "SELECT 1::int4 AS a".into(), param_oids: vec![] }).expect("parse");
        handle(&mut ctx, &mut session, Frontend::Bind { portal: "p".into(), statement: "sp".into(), param_formats: vec![], params: vec![], result_formats: vec![1] }).expect("bind");
        handle(&mut ctx, &mut session, Frontend::Describe { kind: TargetKind::Portal, name: "p".into() }).expect("describe");
        handle(&mut ctx, &mut session, Frontend::Sync).expect("sync");

        let frames = read_frames(&mut client);
        let desc = frames.iter().find(|(t, _)| *t == b'T').expect("rowdesc");
        assert_eq!(row_desc_formats(&desc.1), vec![1]);
        assert!(ctx.portal_formats.contains_key("p"), "named portal format must persist while in transaction");

        // Roll back via extended protocol; returning to Idle must clear stale portal formats.
        handle(&mut ctx, &mut session, Frontend::Parse { name: String::new(), query: "ROLLBACK".into(), param_oids: vec![] }).expect("parse rollback");
        handle(&mut ctx, &mut session, Frontend::Bind { portal: String::new(), statement: String::new(), param_formats: vec![], params: vec![], result_formats: vec![] }).expect("bind rollback");
        handle(&mut ctx, &mut session, Frontend::Execute { portal: String::new(), max_rows: 0 }).expect("exec rollback");
        handle(&mut ctx, &mut session, Frontend::Sync).expect("sync rollback");
        let _ = read_frames(&mut client);
        assert!(ctx.portal_formats.is_empty(), "Idle Sync must clear portal_formats");

        session.simple_query("BEGIN; DECLARE p CURSOR FOR SELECT 1::int4 AS a;").expect("declare cursor");
        handle(&mut ctx, &mut session, Frontend::Describe { kind: TargetKind::Portal, name: "p".into() }).expect("describe cursor");
        handle(&mut ctx, &mut session, Frontend::Sync).expect("sync cursor");
        let frames = read_frames(&mut client);
        let desc = frames.iter().find(|(t, _)| *t == b'T').expect("cursor rowdesc");
        assert_eq!(row_desc_formats(&desc.1), vec![0]);
    }

    #[test]
    fn sync_error_supersedes_rolled_back_param_status() {
        let (_db, mut session, shared, mut client, io) = setup_ctx();
        let mut ctx = SessionCtx::new(io, &shared, &[("application_name".into(), "before_sync_err".into())]);
        session.simple_query("SET application_name = 'before_sync_err'").expect("set");
        let _ = session.take_reported_changes();
        session.simple_query("CREATE TABLE fk_p (id int PRIMARY KEY); CREATE TABLE fk_c (p int REFERENCES fk_p DEFERRABLE INITIALLY DEFERRED);").expect("ddl");

        handle(&mut ctx, &mut session, Frontend::Parse { name: "s1".into(), query: "SET application_name = 'inside_pipe'".into(), param_oids: vec![] }).expect("p1");
        handle(&mut ctx, &mut session, Frontend::Bind { portal: String::new(), statement: "s1".into(), param_formats: vec![], params: vec![], result_formats: vec![] }).expect("b1");
        handle(&mut ctx, &mut session, Frontend::Execute { portal: String::new(), max_rows: 0 }).expect("e1");
        handle(&mut ctx, &mut session, Frontend::Parse { name: "s2".into(), query: "INSERT INTO fk_c VALUES (999)".into(), param_oids: vec![] }).expect("p2");
        handle(&mut ctx, &mut session, Frontend::Bind { portal: String::new(), statement: "s2".into(), param_formats: vec![], params: vec![], result_formats: vec![] }).expect("b2");
        handle(&mut ctx, &mut session, Frontend::Execute { portal: String::new(), max_rows: 0 }).expect("e2");
        handle(&mut ctx, &mut session, Frontend::Sync).expect("sync");

        let frames = read_frames(&mut client);
        assert!(frames.iter().any(|(t, b)| *t == b'E' && b.windows(6).any(|w| w == b"C23503")), "expected 23503 error: {frames:?}");
        assert!(!frames.iter().any(|(t, _)| *t == b'S'), "rolled-back application_name must not be emitted: {frames:?}");
        assert_eq!(frames.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));

        // Follow-up command must not emit a stranded ParameterStatus either.
        handle(&mut ctx, &mut session, Frontend::Parse { name: String::new(), query: "SHOW application_name".into(), param_oids: vec![] }).expect("p3");
        handle(&mut ctx, &mut session, Frontend::Bind { portal: String::new(), statement: String::new(), param_formats: vec![], params: vec![], result_formats: vec![] }).expect("b3");
        handle(&mut ctx, &mut session, Frontend::Execute { portal: String::new(), max_rows: 0 }).expect("e3");
        handle(&mut ctx, &mut session, Frontend::Sync).expect("sync3");
        let frames = read_frames(&mut client);
        assert!(!frames.iter().any(|(t, _)| *t == b'S'), "no stranded ParameterStatus expected: {frames:?}");
        let row = frames.iter().find(|(t, _)| *t == b'D').expect("show row");
        assert!(row.1.ends_with(b"before_sync_err"), "expected reverted app name: {:?}", row.1);
    }

    #[test]
    fn execute_commit_triggers_on_commit_before_sync() {
        use std::cell::RefCell;
        use std::net::{TcpListener, TcpStream};
        use std::rc::Rc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let seen = Arc::new(AtomicU64::new(0));
        let seen_cb = Arc::clone(&seen);
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::config::ServerConfig::loopback("main");
        cfg.on_commit = Some(Arc::new(move |seq| {
            seen_cb.store(seq, Ordering::SeqCst);
        }));
        let shared = crate::shared::Shared::new(db.clone(), cfg.clone());
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_read_timeout(Some(Duration::from_secs(2))).ok();
        let io = Rc::new(RefCell::new(crate::conn_io::ConnIo::new(crate::transport::Stream::Tcp(server), 1, &cfg).expect("conn_io")));
        let mut ctx = SessionCtx::new(io, &shared, &[]);

        for sql in ["BEGIN", "CREATE TABLE ext_commit_t (id int)", "COMMIT"] {
            handle(&mut ctx, &mut session, Frontend::Parse { name: String::new(), query: sql.into(), param_oids: vec![] }).expect("parse");
            handle(&mut ctx, &mut session, Frontend::Bind { portal: String::new(), statement: String::new(), param_formats: vec![], params: vec![], result_formats: vec![] }).expect("bind");
            handle(&mut ctx, &mut session, Frontend::Execute { portal: String::new(), max_rows: 0 }).expect("execute");
        }
        assert!(seen.load(Ordering::SeqCst) > 0, "COMMIT via Execute must notify on_commit before Sync");
    }
}
