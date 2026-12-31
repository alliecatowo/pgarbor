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
use crate::limits::{ConnGuard, ConnReject, ConnTier};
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

fn escape_log_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if crate::auth::oidc::is_forbidden_kid_char(ch) { out.extend(ch.escape_default()); } else { out.push(ch); }
    }
    out
}

fn format_masking_branch_error_log(conn_id: u64, id: pgarbor_common::BranchId, error: &PgError) -> String {
    format!("pgarbor-wire: connection {conn_id} failed to resolve branch {id} for masking: {}", escape_log_controls(&error.to_string()))
}

fn sanitize_masking_branch_error(
    conn_id: u64,
    id: pgarbor_common::BranchId,
    error: &PgError,
) -> PgError {
    eprintln!("{}", format_masking_branch_error_log(conn_id, id, error));
    fatal_state(SqlState::INTERNAL_ERROR, "cannot resolve branch name for masking")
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

fn server_log_connections(shared: &Shared) -> pgarbor::guc_derive::LogConnections {
    shared
        .db
        .server_setting("log_connections")
        .and_then(|v| pgarbor::guc_derive::parse_log_connections(&v).ok())
        .unwrap_or_default()
}

fn server_log_hostname(shared: &Shared) -> bool {
    shared
        .db
        .server_setting("log_hostname")
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .unwrap_or(false)
}

fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
        other => other,
    }
}

/// Safe, non-blocking hosts-file lookup for `log_hostname = on` (avoids `unsafe` FFI and DNS hangs).
fn lookup_hosts_content(contents: &str, ip: std::net::IpAddr) -> Option<String> {
    let target = canonical_ip(ip);
    for raw in contents.lines() {
        let line = raw.split('#').next().unwrap_or("");
        let mut parts = line.split_whitespace();
        let Some(addr_str) = parts.next() else { continue };
        let Ok(entry_ip) = addr_str.parse::<std::net::IpAddr>() else { continue };
        if canonical_ip(entry_ip) == target
            && let Some(name) = parts.next().filter(|h| !h.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    None
}

fn reverse_dns(ip: std::net::IpAddr) -> Option<String> {
    use std::io::Read as _;
    const MAX_HOSTS_BYTES: u64 = 1024 * 1024;
    #[cfg(unix)]
    let path = "/etc/hosts";
    #[cfg(windows)]
    let path = r"C:\Windows\System32\drivers\etc\hosts";
    #[cfg(not(any(unix, windows)))]
    return None;
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut contents = String::new();
    file.take(MAX_HOSTS_BYTES).read_to_string(&mut contents).ok()?;
    lookup_hosts_content(&contents, ip)
}

fn format_peer_host(peer: &crate::transport::PeerInfo, log_hostname: bool) -> String {
    if peer.is_unix {
        "host=[local]".to_owned()
    } else if let Some(sock_addr) = peer.addr {
        let label = if log_hostname {
            reverse_dns(sock_addr.ip())
                .map(|h| escape_log_controls(&h))
                .unwrap_or_else(|| sock_addr.ip().to_string())
        } else {
            sock_addr.ip().to_string()
        };
        format!("host={label} port={}", sock_addr.port())
    } else {
        "host=[local]".to_owned()
    }
}

fn log_connection_authorized(
    shared: &Shared,
    session: &pgarbor::Session,
    fallback: pgarbor::guc_derive::LogConnections,
) -> pgarbor::guc_derive::LogConnections {
    let cfg = session
        .setting("log_connections")
        .ok()
        .and_then(|v| pgarbor::guc_derive::parse_log_connections(&v).ok())
        .unwrap_or(fallback);
    if cfg.authorization {
        let u = escape_log_controls(session.user_name());
        let d = escape_log_controls(session.database_name());
        let app = session.setting("application_name").unwrap_or_default();
        if app.is_empty() {
            shared.db.server_log(&format!("LOG:  connection authorized: user={u} database={d}"));
        } else {
            let a = escape_log_controls(&app);
            shared.db.server_log(&format!("LOG:  connection authorized: user={u} database={d} application_name={a}"));
        }
    }
    cfg
}

fn log_disconnection(
    session: &pgarbor::Session,
    peer: &crate::transport::PeerInfo,
    conn_start: Instant,
) {
    if session.setting("log_disconnections").ok().as_deref() != Some("on") {
        return;
    }
    let ms = conn_start.elapsed().as_millis();
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1_000) % 60;
    let rem = ms % 1_000;
    let user = escape_log_controls(session.user_name());
    let db = escape_log_controls(session.database_name());
    let log_hostname = session
        .setting("log_hostname")
        .ok()
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .unwrap_or(false);
    let host = format_peer_host(peer, log_hostname);
    session.database().server_log(&format!(
        "LOG:  disconnection: session time: {h}:{m:02}:{s:02}.{rem:03} user={user} database={db} {host}"
    ));
}

pub(crate) fn log_replication_command(shared: &Shared, session: &pgarbor::Session, cmd: &str) {
    let enabled = session
        .setting("log_replication_commands")
        .ok()
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .or_else(|| {
            shared
                .db
                .server_setting("log_replication_commands")
                .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        })
        .unwrap_or(false);
    if enabled {
        shared.db.server_log(&format!(
            "LOG:  received replication command: {}",
            escape_log_controls(cmd)
        ));
    }
}

fn run_replication_session(
    shared_io: &std::rc::Rc<std::cell::RefCell<ConnIo>>,
    shared: &Shared,
    mut session: pgarbor::Session,
    branch: &pgarbor::BranchRef,
    conn_id: u64,
    conn_start: Instant,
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
    if let Ok(io) = shared_io.try_borrow() {
        log_disconnection(&session, io.peer(), conn_start);
    }
    session.close();
    if let Ok(mut io) = shared_io.try_borrow_mut() { io.shutdown(); }
}

fn resolve_masking_branch(
    shared: &Shared,
    conn_id: u64,
    resolved_branch_id: Option<pgarbor_common::BranchId>,
    requested_branch: Option<&str>,
) -> Result<String, PgError> {
    match resolved_branch_id {
        Some(id) => match shared.db.branch_name_by_id(id) {
            Ok(Some(name)) => Ok(name),
            Ok(None) => Err(fatal_state(
                SqlState::UNDEFINED_OBJECT,
                "cannot resolve branch name for masking",
            )),
            Err(error) => Err(sanitize_masking_branch_error(conn_id, id, &error)),
        },
        None => Ok(requested_branch
            .map(str::to_owned)
            .unwrap_or_else(|| shared.config.branch.clone())),
    }
}

fn finish_session_outcome(
    shared: &Shared,
    shared_io: &std::rc::Rc<std::cell::RefCell<ConnIo>>,
    conn_id: u64,
    outcome: std::thread::Result<WireResult<()>>,
) {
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
}

fn resolve_conn_tier(shared: &Shared, branch: &pgarbor::BranchRef, user: &str) -> ConnTier {
    if shared.config.reserved_connections == 0 && shared.config.superuser_reserved_connections == 0 {
        return ConnTier::Regular;
    }
    const POSTGRES_DB_OID: pgarbor_common::Oid = 5;
    let engine = shared.db.engine();
    let Some(branch_id) = (match branch {
        pgarbor::BranchRef::Id(id) => Some(*id),
        pgarbor::BranchRef::Name(_) => engine.branches().get(branch).ok().map(|r| r.id),
    }) else {
        return ConnTier::Regular;
    };
    let Ok(head) = engine.branch_head(&branch_id, POSTGRES_DB_OID) else {
        return ConnTier::Regular;
    };
    let Ok(snap) = pgarbor_catalog::snapshot::CatalogSnapshot::load(&head) else {
        return ConnTier::Regular;
    };
    let Some(role) = snap.role_by_name(user) else {
        return ConnTier::Regular;
    };
    if role.superuser {
        return ConnTier::Superuser;
    }
    if let Some(reserved_role) = snap.role_by_name("pg_use_reserved_connections")
        && let Ok(graph) = pgarbor_catalog::acl::RoleGraph::build(&snap, POSTGRES_DB_OID)
        && graph.has_privs_of_role(role.oid, reserved_role.oid).unwrap_or(false)
    {
        return ConnTier::Reserved;
    }
    ConnTier::Regular
}

fn conn_reject_error(reject: ConnReject) -> PgError {
    let msg = match reject {
        ConnReject::Full => "sorry, too many clients already",
        ConnReject::SuperuserOnly => {
            "remaining connection slots are reserved for roles with the SUPERUSER attribute"
        }
        ConnReject::ReservedOnly => {
            "remaining connection slots are reserved for roles with privileges of the \"pg_use_reserved_connections\" role"
        }
    };
    fatal_state(SqlState(*b"53300"), msg)
}

fn acquire_session_slot(
    shared: &Shared,
    io: &mut ConnIo,
    branch: &pgarbor::BranchRef,
    user: &str,
) -> Option<crate::limits::ConnGuard> {
    let tier = resolve_conn_tier(shared, branch, user);
    match shared.sessions.try_acquire_with_tier(
        shared.config.reserved_connections,
        shared.config.superuser_reserved_connections,
        tier,
    ) {
        Ok(permit) => Some(permit),
        Err(reject) => {
            inc_error(shared);
            send_fatal(io, conn_reject_error(reject));
            io.shutdown();
            None
        }
    }
}

/// The fallible body of [`serve_connection`] (steps 1-10).
pub fn run_connection(shared: &Arc<Shared>, stream: Stream) -> WireResult<()> {
    let conn_id = shared.next_conn_id();
    run_connection_inner(shared, stream, conn_id)
}

fn trace_negotiation(shared: &Shared, phase: &str) {
    let on = shared.db.server_setting("trace_connection_negotiation")
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false);
    if on { shared.db.server_log(&format!("LOG:  connection negotiation: {phase}")); }
}

fn apply_auth_delay(shared: &Shared, guc_name: &str) {
    let Some(secs) = shared.db.server_setting(guc_name)
        .and_then(|v| pgarbor::guc_def::find_def(guc_name).and_then(|d| pgarbor::guc_value::parse_int(d, &v).ok()))
        .filter(|&s| s > 0) else { return };
    let cap = if guc_name == "pre_auth_delay" { 60 } else { 2147 };
    let until = Instant::now() + std::time::Duration::from_secs((secs as u64).min(cap));
    while !shared.is_stopping() {
        let Some(rem) = until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else { break };
        std::thread::sleep(rem.min(std::time::Duration::from_millis(50)));
    }
}

fn run_connection_inner(shared: &Arc<Shared>, stream: Stream, conn_id: u64) -> WireResult<()> {
    let conn_start = Instant::now();
    let conn_log = server_log_connections(shared);
    let socket = stream.try_clone().map_err(WireError::Io)?;
    let _registry_guard = shared.registry.register(conn_id, socket);
    let deadline = Instant::now() + shared.startup_timeout();
    trace_negotiation(shared, "tls");
    let accepted = crate::tls::accept(stream, &shared.config, deadline)?;
    let mut io = ConnIo::new(accepted.stream, conn_id, &shared.config)?;
    io.reader.prepend(&accepted.prefetched);
    if conn_log.receipt {
        let host = format_peer_host(io.peer(), server_log_hostname(shared));
        shared.db.server_log(&format!("LOG:  connection received: {host}"));
    }
    trace_negotiation(shared, "startup");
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
    if shared.sessions.active() >= shared.sessions.capacity() {
        inc_error(shared);
        send_fatal(&mut io, conn_reject_error(ConnReject::Full));
        io.shutdown();
        return Ok(());
    }
    let _active_metric = ActiveConnGuard::new(shared.config.metrics.as_deref());

    let peer = io.peer().clone();
    let audit_branch = startup.requested_branch.as_deref().unwrap_or(&shared.config.branch);
    let auth_start = Instant::now();
    apply_auth_delay(shared, "pre_auth_delay");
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
    apply_auth_delay(shared, "post_auth_delay");
    let auth_elapsed = auth_start.elapsed();
    if conn_log.authentication {
        let u = escape_log_controls(&startup.user);
        shared.db.server_log(&format!("LOG:  connection authenticated: identity=\"{u}\""));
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
    let Some(_session_permit) = acquire_session_slot(shared, &mut io, &branch, &user) else {
        return Ok(());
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
    let session_conn_log = log_connection_authorized(shared, &session, conn_log);
    register_session_branch(shared, conn_id, &branch, resolved_branch_id);
    if let Some(masking) = &shared.config.masking {
        let branch_name = match resolve_masking_branch(
            shared,
            conn_id,
            resolved_branch_id,
            startup.requested_branch.as_deref(),
        ) {
            Ok(name) => name,
            Err(error) => {
                inc_error(shared);
                send_fatal(&mut io, error);
                session.close();
                io.shutdown();
                return Ok(());
            }
        };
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
    if session_conn_log.setup_durations {
        let (total_ms, auth_ms) = (conn_start.elapsed().as_secs_f64() * 1000.0, auth_elapsed.as_secs_f64() * 1000.0);
        shared.db.server_log(&format!("LOG:  connection ready: setup time: total={total_ms:.3} ms, fork=0.000 ms, authentication={auth_ms:.3} ms"));
    }
    shared.registry.set_session(conn_id, session.cancel_token(), &user);
    if let Err(error) = io.writer.end_on_terminate(session.cancel_token()) {
        session.close();
        io.shutdown();
        return Err(error.into());
    }

    let shared_io = std::rc::Rc::new(std::cell::RefCell::new(io));
    if replication_mode == crate::repl_proto::ReplicationMode::Database {
        run_replication_session(&shared_io, shared, session, &branch, conn_id, conn_start);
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
    finish_session_outcome(shared, &shared_io, conn_id, outcome);
    log_disconnection(&session, &peer, conn_start);
    session.close();
    if let Ok(mut io) = shared_io.try_borrow_mut() { io.shutdown(); }
    Ok(())
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;

#[cfg(test)]
mod masking_error_tests {
    use super::*;

    #[test]
    fn masking_branch_error_does_not_leak_branch_uuid() {
        let id = pgarbor_common::BranchId([0xab; 16]);
        let uuid = id.to_hyphenated();
        let raw = PgError::new(
            SqlState(*b"58030"),
            format!("storage failure reading branch {uuid}"),
        )
        .with_detail(format!("branch id={uuid}"))
        .with_hint(format!("check branch {uuid}"))
        .with_context_line(format!("lookup {uuid}"));

        let sanitized = sanitize_masking_branch_error(42, id, &raw);
        assert_eq!(sanitized.severity, Severity::Fatal);
        assert_eq!(sanitized.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(sanitized.message, "cannot resolve branch name for masking");
        assert!(!sanitized.message.contains(&uuid));
        assert!(sanitized.detail.is_none());
        assert!(sanitized.hint.is_none());
        assert!(sanitized.context.is_none());
    }

    #[test]
    fn masking_branch_error_log_escapes_control_characters() {
        let id = pgarbor_common::BranchId([0xab; 16]);
        let raw = PgError::new(
            SqlState(*b"58030"),
            "branch lookup failed\r\nforged: log\tline\x1b[31mred\0end\u{0085}next",
        );

        let line = format_masking_branch_error_log(7, id, &raw);
        assert!(
            !line.chars().any(char::is_control),
            "log line must not contain raw control chars: {line:?}"
        );
        assert!(line.contains(r"\r\nforged: log\tline\u{1b}[31mred\u{0}end\u{85}next"));
        assert!(line.starts_with("pgarbor-wire: connection 7 failed to resolve branch "));
    }

    #[test]
    fn escape_log_controls_escapes_unicode_separators_bidi_and_invisibles() {
        let sample = "a\u{2028}b\u{2029}c\u{202E}d\u{2066}e\u{2069}f\u{061C}g\u{FEFF}h\u{034F}i\u{180E}j\u{2060}k";
        let escaped = escape_log_controls(sample);
        for ch in [
            '\u{2028}', '\u{2029}', '\u{202E}', '\u{2066}', '\u{2069}',
            '\u{061C}', '\u{FEFF}', '\u{034F}', '\u{180E}', '\u{2060}',
        ] {
            assert!(!escaped.contains(ch), "raw forbidden char {ch:?} leaked into {escaped:?}");
            assert!(escaped.contains(&ch.escape_default().to_string()), "missing escape for {ch:?} in {escaped:?}");
        }
    }

    #[test]
    fn trace_negotiation_and_auth_delays_are_zero_cost_by_default() {
        let db = pgarbor::Database::in_memory().expect("db");
        let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
        let start = Instant::now();
        trace_negotiation(&shared, "tls");
        apply_auth_delay(&shared, "pre_auth_delay");
        apply_auth_delay(&shared, "post_auth_delay");
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
    }
}
