//! `pgarbor serve` (lease CLI-07; CLI-02, CLI-11, harness-02 item 2). A foreground server for ONE branch.
//!
//! ## Sequence ([`run_serve`])
//! 1. Resolve target (`paths::resolve_target`), `signals::install()`.
//! 2. `open::open_database(path, OpenSpec{read_only: opts.read_only, ..existing()})`; errors map to
//!    exit 5 (missing), 3 (corrupt; stderr must contain `corrupt`), 4 (locked).
//! 3. `bound = paths::bind_listener_branch(&db, &target)`: exit 5 when the branch does not exist. The
//!    listener is bound to the branch id, so it stays on its branch when SQL renames it.
//! 4. Build `pgarbor_wire::ServerConfig`: `ServerConfig::loopback(&branch)` then
//!    `listen = [Tcp{host, port}]` (+ `Unix{socket_dir, port}` when `--socket-dir`; with `--port 0` the
//!    Unix port label is the real TCP port, bind TCP first then compute), `auth` from `--auth`
//!    (`AuthPolicy::parse`), `max_connections`, `allow_nonloopback`, `default_gucs =
//!    [("statement_timeout", v)]` when given, `transcript = JsonlFileSink` (`transcript_file.rs`).
//!    `config.validate()` failures are exit 7 (non-loopback/trust) or 8 (TLS).
//! 5. `pgarbor_wire::Server::start(db.clone(), cfg)`. Bind failure whose message contains `address in
//!    use` -> exit 2 with stderr text `address in use: <host>:<port>` (the wire message already contains
//!    the phrase; harness-02 needs the exact lowercase `address in use`).
//! 6. **Announce** (after the sockets are listening, BEFORE anything optional):
//!    * human: exactly one stdout line `pgarbor: listening on <host>:<port>` (host as passed in
//!      `--host`; port the REAL port; flushed immediately). The connection URL goes to stderr as
//!      `pgarbor: url: postgres://postgres@127.0.0.1:41873/postgres?sslmode=disable` (suppressed by
//!      `--quiet`). Unix-only listeners (no TCP): `pgarbor: listening on <socket path>`.
//!    * `--json`: one line [`crate::reports::ListeningEvent`] on stdout instead of the human line.
//! 7. Unless `--no-registry` (or non-unix): write the discovery file (`serve_registry::write_info`) with
//!    [`crate::reports::ServeInfo`] and start `control::ControlServer`; failures here are warnings on
//!    stderr, never fatal.
//! 8. Block: `server.wait_for(&|| signals::shutdown_requested())` (polls every 50 ms).
//! 9. **Shutdown** (SIGTERM/SIGINT/SIGHUP): stop control server, `Server::shutdown` (stops accepting,
//!    FATAL 57P01 to sessions, waits `shutdown_grace`), remove the discovery file, `db.close()`
//!    (flushes sequence state). Must finish within 10 s and exit 0 (harness-02). `--json`: emit
//!    [`crate::reports::StoppedEvent`]. A second signal during shutdown forces immediate exit 130/143.
//! 10. Never kill another process; never write to the `.pga` except through the engine.
//!
//! Rust panics keep the default hook (`panicked at ...` on stderr, exit 101).
use crate::cli::{ServeArgs, ServeOpts};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::paths::Target;

/// Parameters of a serve invocation after target resolution (shared with `branch serve`).
// CONTRACT
#[derive(Clone, Debug)]
pub struct ServeParams {
    pub target: Target,
    pub opts: ServeOpts,
}

pub fn run(ctx: &mut Ctx, args: &ServeArgs) -> CliResult<Exit> {
    let target = crate::paths::resolve_target(args.file.as_deref(), &args.target)?;
    run_serve(ctx, ServeParams { target, opts: args.opts.clone() })
}

/// The shared implementation (module docs).
pub fn run_serve(ctx: &mut Ctx, params: ServeParams) -> CliResult<Exit> {
    crate::signals::install()?;
    let opts = &params.opts;
    // `-c` settings override the dedicated options, and are validated before the database is opened.
    let settings = command_line_settings(&opts.settings)?;
    let mut host = opts.host.clone();
    let mut max_connections = opts.max_connections;
    let mut max_prepared_transactions = opts.max_prepared_transactions;
    let mut replication_listen = opts.replication_listen.clone();
    let branch_port_range = branch_port_range(&settings)?;
    for (name, value) in &settings {
        match name.to_ascii_lowercase().as_str() {
            "max_connections" => {
                max_connections = value.parse().map_err(|_| CliError::internal("max_connections out of range"))?;
            }
            "max_prepared_transactions" => {
                max_prepared_transactions =
                    value.parse().map_err(|_| CliError::internal("max_prepared_transactions out of range"))?;
            }
            "pgarbor.replication_listen" => {
                replication_listen = Some(value.clone());
            }
            "listen_addresses" => {
                if value == "*" || value.contains(',') {
                    return Err(CliError::from(pgarbor_common::PgError::unimplemented(
                        "SERVE-LISTEN-LIST",
                        "listen_addresses must name one host: a list or \"*\" is not supported, serve binds one address",
                    )));
                }
                host = value.clone();
            }
            _ => {}
        }
    }
    let db = crate::open::open_database(
        &params.target.db_path,
        &crate::open::OpenSpec {
            read_only: opts.read_only,
            max_prepared_transactions,
            settings: settings.clone(),
            ..crate::open::OpenSpec::existing()
        },
    )?;
    let crate::paths::BoundBranch { id: branch_id, name: branch } = crate::paths::bind_listener_branch(&db, &params.target)?;
    if !opts.read_only {
        if let Ok(sweep) = db.engine().branches().sweep_expired(crate::humanize::now_unix_ms(), |_| false) {
            for name in &sweep.deleted {
                ctx.info(&format!("pgarbor: expired branch \"{name}\" deleted"));
            }
            for name in &sweep.purged {
                ctx.info(&format!("pgarbor: expired branch \"{name}\" purged"));
            }
        }
        let _ = db.engine().branches().record_connection(&branch_id, crate::humanize::now_unix_ms());
    }
    if let Some(range) = branch_port_range {
        let recorded = db.engine().branches().all_branch_ports().unwrap_or_default();
        let _allocator = pgarbor_wire::listener::BranchPortAllocator::new(range.start, range.end)
            .map(|a| a.with_recorded(recorded))
            .map_err(CliError::from)?;
        let is_default = db
            .engine()
            .branches()
            .default_branch()
            .ok()
            .flatten()
            .is_some_and(|d| d.id == branch_id);
        if !is_default {
            let _ = db.engine().branches().assign_branch_port(&branch_id, range, |p| {
                std::net::TcpListener::bind((host.as_str(), p)).is_err()
            });
        }
        ctx.info(&format!("pgarbor: branch port range enabled: {range}"));
    }
    let mut cfg = pgarbor_wire::ServerConfig::loopback(&branch).with_branch_id(branch_id);
    let setting = |name: &str| settings.iter().rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    use crate::cli::{AuthArg, ClientCertArg};
    use pgarbor_wire::tls::ClientCert;
    use std::path::Path;
    if let Some(path) = setting("hba_file") {
        if opts.auth != AuthArg::Auto || opts.clientcert.is_some() {
            return Err(CliError::refused("hba_file selects authentication; omit --auth and --clientcert"));
        }
        cfg = cfg.with_hba(pgarbor_wire::hba::Rules::load(Path::new(path)).map_err(|e| CliError::refused(e.into_inner().message))?);
    }
    let hba_certs = cfg
        .hba
        .as_ref()
        .is_some_and(|rules| rules.read().unwrap_or_else(|e| e.into_inner()).needs_client_ca());
    let policy = match (opts.auth, opts.clientcert) {
        (AuthArg::Cert, Some(_)) => return Err(CliError::refused("--auth cert already requires verify-full; omit --clientcert")),
        (AuthArg::Cert, None) => Some(ClientCert::VerifyFull),
        (_, Some(ClientCertArg::VerifyFull)) => Some(ClientCert::VerifyFull),
        (_, Some(ClientCertArg::VerifyCa)) => Some(ClientCert::VerifyCa),
        (_, None) => None,
    };
    if setting("ssl") == Some("on") {
        let cert = Path::new(setting("ssl_cert_file").unwrap_or("server.crt"));
        let key = Path::new(setting("ssl_key_file").unwrap_or("server.key"));
        let minimum = setting("ssl_min_protocol_version").unwrap_or("TLSv1.2");
        let crl = setting("ssl_crl_file").map(Path::new);
        if crl.is_some() && policy.is_none() && !hba_certs {
            return Err(CliError::refused("ssl_crl_file requires --clientcert or --auth cert"));
        }
        match (policy, setting("ssl_ca_file")) {
            (None, Some(ca)) if hba_certs => cfg.require_hba_tls(cert, key, minimum, Path::new(ca), crl),
            (None, None) if hba_certs => return Err(CliError::refused("hba_file certificate rules require -c ssl_ca_file=FILE")),
            (Some(mode), Some(ca)) => match crl {
                Some(file) => cfg.require_mutual_tls_with_crl(cert, key, minimum, Path::new(ca), mode, file),
                None => cfg.require_mutual_tls(cert, key, minimum, Path::new(ca), mode),
            },
            (Some(_), None) => return Err(CliError::refused("client certificates require -c ssl_ca_file=FILE")),
            (None, Some(_)) => return Err(CliError::refused("ssl_ca_file requires --clientcert or --auth cert")),
            (None, None) => cfg.require_tls(cert, key, minimum),
        }.map_err(|e| CliError::refused(e.into_inner().message))?;
    } else if hba_certs || policy.is_some() || ["ssl_cert_file", "ssl_key_file", "ssl_min_protocol_version", "ssl_ca_file", "ssl_crl_file"]
        .iter().any(|n| setting(n).is_some()) {
        return Err(CliError::refused("TLS settings require -c ssl=on"));
    }
    let has_ssl_setting = setting("ssl").is_some();
    let has_cli_ssl = opts.ssl_cert.is_some() || opts.ssl_key.is_some() || opts.ssl_ca.is_some();
    if has_ssl_setting && has_cli_ssl {
        return Err(CliError::refused(
            "-c ssl=... conflicts with --ssl-cert/--ssl-key/--ssl-ca",
        ));
    }
    cfg.command_line_gucs = settings;
    cfg.listen = vec![pgarbor_wire::ListenAddr::Tcp { host: host.clone(), port: opts.port }];
    if let Some(dir) = &opts.socket_dir {
        cfg.listen.push(pgarbor_wire::ListenAddr::Unix { dir: dir.clone(), port: opts.port });
    }
    cfg.auth = match opts.auth {
        crate::cli::AuthArg::Auto => pgarbor_wire::AuthPolicy::Auto,
        crate::cli::AuthArg::Cert => pgarbor_wire::AuthPolicy::Cert,
        crate::cli::AuthArg::Trust => pgarbor_wire::AuthPolicy::Trust,
        crate::cli::AuthArg::Password => pgarbor_wire::AuthPolicy::Password,
        crate::cli::AuthArg::Md5 => pgarbor_wire::AuthPolicy::Md5,
        crate::cli::AuthArg::ScramSha256 => pgarbor_wire::AuthPolicy::ScramSha256,
    };
    if opts.auto_branch && opts.read_only {
        return Err(CliError::refused(
            "cannot enable --auto-branch on a --read-only server",
        ));
    }
    cfg.max_connections = max_connections;
    cfg.allow_nonloopback = opts.allow_nonloopback;
    cfg.branch_routing = opts.branch_routing || opts.auto_branch;
    cfg.auto_branch = opts.auto_branch;
    if !has_ssl_setting {
        match (opts.ssl_cert.as_deref(), opts.ssl_key.as_deref(), opts.ssl_ca.as_deref()) {
            (Some(cert), Some(key), ca) => {
                cfg.enable_optional_tls(cert, key, "TLSv1.2", ca)
                    .map_err(|e| CliError::refused(e.into_inner().message))?;
            }
            (None, None, None) => {}
            (None, None, Some(_)) => {
                return Err(CliError::refused("--ssl-ca requires --ssl-cert and --ssl-key"));
            }
            _ => {
                return Err(CliError::refused("both --ssl-cert and --ssl-key must be specified together"));
            }
        }
    }
    if let Some(value) = &opts.statement_timeout {
        cfg.default_gucs.push(("statement_timeout".into(), value.clone()));
    }
    if let Some(path) = &opts.transcript {
        cfg.transcript = Some(pgarbor_wire::transcript::TranscriptHandle(std::sync::Arc::new(
            crate::transcript_file::JsonlFileSink::open(path)?,
        )));
    }
    if replication_listen.is_some() && opts.read_only {
        return Err(CliError::refused(
            "cannot enable --replication-listen on a --read-only server",
        ));
    }
    let repl_cfg = if let Some(ref raw_addr) = replication_listen {
        let (rhost, rport) = pgarbor_repl::parse_listen_addr(raw_addr)
            .map_err(|e| CliError::refused(e.into_inner().message))?;
        let sync_mode = match opts.replication_sync {
            None | Some(crate::cli::ReplicationSyncArg::Off) => pgarbor_repl::SyncReplMode::Async,
            Some(
                crate::cli::ReplicationSyncArg::On
                | crate::cli::ReplicationSyncArg::RemoteWrite
                | crate::cli::ReplicationSyncArg::RemoteApply,
            ) => pgarbor_repl::SyncReplMode::Sync {
                min_standbys: 1,
                timeout: std::time::Duration::from_millis(opts.replication_sync_timeout_ms),
            },
        };
        Some(pgarbor_repl::ReplicationServerConfig {
            host: rhost,
            port: rport,
            sync_mode,
            ..pgarbor_repl::ReplicationServerConfig::default()
        })
    } else {
        None
    };
    cfg.validate()
        .map_err(|e| if e.is_unimplemented() { CliError::from(e) } else { CliError::refused(e.into_inner().message) })?;
    let listening = |port| crate::pid_file::Listening { port, socket_dir: opts.socket_dir.as_deref().and_then(|p| p.to_str()), host: &host };
    struct PidFileGuard(Option<crate::pid_file::PidFile>);
    impl PidFileGuard {
        fn remove(mut self) -> CliResult<()> {
            match self.0.take() {
                Some(pf) => pf.remove(),
                None => Ok(()),
            }
        }
    }
    impl Drop for PidFileGuard {
        fn drop(&mut self) {
            if let Some(pf) = self.0.take() {
                let _ = pf.remove();
            }
        }
    }
    let pid_file = PidFileGuard(Some(crate::pid_file::PidFile::create(&params.target.db_path, &listening(opts.port))?));
    let metrics_port = parse_metrics_port_env()?;
    let audit_log = open_audit_log_env()?;
    let limits = parse_pool_and_quota_env(max_connections)?;
    let metrics_registry = metrics_port.map(|_| std::sync::Arc::new(pgarbor_wire::metrics::MetricsRegistry::new()));
    let repl_server = match repl_cfg {
        Some(rcfg) => {
            let srv = pgarbor_repl::ReplicationServer::start(db.clone(), rcfg)?;
            let hub = srv.hub();
            let metrics_hook = metrics_registry.clone();
            cfg.on_commit = Some(std::sync::Arc::new(move |seq| {
                if let Some(ref m) = metrics_hook { m.inc_commits(); }
                hub.notify_primary_commit(seq);
            }));
            Some(srv)
        }
        None => {
            if let Some(ref m) = metrics_registry {
                let metrics_hook = std::sync::Arc::clone(m);
                cfg.on_commit = Some(std::sync::Arc::new(move |_seq| {
                    metrics_hook.inc_commits();
                }));
            }
            None
        }
    };
    let server = match pgarbor_wire::Server::start(db.clone(), cfg.clone()) {
        Ok(s) => s,
        Err(err) => {
            if let Some(repl) = repl_server {
                let _ = repl.shutdown();
            }
            return Err(err.into());
        }
    };
    if cfg.hba.is_some() {
        let handle = server.handle();
        db.on_config_reload(move || handle.reload_hba());
    }
    let addr = server.tcp_addr().ok_or_else(|| CliError::internal("server has no TCP listener"))?;
    let metrics_server = match (metrics_port, metrics_registry.as_ref()) {
        (Some(port), Some(reg)) => {
            let bind = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            match pgarbor_wire::metrics::spawn_metrics_server(bind, std::sync::Arc::clone(reg), stop) {
                Ok(srv) => {
                    ctx.info(&format!("pgarbor: metrics listening on http://{}", srv.local_addr()));
                    Some(srv)
                }
                Err(err) => {
                    let _ = server.shutdown();
                    if let Some(repl) = repl_server {
                        let _ = repl.shutdown();
                    }
                    return Err(CliError::refused(format!("failed to bind metrics server on {bind}: {err}")));
                }
            }
        }
        _ => None,
    };
    if let Some(pf) = pid_file.0.as_ref() {
        pf.ready(&listening(addr.port()))?;
    }
    if let Some(ref repl) = repl_server {
        ctx.info(&format!("pgarbor: replication listening on {}", repl.local_addr()));
    }
    let url = server.url("postgres", "postgres");
    let socket_dir = opts.socket_dir.as_ref().map(|p| p.display().to_string());
    let mut control = None;
    if !opts.no_registry {
        let canonical = std::fs::canonicalize(&params.target.db_path)
            .unwrap_or_else(|_| params.target.db_path.clone());
        let info = crate::reports::ServeInfo {
            format: crate::serve_registry::INFO_FORMAT.into(),
            pid: std::process::id(),
            db_path: canonical.display().to_string(),
            db_uuid: db.engine().container().db_uuid().to_hyphenated(),
            started_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            listeners: vec![crate::reports::ListenerInfo {
                branch: branch.clone(),
                branch_id: Some(branch_id.to_hyphenated()),
                host: host.clone(),
                port: addr.port(),
                socket_dir: socket_dir.clone(),
                on_demand: false,
            }],
            control: None,
            branch_routing: cfg.branch_routing,
            auto_branch: cfg.auto_branch,
        };
        if let Err(e) = crate::serve_registry::write_info(&params.target.db_path, &info) {
            ctx.info(&format!("pgarbor: warning: {e}"));
        } else {
            match crate::control::ControlServer::start(
                db.clone(),
                crate::control::ControlConfig {
                    db_path: params.target.db_path.clone(),
                    primary_branch: branch.clone(),
                    primary_branch_id: branch_id,
                    primary_host: host.clone(),
                    primary_port: addr.port(),
                    template: cfg,
                },
            ) {
                Ok(c) => control = Some(c),
                Err(e) => ctx.info(&format!("pgarbor: warning: {e}")),
            }
        }
    }
    if ctx.json {
        ctx.emit_json_line(&crate::reports::ListeningEvent {
            event: "listening",
            host: host.clone(),
            port: addr.port(),
            url: url.clone(),
            socket_dir,
            branch,
            pid: std::process::id(),
            db_path: params.target.db_path.display().to_string(),
        })?;
    } else {
        ctx.out_line(&format!("pgarbor: listening on {}:{}", host, addr.port()));
        ctx.info(&format!("pgarbor: url: {url}"));
    }
    let listen_label = format!("{host}:{}", addr.port());
    if let Some(ref audit) = audit_log {
        let _ = audit.append(pgarbor_wire::audit_log::AuditEvent {
            event: "server_start".into(),
            branch: server.config().branch.clone(),
            client: listen_label.clone(),
            detail: format!("pid={}", std::process::id()),
            ..pgarbor_wire::audit_log::AuditEvent::default()
        });
    }
    if let Some(ref pool) = limits.pool {
        ctx.info(&format!("pgarbor: pooler configured: mode={}, size={}", pool.mode, pool.max_backends));
    }
    if let Some(bytes) = limits.quota.max_delta_bytes {
        ctx.info(&format!("pgarbor: branch disk-delta quota: {bytes} bytes"));
    }
    if let Some(ttl) = limits.quota.idle_ttl {
        ctx.info(&format!("pgarbor: branch idle TTL: {}s", ttl.as_secs()));
    }
    if limits.quota.idle_ttl.is_some() {
        limits.activity_tracker.touch(&server.config().branch, crate::humanize::now_unix_ms());
    }
    let sweep_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sweep_thread = if !opts.read_only {
        let stop_flag = std::sync::Arc::clone(&sweep_stop);
        let sweep_db = db.clone();
        let sweep_handle = server.handle();
        let sweep_tracker = limits.activity_tracker.clone();
        std::thread::Builder::new()
            .name("pgarbor-branch-sweep".into())
            .spawn(move || {
                let mut waited = 0u32;
                while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    waited += 1;
                    if waited >= 1200 {
                        waited = 0;
                        let now = crate::humanize::now_unix_ms();
                        let _ = sweep_db.engine().branches().sweep_expired(now, |id| {
                            let active = sweep_handle.has_sessions_on_branch(&id.to_hyphenated());
                            if active { sweep_tracker.touch(&id.to_hyphenated(), now); }
                            active
                        });
                    }
                }
            })
            .ok()
    } else {
        None
    };
    struct SighupReloadGuard(bool);
    impl Drop for SighupReloadGuard {
        fn drop(&mut self) {
            if self.0 {
                crate::signals::set_sighup_reload(false);
            }
        }
    }
    let reload_handle = server.config().hba.is_some().then(|| server.handle());
    let tls_reload = server.config().tls_identity.as_ref().map(|id| id.reloadable());
    let sighup_enabled = reload_handle.is_some() || tls_reload.is_some();
    let _sighup_guard = SighupReloadGuard(sighup_enabled);
    if sighup_enabled {
        crate::signals::set_sighup_reload(true);
    }
    let closing = std::cell::Cell::new(0);
    let waited = server.wait_for(&|| {
        if let Some(ref m) = metrics_registry {
            m.set_active_connections(server.connection_count() as i64);
        }
        if sighup_enabled && crate::signals::take_reload_request() {
            if let Some(ref handle) = reload_handle {
                match handle.reload_hba() {
                    Ok(()) => {
                        eprintln!("pgarbor: reloaded pg_hba.conf");
                        audit_reload(&audit_log, &server.config().branch, &listen_label, "hba_reload", "ok");
                    }
                    Err(err) => {
                        eprintln!("pgarbor: failed to reload pg_hba.conf: {err}");
                        audit_reload(&audit_log, &server.config().branch, &listen_label, "hba_reload_failed", &err.to_string());
                    }
                }
            }
            if let Some(ref tls) = tls_reload {
                match tls.reload() {
                    Ok(()) => {
                        eprintln!("pgarbor: reloaded TLS configuration");
                        audit_reload(&audit_log, &server.config().branch, &listen_label, "tls_reload", "ok");
                    }
                    Err(err) => {
                        eprintln!("pgarbor: failed to reload TLS configuration: {err}");
                        audit_reload(&audit_log, &server.config().branch, &listen_label, "tls_reload_failed", &err.to_string());
                    }
                }
            }
        }
        let stop = crate::signals::shutdown_requested();
        if stop { closing.set(server.connection_count()); }
        stop
    });
    sweep_stop.store(true, std::sync::atomic::Ordering::Release);
    if let Some(t) = sweep_thread {
        let _ = t.join();
    }
    if let Some(c) = control { c.stop()?; }
    server.shutdown()?;
    if let Some(ms) = metrics_server { ms.shutdown(); }
    if let Some(repl) = repl_server { repl.shutdown()?; }
    if let Some(ref audit) = audit_log {
        let closed = closing.get().saturating_sub(server.connection_count());
        let _ = audit.append(pgarbor_wire::audit_log::AuditEvent {
            event: "server_stop".into(),
            branch: server.config().branch.clone(),
            client: listen_label,
            detail: format!("signal={},connections_closed={closed}", crate::signals::last_signal()),
            ..pgarbor_wire::audit_log::AuditEvent::default()
        });
    }
    if !opts.no_registry { crate::serve_registry::remove_info(&params.target.db_path)?; }
    pid_file.remove()?;
    db.close()?;
    waited?;
    if ctx.json {
        ctx.emit_json_line(&crate::reports::StoppedEvent {
            event: "stopped",
            signal: match crate::signals::last_signal() { 0 => None, n => Some(n) },
            connections_closed: closing.get().saturating_sub(server.connection_count()),
        })?;
    }
    Ok(Exit::OK)
}

/// Server-level settings that serve applies itself (`command_line_settings`, `run_serve`).
const SERVED_SERVER_SETTINGS: &[&str] = &[
    "fsync",
    "max_connections",
    "max_prepared_transactions",
    "listen_addresses",
    "wal_level",
    "pgarbor.branch_ports",
    "pgarbor.replication_listen",
    "hba_file",
    "ssl",
    "ssl_cert_file",
    "ssl_key_file",
    "ssl_min_protocol_version",
    "ssl_ca_file",
    "ssl_crl_file",
];

/// Extract the configured `--branch-ports START-END` range from `-c pgarbor.branch_ports=...`.
pub fn branch_port_range(settings: &[(String, String)]) -> CliResult<Option<pgarbor_branches::options::BranchPortRange>> {
    for (name, value) in settings.iter().rev() {
        if name.eq_ignore_ascii_case("pgarbor.branch_ports") {
            return pgarbor_branches::options::BranchPortRange::parse(value)
                .map(Some)
                .map_err(CliError::from);
        }
    }
    Ok(None)
}

/// Validate `-c name=value` settings the way the server applies them at start, and return them in
/// their SHOW form.
fn command_line_settings(raw: &[String]) -> CliResult<Vec<(String, String)>> {
    let table = pgarbor::GucTable::new(true);
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let Some((name, value)) = item.split_once('=') else {
            return Err(CliError::refused(format!("invalid -c setting \"{item}\": expected name=value")));
        };
        if name.eq_ignore_ascii_case("pgarbor.branch_ports") {
            let range = pgarbor_branches::options::BranchPortRange::parse(value).map_err(CliError::from)?;
            out.push((name.to_string(), range.to_string()));
            continue;
        }
        if name.eq_ignore_ascii_case("pgarbor.replication_listen") {
            let (h, p) = pgarbor_repl::parse_listen_addr(value)
                .map_err(|e| CliError::refused(e.into_inner().message))?;
            let formatted = if h.contains(':') { format!("[{h}]:{p}") } else { format!("{h}:{p}") };
            out.push((name.to_string(), formatted));
            continue;
        }
        table.apply_command_line(name, value)?;
        // A server-level setting is reported only where serve applies it; the session settings
        // (SET-able by clients) take effect in every session.
        let session_level = pgarbor::guc_def::find_def(name)
            .is_some_and(|d| matches!(d.context, pgarbor::guc_def::GucContext::User | pgarbor::guc_def::GucContext::Superuser));
        // The autovacuum settings are read from the database's options.
        let autovacuum = name.to_ascii_lowercase().starts_with("autovacuum") || name.eq_ignore_ascii_case("allow_alter_system");
        if !session_level && !autovacuum && !SERVED_SERVER_SETTINGS.iter().any(|s| s.eq_ignore_ascii_case(name)) {
            return Err(CliError::from(pgarbor_common::PgError::unimplemented(
                "SERVE-SERVER-SETTING",
                format!("server setting \"{name}\" at start"),
            )));
        }
        out.push((name.to_string(), table.show(name)?));
    }
    Ok(out)
}

#[derive(Clone, Debug, Default)]
struct ServePoolAndQuota {
    pool: Option<pgarbor_wire::pool::PoolConfig>,
    quota: pgarbor_branches::quota::QuotaPolicy,
    activity_tracker: pgarbor_branches::quota::BranchActivityTracker,
}

fn read_optional_env_utf8(name: &str) -> CliResult<Option<String>> {
    let Some(raw) = std::env::var_os(name) else {
        return Ok(None);
    };
    raw.into_string()
        .map(Some)
        .map_err(|_| CliError::refused(format!("invalid {name}: must be valid UTF-8")))
}

fn parse_pool_mode_str(raw: &str) -> CliResult<Option<pgarbor_wire::pool::PoolMode>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    pgarbor_wire::pool::PoolMode::parse(trimmed)
        .map(Some)
        .map_err(|e| CliError::refused(format!("invalid PGARBOR_POOL_MODE \"{raw}\": {e}")))
}

fn parse_positive_u64_str(name: &str, raw: &str) -> CliResult<Option<u64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<u64>() {
        Ok(n) if n >= 1 => Ok(Some(n)),
        _ => Err(CliError::refused(format!("invalid {name} \"{raw}\": expected positive integer >= 1"))),
    }
}

fn parse_pool_size_str(raw: &str) -> CliResult<Option<usize>> {
    let Some(n) = parse_positive_u64_str("PGARBOR_POOL_SIZE", raw)? else {
        return Ok(None);
    };
    usize::try_from(n)
        .map(Some)
        .map_err(|_| CliError::refused(format!("invalid PGARBOR_POOL_SIZE \"{raw}\": value out of range")))
}

fn parse_branch_quota_mb_str(raw: &str) -> CliResult<Option<u64>> {
    let Some(mb) = parse_positive_u64_str("PGARBOR_BRANCH_QUOTA_MB", raw)? else {
        return Ok(None);
    };
    mb.checked_mul(1024 * 1024)
        .map(Some)
        .ok_or_else(|| CliError::refused(format!("invalid PGARBOR_BRANCH_QUOTA_MB \"{raw}\": byte size overflow")))
}

fn parse_branch_idle_ttl_secs_str(raw: &str) -> CliResult<Option<std::time::Duration>> {
    Ok(parse_positive_u64_str("PGARBOR_BRANCH_IDLE_TTL_SECS", raw)?.map(std::time::Duration::from_secs))
}

fn parse_pool_and_quota_env(default_max_conns: usize) -> CliResult<ServePoolAndQuota> {
    let mode = read_optional_env_utf8("PGARBOR_POOL_MODE")?.map(|s| parse_pool_mode_str(&s)).transpose()?.flatten();
    let size = read_optional_env_utf8("PGARBOR_POOL_SIZE")?.map(|s| parse_pool_size_str(&s)).transpose()?.flatten();
    let max_delta_bytes = read_optional_env_utf8("PGARBOR_BRANCH_QUOTA_MB")?.map(|s| parse_branch_quota_mb_str(&s)).transpose()?.flatten();
    let idle_ttl = read_optional_env_utf8("PGARBOR_BRANCH_IDLE_TTL_SECS")?.map(|s| parse_branch_idle_ttl_secs_str(&s)).transpose()?.flatten();
    let pool = if mode.is_some() || size.is_some() {
        let mut cfg = pgarbor_wire::pool::PoolConfig::default();
        if let Some(m) = mode { cfg.mode = m; }
        cfg.max_backends = size.unwrap_or_else(|| if default_max_conns > 0 { default_max_conns } else { cfg.max_backends });
        cfg.validate().map_err(|e| CliError::refused(e.to_string()))?;
        Some(cfg)
    } else {
        None
    };
    Ok(ServePoolAndQuota {
        pool,
        quota: pgarbor_branches::quota::QuotaPolicy { max_delta_bytes, idle_ttl, exempt_branches: Vec::new() },
        activity_tracker: pgarbor_branches::quota::BranchActivityTracker::new(),
    })
}

fn parse_metrics_port_str(raw: &str) -> CliResult<Option<u16>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u16>()
        .map(Some)
        .map_err(|_| CliError::refused(format!("invalid PGARBOR_METRICS_PORT \"{raw}\": expected port 0..=65535")))
}

fn parse_metrics_port_env() -> CliResult<Option<u16>> {
    let Some(raw) = std::env::var_os("PGARBOR_METRICS_PORT") else {
        return Ok(None);
    };
    let text = raw
        .into_string()
        .map_err(|_| CliError::refused("invalid PGARBOR_METRICS_PORT: must be valid UTF-8"))?;
    parse_metrics_port_str(&text)
}

fn open_audit_log_env() -> CliResult<Option<pgarbor_wire::audit_log::AuditLog>> {
    let Some(raw) = std::env::var_os("PGARBOR_AUDIT_LOG") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    pgarbor_wire::audit_log::AuditLog::open(std::path::Path::new(&raw))
        .map(Some)
        .map_err(|e| CliError::refused(e.into_inner().message))
}

fn audit_reload(
    audit_log: &Option<pgarbor_wire::audit_log::AuditLog>,
    branch: &str,
    client: &str,
    event: &str,
    detail: &str,
) {
    if let Some(audit) = audit_log {
        let _ = audit.append(pgarbor_wire::audit_log::AuditEvent {
            event: event.into(),
            branch: branch.into(),
            client: client.into(),
            detail: detail.into(),
            ..pgarbor_wire::audit_log::AuditEvent::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_metrics_port_handles_empty_valid_and_invalid() {
        assert_eq!(parse_metrics_port_str("").expect("empty"), None);
        assert_eq!(parse_metrics_port_str("   ").expect("whitespace"), None);
        assert_eq!(parse_metrics_port_str("9090").expect("valid"), Some(9090));
        assert_eq!(parse_metrics_port_str("0").expect("ephemeral"), Some(0));
        assert!(parse_metrics_port_str("70000").is_err());
        assert!(parse_metrics_port_str("abc").is_err());
    }

    #[test]
    fn parse_pool_and_quota_env_helpers_validate_inputs() {
        use pgarbor_wire::pool::PoolMode;
        assert_eq!(parse_pool_mode_str("").expect("empty"), None);
        assert_eq!(parse_pool_mode_str("session").expect("session"), Some(PoolMode::Session));
        assert_eq!(parse_pool_mode_str(" Transaction ").expect("txn"), Some(PoolMode::Transaction));
        assert!(parse_pool_mode_str("bogus").is_err());

        assert_eq!(parse_pool_size_str("  ").expect("empty"), None);
        assert_eq!(parse_pool_size_str("8").expect("valid"), Some(8));
        assert!(parse_pool_size_str("0").is_err());
        assert!(parse_pool_size_str("-1").is_err());
        assert!(parse_pool_size_str("abc").is_err());

        assert_eq!(parse_branch_quota_mb_str("").expect("empty"), None);
        assert_eq!(parse_branch_quota_mb_str("64").expect("valid"), Some(64 * 1024 * 1024));
        assert!(parse_branch_quota_mb_str("0").is_err());
        assert!(parse_branch_quota_mb_str("99999999999999999").is_err());

        assert_eq!(parse_branch_idle_ttl_secs_str("").expect("empty"), None);
        assert_eq!(parse_branch_idle_ttl_secs_str("300").expect("valid"), Some(std::time::Duration::from_secs(300)));
        assert!(parse_branch_idle_ttl_secs_str("0").is_err());
        assert!(parse_branch_idle_ttl_secs_str("nope").is_err());
    }
}
