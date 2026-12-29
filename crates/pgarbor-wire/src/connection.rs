//! One client connection from accept to close (lease WIR-17). PG: `postmaster/postmaster.c`
//! `BackendInitialize`, `tcop/postgres.c` `PostgresMain` (startup half), `utils/init/postinit.c`.
//!
//! [`serve_connection`] is the panic boundary for one accepted socket. Setup and protocol work are
//! delegated to the startup, authentication, and session-loop modules.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Instant;

use pgarbor::{SessionOptions, TxnStatus};
use pgarbor_common::{PgError, Severity, SqlState};

use crate::backend::Backend;
use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::limits::ConnGuard;
use crate::shared::Shared;
use crate::transport::Stream;

/// Run one connection to completion. `_threads_permit` is released on every return or unwind.
pub fn serve_connection(shared: Arc<Shared>, stream: Stream, _threads_permit: ConnGuard) {
    let conn_id = shared.next_conn_id();
    serve_connection_with_id(shared, stream, _threads_permit, conn_id);
}

/// Run one connection using a pre-allocated connection id so thread names and logs match.
pub(crate) fn serve_connection_with_id(
    shared: Arc<Shared>,
    stream: Stream,
    _threads_permit: ConnGuard,
    conn_id: u64,
) {
    let result = catch_unwind(AssertUnwindSafe(|| run_connection_inner(&shared, stream, conn_id)));
    if let Err(payload) = result {
        if let Some(m) = &shared.config.metrics { m.inc_errors(); }
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&'static str>().copied())
            .unwrap_or("non-string panic payload");
        eprintln!("pgarbor-wire: connection {conn_id} panicked: {message}");
    }
}

struct ActiveConnGuard<'a>(Option<&'a crate::metrics::MetricsRegistry>);

impl<'a> ActiveConnGuard<'a> {
    fn new(metrics: Option<&'a crate::metrics::MetricsRegistry>) -> Self {
        if let Some(m) = metrics { m.inc_active_connections(); }
        Self(metrics)
    }
}

impl Drop for ActiveConnGuard<'_> {
    fn drop(&mut self) {
        if let Some(m) = self.0 { m.dec_active_connections(); }
    }
}

fn inc_error(shared: &Shared) {
    if let Some(m) = &shared.config.metrics { m.inc_errors(); }
}

fn audit_auth(shared: &Shared, event: &str, user: &str, database: &str, branch: &str, peer: &crate::transport::PeerInfo, detail: &str) {
    let Some(audit) = &shared.config.audit_log else { return };
    let client = peer.addr.map_or_else(|| "local".to_owned(), |a| a.to_string());
    let _ = audit.append(crate::audit_log::AuditEvent {
        event: event.to_owned(),
        user: user.to_owned(),
        database: database.to_owned(),
        branch: branch.to_owned(),
        client,
        detail: detail.to_owned(),
    });
}

fn send_fatal(io: &mut ConnIo, error: PgError) {
    let fatal = error.with_severity(Severity::Fatal);
    let _ = io.send(&crate::error_fields::error_message(&fatal));
    let _ = io.flush();
}

fn fatal_state(state: SqlState, message: impl Into<String>) -> PgError {
    PgError::new(state, message).with_severity(Severity::Fatal)
}

fn register_session_branch(
    shared: &Shared,
    conn_id: u64,
    branch: &pgarbor::BranchRef,
    resolved_branch_id: Option<pgarbor_common::BranchId>,
) {
    let reg_branch_name = match branch {
        pgarbor::BranchRef::Name(name) => name.clone(),
        pgarbor::BranchRef::Id(id) => shared
            .db
            .engine()
            .branches()
            .get(&pgarbor::BranchRef::id(*id))
            .map(|r| r.name)
            .unwrap_or_else(|_| shared.config.branch.clone()),
    };
    let reg_branch_id = resolved_branch_id.map(|id| id.to_hyphenated());
    shared.registry.set_session_branch(conn_id, &reg_branch_name, reg_branch_id.as_deref());
}

fn run_replication_session(
    shared_io: &std::rc::Rc<std::cell::RefCell<ConnIo>>,
    shared: &Shared,
    mut session: pgarbor::Session,
    branch: &pgarbor::BranchRef,
    conn_id: u64,
) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        crate::logical_repl::run_walsender(
            std::rc::Rc::clone(shared_io),
            shared,
            &mut session,
            branch,
        )
    }));
    match outcome {
        Ok(Ok(())) | Ok(Err(WireError::Closed | WireError::Io(_))) => {}
        Ok(Err(WireError::Shutdown)) => {
            let error = fatal_state(SqlState(*b"57P01"), "terminating connection due to administrator command");
            if let Ok(mut io) = shared_io.try_borrow_mut() { send_fatal(&mut io, error); }
        }
        Ok(Err(WireError::Pg(error))) => {
            if let Ok(mut io) = shared_io.try_borrow_mut() { send_fatal(&mut io, error); }
        }
        Err(payload) => {
            let message = payload.downcast_ref::<String>().map(String::as_str)
                .or_else(|| payload.downcast_ref::<&'static str>().copied()).unwrap_or("non-string panic payload");
            eprintln!("pgarbor-wire: replication connection {conn_id} panicked: {message}");
            let error = fatal_state(SqlState(*b"XX000"), "internal error");
            if let Ok(mut io) = shared_io.try_borrow_mut() { send_fatal(&mut io, error); }
        }
    }
    session.close();
    if let Ok(mut io) = shared_io.try_borrow_mut() { io.shutdown(); }
}

/// The fallible body of [`serve_connection`] (steps 1-10).
pub fn run_connection(shared: &Arc<Shared>, stream: Stream) -> WireResult<()> {
    let conn_id = shared.next_conn_id();
    run_connection_inner(shared, stream, conn_id)
}

fn run_connection_inner(shared: &Arc<Shared>, stream: Stream, conn_id: u64) -> WireResult<()> {
    let socket = match stream.try_clone() {
        Ok(socket) => socket,
        Err(error) => return Err(WireError::Io(error)),
    };
    let _registry_guard = shared.registry.register(conn_id, socket);
    let deadline = Instant::now() + shared.config.startup_timeout;
    let accepted = crate::tls::accept(stream, &shared.config, deadline)?;
    let mut io = ConnIo::new(accepted.stream, conn_id, &shared.config)?;
    io.reader.prepend(&accepted.prefetched);
    let startup = match crate::startup_flow::negotiate_with_gss(&mut io, shared, deadline, accepted.saw_gss) {
        Ok(crate::startup_flow::Outcome::Proceed(info)) => info,
        Ok(crate::startup_flow::Outcome::CancelHandled | crate::startup_flow::Outcome::Dropped) => {
            io.shutdown();
            return Ok(());
        }
        Err(error) => {
            // Startup negotiation has already reported any protocol error.
            inc_error(shared);
            io.shutdown();
            return Err(error);
        }
    };

    if shared.is_stopping() {
        let error = fatal_state(SqlState(*b"57P03"), "the database system is shutting down");
        send_fatal(&mut io, error);
        io.shutdown();
        return Ok(());
    }
    let _session_permit = match shared.sessions.try_acquire() {
        Some(permit) => permit,
        None => {
            inc_error(shared);
            send_fatal(&mut io, fatal_state(SqlState(*b"53300"), "sorry, too many clients already"));
            io.shutdown();
            return Ok(());
        }
    };
    let _active_metric = ActiveConnGuard::new(shared.config.metrics.as_deref());

    let peer = io.peer().clone();
    let audit_branch = startup.requested_branch.as_deref().unwrap_or(&shared.config.branch);
    if let Err(error) = crate::auth::authenticate(&mut io, shared, &startup, deadline) {
        // Authentication reports its own errors before returning.
        if let Some(m) = &shared.config.metrics {
            m.inc_auth_failures();
            m.inc_errors();
        }
        audit_auth(shared, "auth_failed", &startup.user, &startup.database, audit_branch, &peer, &error.to_string());
        io.shutdown();
        return Err(error);
    }
    audit_auth(shared, "auth_ok", &startup.user, &startup.database, audit_branch, &peer, "ok");

    let local = io.local_addr();
    let user = startup.user.clone();
    let replication_mode = startup.replication;
    let options = SessionOptions {
        user: startup.user,
        database: startup.database,
        application_name: startup.application_name,
        client_addr: peer.client_addr(),
        client_port: peer.client_port().or_else(|| peer.is_unix.then_some(-1)),
        server_addr: local.map(|a| a.ip().to_string()),
        server_port: local.map(|a| i32::from(a.port())),
        cancel_key_len: startup.cancel_key_len,
        startup_gucs: startup.startup_gucs,
        command_line_gucs: startup.command_line_gucs,
        converts_text: true,
    };
    let (branch, resolved_branch_id) = match startup.requested_branch.as_deref() {
        Some(branch_name) => match crate::startup_flow::resolve_routed_branch(shared, branch_name) {
            Ok(id) => (pgarbor::BranchRef::id(id), Some(id)),
            Err(error) => {
                inc_error(shared);
                send_fatal(&mut io, error);
                io.shutdown();
                return Ok(());
            }
        },
        None => (shared.config.branch_ref(), shared.config.branch_id),
    };
    if let (Some(check), Some(id)) = (&shared.config.branch_session_check, resolved_branch_id.as_ref())
        && let Err(error) = check(id)
    {
        inc_error(shared);
        send_fatal(&mut io, error);
        io.shutdown();
        return Ok(());
    }
    let pool_ref = shared.config.pool.as_deref();
    let tx_pooling = pool_ref.is_some_and(|p| p.config().mode == crate::pool::PoolMode::Transaction);
    let _pool_guard = match pool_ref {
        Some(pool) if !tx_pooling || replication_mode == crate::repl_proto::ReplicationMode::Database => {
            match pool.acquire() {
                Ok(guard) => Some(guard),
                Err(err) => {
                    inc_error(shared);
                    send_fatal(&mut io, err.to_pg_error());
                    io.shutdown();
                    return Ok(());
                }
            }
        }
        _ => None,
    };
    let opened = crate::tls::session_stats(io.reader.stream()).and_then(|tls| match tls {
        Some(stats) => shared.db.session_on_tls(&branch, options.clone(), stats),
        None => shared.db.session_on(&branch, options.clone()),
    });
    let mut session = match opened {
        Ok(session) => session,
        Err(error) => {
            inc_error(shared);
            send_fatal(&mut io, error);
            io.shutdown();
            return Ok(());
        }
    };
    register_session_branch(shared, conn_id, &branch, resolved_branch_id);
    if let Some(masking) = &shared.config.masking {
        let branch_name = startup.requested_branch.clone().unwrap_or_else(|| shared.config.branch.clone());
        session.set_masking(Some(pgarbor::MaskConfig {
            registry: (*masking.registry).clone(),
            role: options.user.clone(),
            branch: branch_name,
            salt: masking.salt.clone(),
        }));
    }

    let initial_params = match session.startup_param_status() {
        Ok(params) => params,
        Err(error) => {
            send_fatal(&mut io, error);
            session.close();
            io.shutdown();
            return Ok(());
        }
    };
    io.codec = session.text_codec()?;
    // What the connection itself had to say comes before the parameters, as from PostgreSQL's InitPostgres.
    if let Err(error) = crate::result_encode::send_notices(&mut io, &session.take_client_notices()) {
        session.close();
        io.shutdown();
        return Err(error);
    }
    for (name, value) in &initial_params {
        if let Err(error) = io.send(&Backend::ParameterStatus { name: name.clone(), value: value.clone() }) {
            session.close();
            io.shutdown();
            return Err(error);
        }
    }
    let (pid, secret) = session.backend_key();
    let startup_messages = io.send(&Backend::BackendKeyData { pid, secret })
        .and_then(|_| io.send_ready(TxnStatus::Idle))
        .and_then(|_| io.flush());
    if let Err(error) = startup_messages {
        session.close();
        io.shutdown();
        return Err(error);
    }
    shared.registry.set_session(conn_id, session.cancel_token(), &user);
    if let Err(error) = io.writer.end_on_terminate(session.cancel_token()) {
        session.close();
        io.shutdown();
        return Err(error.into());
    }

    let shared_io = std::rc::Rc::new(std::cell::RefCell::new(io));
    if replication_mode == crate::repl_proto::ReplicationMode::Database {
        run_replication_session(&shared_io, shared, session, &branch, conn_id);
        return Ok(());
    }
    let copy_handle = crate::copy::install(&mut session, &shared_io, shared.config.idle_poll);
    let row_sink = crate::row_sink::install(&mut session, &shared_io);
    let notice_io = shared_io.clone();
    let suppress_notices = std::rc::Rc::new(std::cell::Cell::new(false));
    let suppress_for_sink = std::rc::Rc::clone(&suppress_notices);
    session.set_notice_sink(Some(std::rc::Rc::new(move |notices: Vec<pgarbor::PgError>| {
        if suppress_for_sink.get() {
            return;
        }
        // A broken connection shows up again when the statement's result is sent.
        if let Ok(mut io) = notice_io.try_borrow_mut() {
            let _ = crate::result_encode::send_notices(&mut io, &notices).and_then(|()| io.flush());
        }
    })));
    let mut ctx = crate::session_loop::SessionCtx::new(
        std::rc::Rc::clone(&shared_io), shared, &initial_params,
    );
    ctx.copy = Some(copy_handle);
    ctx.rows = Some(row_sink);
    ctx.suppress_notices = Some(suppress_notices);
    ctx.branch_id = resolved_branch_id;
    if shared.config.branch_session_check.is_some() && resolved_branch_id.is_some() {
        ctx.last_quota_commit_seq = shared.db.engine().container().commit_seq().0;
    }
    if tx_pooling && let Some(pool) = pool_ref {
        ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool.clone()));
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| crate::session_loop::run(&mut ctx, &mut session)));
    match outcome {
        Ok(Ok(())) | Ok(Err(WireError::Closed | WireError::Io(_))) => {}
        Ok(Err(WireError::Shutdown)) => {
            let error = fatal_state(SqlState(*b"57P01"), "terminating connection due to administrator command");
            if let Ok(mut io) = shared_io.try_borrow_mut() { send_fatal(&mut io, error); }
        }
        Ok(Err(WireError::Pg(error))) => {
            inc_error(shared);
            if let Ok(mut io) = shared_io.try_borrow_mut() { send_fatal(&mut io, error); }
        }
        Err(payload) => {
            inc_error(shared);
            let message = payload.downcast_ref::<String>().map(String::as_str)
                .or_else(|| payload.downcast_ref::<&'static str>().copied()).unwrap_or("non-string panic payload");
            eprintln!("pgarbor-wire: connection {conn_id} panicked: {message}");
            let error = fatal_state(SqlState(*b"XX000"), "internal error");
            if let Ok(mut io) = shared_io.try_borrow_mut() { send_fatal(&mut io, error); }
        }
    }
    session.close();
    if let Ok(mut io) = shared_io.try_borrow_mut() { io.shutdown(); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fatal_state_preserves_state_and_sets_fatal_severity() {
        let error = fatal_state(SqlState(*b"57P03"), "the database system is shutting down");
        assert_eq!(error.sqlstate.code(), "57P03");
        assert_eq!(error.severity, Severity::Fatal);
        assert_eq!(error.message, "the database system is shutting down");
    }
}

#[cfg(test)]
mod duplex_e2e {
    use super::*;
    use crate::buf::MsgReader;
    fn frame(bytes: &mut Vec<u8>, tag: u8, body: &[u8]) {
        bytes.push(tag);bytes.extend_from_slice(&((body.len()+4) as u32).to_be_bytes());bytes.extend_from_slice(body);
    }
    fn startup() -> Vec<u8> {
        let mut body=196608u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0postgres\0database\0postgres\0\0");
        let mut data=((body.len()+4) as u32).to_be_bytes().to_vec();data.extend(body);data
    }
    fn query(bytes: &mut Vec<u8>, sql: &str) {let mut body=sql.as_bytes().to_vec();body.push(0);frame(bytes,b'Q',&body);}
    fn exchange(mut input: Vec<u8>) -> Vec<(u8,Vec<u8>)> {
        frame(&mut input,b'X',&[]);
        let db=pgarbor::Database::in_memory().expect("database");
        let shared=crate::shared::Shared::new(db,crate::ServerConfig::loopback("main"));
        let (stream,output)=crate::transport::scripted(input);
        run_connection(&shared,stream).expect("wire connection");
        let bytes=output.lock().expect("output").clone();let mut at=0;let mut frames=Vec::new();
        while at<bytes.len() {
            assert!(bytes.len()-at>=5);let tag=bytes[at];
            let n=u32::from_be_bytes(bytes[at+1..at+5].try_into().expect("length")) as usize;
            assert!(n>=4 && at+1+n<=bytes.len());frames.push((tag,bytes[at+5..at+1+n].to_vec()));at+=1+n;
        }
        frames
    }
    fn rows(frames: &[(u8,Vec<u8>)]) -> Vec<Vec<Option<String>>> {
        frames.iter().filter(|f|f.0==b'D').map(|(_,b)| {
            let mut r=MsgReader::new(b);let n=r.read_i16().expect("fields");assert!(n>=0);
            let row=(0..n).map(|_|{let n=r.read_i32().expect("length");if n==-1 {None} else {assert!(n>=0);Some(std::str::from_utf8(r.take(n as usize).expect("value")).expect("UTF8").to_owned())}}).collect();r.finish().expect("end");row
        }).collect()
    }
    fn no_errors(frames: &[(u8,Vec<u8>)]) {assert!(!frames.iter().any(|f|f.0==b'E'),"errors: {frames:?}");}
    #[test]
    fn fresh_show_begin_rollback_and_select_over_wire_session() {
        let mut input=startup();
        for sql in ["SHOW server_version","CREATE TABLE t(id int)","BEGIN","INSERT INTO t VALUES(1)","ROLLBACK","SELECT count(*) FROM t"] {query(&mut input,sql);}
        let out=exchange(input);no_errors(&out);
        assert_eq!(rows(&out),vec![vec![Some("18.7".into())],vec![Some("0".into())]]);
        assert!(out.iter().any(|(t,b)|*t==b'Z' && b==b"T"));
        assert_eq!(out.iter().filter(|f|f.0==b'Z').count(),7);
    }
    #[test]
    fn update_delete_and_information_schema_over_wire_session() {
        let mut input=startup();
        for sql in ["CREATE TABLE t(id int primary key,v text)","INSERT INTO t VALUES(1,'a'),(2,'b')","UPDATE t SET v=v || '!' WHERE id=1","DELETE FROM t WHERE id=2","SELECT v FROM t ORDER BY id","SELECT table_name FROM information_schema.tables WHERE table_schema='public'"] {query(&mut input,sql);}
        let out=exchange(input);no_errors(&out);
        assert_eq!(rows(&out),vec![vec![Some("a!".into())],vec![Some("t".into())]]);
        assert!(out.iter().any(|(t,b)|*t==b'C' && b==b"UPDATE 1\0"));
        assert!(out.iter().any(|(t,b)|*t==b'C' && b==b"DELETE 1\0"));
    }
    #[test]
    fn extended_text_parameter_uses_real_bind_execute_sync() {
        let mut input=startup();
        frame(&mut input,b'P',b"\0SELECT $1::int + 1\0\0\0");
        frame(&mut input,b'B',b"\0\0\0\0\0\x01\0\0\0\x0241\0\0");
        frame(&mut input,b'D',b"P\0");
        frame(&mut input,b'E',b"\0\0\0\0\0");
        frame(&mut input,b'S',b"");
        let out=exchange(input);no_errors(&out);
        assert_eq!(rows(&out),vec![vec![Some("42".into())]]);
        assert_eq!(out.iter().filter(|f|f.0==b'Z').count(),2);
        for tag in *b"12TDC" {assert!(out.iter().any(|f|f.0==tag));}
    }
    #[test]
    fn pipelined_extended_update_error_skip_and_notify_over_wire() {
        let mut input = startup();
        for sql in [
            "CREATE TABLE b11_w (id int PRIMARY KEY, b int NOT NULL)",
            "INSERT INTO b11_w VALUES (1, 10), (2, 20)",
            "LISTEN b11_ch",
        ] {
            query(&mut input, sql);
        }
        let mut p_body = b"\0UPDATE b11_w SET b = b + 1 WHERE id = $1\0\x00\x01".to_vec();
        p_body.extend_from_slice(&23u32.to_be_bytes());
        frame(&mut input, b'P', &p_body);
        frame(&mut input, b'B', b"\0\0\0\0\0\x01\0\0\0\x011\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'P', b"\0NOTIFY b11_ch, 'hi'\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        // Error followed by ignored Execute before Sync.
        frame(&mut input, b'P', b"\0SELECT 1/0\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        query(&mut input, "SELECT b FROM b11_w WHERE id = 1");

        let out = exchange(input);
        assert!(
            out.iter().any(|(t, b)| *t == b'A' && b.windows(6).any(|w| w == b"b11_ch")),
            "notification must be delivered before ReadyForQuery on Sync"
        );
        assert_eq!(rows(&out), vec![vec![Some("11".into())]]);
        assert_eq!(out.iter().filter(|(t, _)| *t == b'E').count(), 1, "only 1/0 should error");
    }

    #[test]
    fn metrics_audit_pool_and_quota_hook_enforced_in_connection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let audit_path = dir.path().join("audit.jsonl");
        let audit = Arc::new(crate::audit_log::AuditLog::open(&audit_path).expect("audit"));
        let metrics = Arc::new(crate::metrics::MetricsRegistry::new());
        let pool = crate::pool::ConnectionPool::new_with_reset(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Session,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: std::time::Duration::from_millis(50),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
            Some(Arc::new(|_, _| Ok(()))),
        ).expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.branch_id = Some(db.engine().branches().get(&pgarbor::BranchRef::name("main")).expect("main").id);
        cfg.auth = crate::config::AuthPolicy::Password;
        cfg.metrics = Some(Arc::clone(&metrics));
        cfg.audit_log = Some(Arc::clone(&audit));
        cfg.pool = Some(Arc::new(pool.clone()));
        let shared = crate::shared::Shared::new(db.clone(), cfg.clone());
        // Failed auth increments metrics and writes auth_failed audit event.
        let mut bad_input = startup();
        frame(&mut bad_input, b'p', b"wrong\0");
        let (stream, _out) = crate::transport::scripted(bad_input);
        assert!(run_connection(&shared, stream).is_err());
        assert_eq!(metrics.auth_failures_total(), 1);
        assert_eq!(metrics.errors_total(), 1);
        // Trust connection succeeds, audits auth_ok, and exhausts pool while held.
        let _held = pool.acquire().expect("hold only slot");
        let mut trust_cfg = cfg.clone();
        trust_cfg.auth = crate::config::AuthPolicy::Trust;
        let trust_shared = crate::shared::Shared::new(db.clone(), trust_cfg.clone());
        let mut ok_input = startup();
        frame(&mut ok_input, b'X', &[]);
        let (s2, out2) = crate::transport::scripted(ok_input);
        run_connection(&trust_shared, s2).expect("pool timeout returns fatal");
        assert!(out2.lock().expect("out").windows(6).any(|w| w == b"C53300"), "expected 53300 pool timeout");
        drop(_held);
        assert_eq!(pool.stats().snapshot().resets_total, 1);
        // Branch session check enforces 53100 DISK_FULL.
        let mut q_cfg = trust_cfg;
        q_cfg.branch_session_check = Some(Arc::new(|_| Err(PgError::new(SqlState::DISK_FULL, "quota exceeded"))));
        let q_shared = crate::shared::Shared::new(db, q_cfg);
        let mut q_input = startup();
        frame(&mut q_input, b'X', &[]);
        let (s3, out3) = crate::transport::scripted(q_input);
        run_connection(&q_shared, s3).expect("quota check returns fatal");
        assert!(out3.lock().expect("out").windows(6).any(|w| w == b"C53100"), "expected 53100 disk_full");
        let report = crate::audit_log::verify_chain(&audit_path).expect("verify");
        assert!(report.valid && report.records >= 2, "{report:?}");
    }

    #[test]
    fn wire_queries_update_prometheus_metrics_and_errors() {
        let metrics = Arc::new(crate::metrics::MetricsRegistry::new());
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.metrics = Some(Arc::clone(&metrics));
        let shared = crate::shared::Shared::new(db, cfg);
        let mut input = startup();
        query(&mut input, "SELECT 1");
        query(&mut input, "SELECT 1/0");
        frame(&mut input, b'P', b"\0SELECT $1::int + 1\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\x01\0\0\0\x0241\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        frame(&mut input, b'P', b"\0SELECT 1/0\0\0\0");
        frame(&mut input, b'B', b"\0\0\0\0\0\0\0\0");
        frame(&mut input, b'E', b"\0\0\0\0\0");
        frame(&mut input, b'S', b"");
        frame(&mut input, b'X', &[]);
        let (stream, out) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("run wire connection");
        let bytes = out.lock().expect("out");
        assert!(bytes.windows(6).any(|w| w == b"C22012"), "expected division by zero error");

        // Simple SELECT 1, simple SELECT 1/0, and extended SELECT $1::int + 1 execute (3);
        // extended SELECT 1/0 fails during Bind before Execute, still incrementing errors_total.
        assert_eq!(metrics.queries_total(), 3);
        assert_eq!(metrics.errors_total(), 2);
        let prom = metrics.render_prometheus();
        assert!(prom.contains("pgarbor_queries_total 3\n"), "{prom}");
        assert!(prom.contains("pgarbor_query_duration_seconds_count 3\n"), "{prom}");
        assert!(prom.contains("pgarbor_errors_total 2\n"), "{prom}");
    }

    #[test]
    fn transaction_pool_interleaves_two_clients_on_single_slot() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Duration;

        fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
            let mut frames = Vec::new();
            loop {
                let mut hdr = [0u8; 5];
                stream.read_exact(&mut hdr).expect("read header");
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).expect("read body");
                let tag = hdr[0];
                frames.push((tag, body));
                if tag == b'Z' {
                    return frames;
                }
            }
        }

        fn send_simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
            let mut buf = Vec::new();
            query(&mut buf, sql);
            stream.write_all(&buf).expect("write query");
            stream.flush().expect("flush");
            read_until_ready(stream)
        }

        let pool = crate::pool::ConnectionPool::new_with_reset(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 4,
                wait_timeout: Duration::from_secs(2),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
            Some(Arc::new(|_, _| Ok(()))),
        ).expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.auth = crate::config::AuthPolicy::Trust;
        cfg.pool = Some(Arc::new(pool.clone()));
        let server = crate::server::Server::start(db, cfg).expect("start server");
        let addr = server.tcp_addr().expect("tcp addr");

        let connect = || {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
            s.write_all(&startup()).expect("startup");
            s.flush().expect("flush startup");
            let ready = read_until_ready(&mut s);
            assert_eq!(ready.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
            s
        };

        let mut c1 = connect();
        let mut c2 = connect();

        // Client 1 opens a transaction and holds the single pool slot.
        let begin_out = send_simple(&mut c1, "BEGIN");
        no_errors(&begin_out);
        assert_eq!(begin_out.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"T"[..])));
        assert_eq!(pool.stats().snapshot().active, 1);

        // Client 2 runs SELECT 2 while client 1 holds the slot; it waits until COMMIT.
        let c2_thread = std::thread::spawn(move || {
            let out = send_simple(&mut c2, "SELECT 2");
            no_errors(&out);
            assert_eq!(rows(&out), vec![vec![Some("2".into())]]);
            c2
        });
        assert!(pool.wait_for_waiters(1, Duration::from_secs(2)), "client 2 should wait for slot");

        let commit_out = send_simple(&mut c1, "COMMIT");
        no_errors(&commit_out);
        assert_eq!(commit_out.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));

        let mut c2 = c2_thread.join().expect("client 2 finished without timeout");

        // Both clients remain connected and interleave autocommit queries on the 1-slot pool.
        for (sql1, val1, sql2, val2) in [
            ("SELECT 10", "10", "SELECT 20", "20"),
            ("SELECT 30", "30", "SELECT 40", "40"),
        ] {
            let out1 = send_simple(&mut c1, sql1);
            no_errors(&out1);
            assert_eq!(rows(&out1), vec![vec![Some(val1.into())]]);
            let out2 = send_simple(&mut c2, sql2);
            no_errors(&out2);
            assert_eq!(rows(&out2), vec![vec![Some(val2.into())]]);
        }

        let mut term = Vec::new();
        frame(&mut term, b'X', &[]);
        let _ = c1.write_all(&term);
        let _ = c2.write_all(&term);
        drop(c1);
        drop(c2);
        server.shutdown().expect("shutdown");

        let snap = pool.stats().snapshot();
        assert_eq!(snap.timeouts_total, 0);
        assert_eq!(snap.active, 0);
        assert_eq!(snap.idle, 1);
        assert!(snap.resets_total >= 6, "expected reset on each Idle ReadyForQuery, got {snap:?}");
    }

    #[test]
    fn transaction_pool_resets_session_state_and_temp_tables_between_txns() {
        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Transaction,
                max_backends: 1,
                max_waiters: 4,
                wait_timeout: std::time::Duration::from_secs(2),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool without fake reset hook");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.pool = Some(Arc::new(pool.clone()));
        let shared = crate::shared::Shared::new(db, cfg);

        let mut input = startup();
        // Txn 1 mutates work_mem and creates a temp table.
        query(&mut input, "BEGIN; SET work_mem = '128MB'; CREATE TEMP TABLE tmp_pool_leak(x int); COMMIT;");
        // Txn 2 must observe reset work_mem and no leaked temp table.
        query(&mut input, "SHOW work_mem");
        query(&mut input, "SELECT * FROM tmp_pool_leak");
        frame(&mut input, b'X', &[]);

        let (stream, out) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("run wire connection");
        let bytes = out.lock().expect("out").clone();
        let mut at = 0;
        let mut frames = Vec::new();
        while at < bytes.len() {
            let tag = bytes[at];
            let n = u32::from_be_bytes(bytes[at + 1..at + 5].try_into().expect("len")) as usize;
            frames.push((tag, bytes[at + 5..at + 1 + n].to_vec()));
            at += 1 + n;
        }
        let work_mem_rows = rows(&frames);
        assert_eq!(work_mem_rows.len(), 1, "expected one SHOW work_mem row, got {frames:?}");
        assert_ne!(
            work_mem_rows[0][0].as_deref(),
            Some("128MB"),
            "work_mem leaked across transaction pool boundary"
        );
        assert!(
            frames.iter().any(|(t, b)| *t == b'E' && b.windows(6).any(|w| w == b"C42P01")),
            "expected 42P01 because tmp_pool_leak must be dropped by DISCARD ALL, got {frames:?}"
        );
        let snap = pool.stats().snapshot();
        assert!(snap.resets_total >= 3, "expected real resets counted, got {snap:?}");
    }

    #[test]
    fn session_pool_without_reset_fn_does_not_fake_resets_total() {
        let pool = crate::pool::ConnectionPool::new(
            crate::pool::PoolConfig {
                mode: crate::pool::PoolMode::Session,
                max_backends: 1,
                max_waiters: 1,
                wait_timeout: std::time::Duration::from_millis(200),
                reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
            },
            vec![crate::pool::PoolSlot { id: 0 }],
        )
        .expect("pool");
        let db = pgarbor::Database::in_memory().expect("db");
        let mut cfg = crate::ServerConfig::loopback("main");
        cfg.pool = Some(Arc::new(pool.clone()));
        let shared = crate::shared::Shared::new(db, cfg);
        let mut input = startup();
        query(&mut input, "SELECT 1");
        frame(&mut input, b'X', &[]);
        let (stream, _out) = crate::transport::scripted(input);
        run_connection(&shared, stream).expect("run");
        assert_eq!(pool.stats().snapshot().resets_total, 0);
    }

    #[test]
    fn server_masking_masks_non_exempt_roles_and_exempts_admin_over_tcp() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Duration;

        fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
            let mut frames = Vec::new();
            loop {
                let mut hdr = [0u8; 5];
                stream.read_exact(&mut hdr).expect("read header");
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).expect("read body");
                let tag = hdr[0];
                frames.push((tag, body));
                if tag == b'Z' {
                    return frames;
                }
            }
        }

        fn send_simple(stream: &mut TcpStream, sql: &str) -> Vec<(u8, Vec<u8>)> {
            let mut buf = Vec::new();
            query(&mut buf, sql);
            stream.write_all(&buf).expect("write query");
            stream.flush().expect("flush");
            read_until_ready(stream)
        }

        let db = pgarbor::Database::in_memory().expect("db");
        {
            let mut seed = db.session("main", Default::default()).expect("seed");
            seed.simple_query(
                "CREATE ROLE analyst LOGIN; \
                 CREATE ROLE admin LOGIN; \
                 CREATE TABLE users (id int, email text, ssn text); \
                 INSERT INTO users VALUES (1, 'alice@example.com', '123-45-6789'); \
                 GRANT SELECT ON users TO analyst, admin;",
            )
            .expect("seed schema");
            seed.close();
        }

        let mut registry = pgarbor::MaskRegistry::new();
        registry.register(
            pgarbor::MaskPolicy::new("public", "users", "email", pgarbor::MaskRule::Email)
                .with_exempt_role("admin"),
        );
        registry.register(
            pgarbor::MaskPolicy::new("public", "users", "ssn", pgarbor::MaskRule::Last4)
                .with_exempt_role("admin"),
        );

        let mut cfg = crate::ServerConfig::loopback("main")
            .with_masking(crate::config::ServerMasking {
                registry: Arc::new(registry),
                salt: b"wire-masking-test-salt".to_vec(),
            });
        cfg.auth = crate::config::AuthPolicy::Trust;
        let server = crate::server::Server::start(db, cfg).expect("start server");
        let addr = server.tcp_addr().expect("tcp addr");

        let connect_as = |user: &str| {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
            let mut body = 196608u32.to_be_bytes().to_vec();
            body.extend_from_slice(format!("user\0{user}\0database\0postgres\0\0").as_bytes());
            let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
            pkt.extend(body);
            s.write_all(&pkt).expect("startup");
            s.flush().expect("flush");
            let ready = read_until_ready(&mut s);
            assert_eq!(ready.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
            s
        };

        let mut analyst = connect_as("analyst");
        let analyst_out = send_simple(&mut analyst, "SELECT email, ssn FROM users WHERE id = 1");
        no_errors(&analyst_out);
        assert_eq!(
            rows(&analyst_out),
            vec![vec![Some("a***@example.com".into()), Some("*******6789".into())]]
        );
        let mut term = Vec::new();
        frame(&mut term, b'X', &[]);
        let _ = analyst.write_all(&term);

        let mut admin = connect_as("admin");
        let admin_out = send_simple(&mut admin, "SELECT email, ssn FROM users WHERE id = 1");
        no_errors(&admin_out);
        assert_eq!(
            rows(&admin_out),
            vec![vec![Some("alice@example.com".into()), Some("123-45-6789".into())]]
        );
        let _ = admin.write_all(&term);

        server.shutdown().expect("shutdown");
    }
}
