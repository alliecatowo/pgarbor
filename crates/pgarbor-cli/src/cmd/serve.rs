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

fn resolve_listen_info(server: &pgarbor_wire::Server, primary_host: &str, default_port: u16) -> CliResult<(u16, String)> {
    match (server.tcp_addr(), server.unix_paths().first()) {
        (Some(a), _) => Ok((a.port(), crate::serve_runtime::format_host_port(primary_host, a.port()))),
        (None, Some(p)) => {
            let port = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(".s.PGSQL.")).and_then(|s| s.parse().ok()).unwrap_or(default_port);
            Ok((port, p.display().to_string()))
        }
        (None, None) => Err(CliError::internal("server has no listener")),
    }
}

pub fn run(ctx: &mut Ctx, args: &ServeArgs) -> CliResult<Exit> {
    let target = crate::paths::resolve_target(args.file.as_deref(), &args.target)?;
    run_serve(ctx, ServeParams { target, opts: args.opts.clone() })
}

#[path = "serve_run.rs"]
mod serve_run;

/// The shared implementation (module docs).
pub fn run_serve(ctx: &mut Ctx, params: ServeParams) -> CliResult<Exit> {
    crate::signals::install()?;
    let opts = &params.opts;
    // `-c` settings override the dedicated options, and are validated before the database is opened.
    let settings = command_line_settings(&opts.settings)?;
    let resolved = serve_run::resolve_serve_opts(opts, &settings)?;
    let db = crate::open::open_database(
        &params.target.db_path,
        &crate::open::OpenSpec {
            read_only: opts.read_only,
            max_prepared_transactions: resolved.max_prepared_transactions,
            settings: settings.clone(),
            ..crate::open::OpenSpec::existing()
        },
    )?;
    let crate::paths::BoundBranch { id: branch_id, name: branch } = crate::paths::bind_listener_branch(&db, &params.target)?;
    serve_run::sweep_and_record_branch(ctx, &db, branch_id, opts.read_only);
    let listen_hosts = crate::serve_runtime::parse_listen_addresses(&resolved.host);
    let primary_host = listen_hosts.first().cloned().unwrap_or_default();
    if let Some(range) = resolved.branch_port_range {
        serve_run::setup_branch_port(ctx, &db, branch_id, &resolved.host, &listen_hosts, range)?;
    }
    let mut cfg = pgarbor_wire::ServerConfig::loopback(&branch).with_branch_id(branch_id);
    let has_ssl_setting = serve_run::configure_hba_and_tls(opts, &settings, &mut cfg)?;
    cfg.command_line_gucs = settings;
    cfg.listen = listen_hosts.iter().map(|h| pgarbor_wire::ListenAddr::Tcp { host: h.clone(), port: opts.port }).collect();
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
        crate::cli::AuthArg::Oidc => pgarbor_wire::AuthPolicy::Oidc,
    };
    if opts.auto_branch && opts.read_only {
        return Err(CliError::refused(
            "cannot enable --auto-branch on a --read-only server",
        ));
    }
    cfg.max_connections = resolved.max_connections;
    cfg.reserved_connections = resolved.reserved_connections;
    cfg.superuser_reserved_connections = resolved.superuser_reserved_connections;
    cfg.startup_timeout = resolved.startup_timeout;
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
    let repl_cfg = serve_run::build_repl_config(opts, resolved.replication_listen.as_deref(), &cfg.command_line_gucs)?;
    cfg.oidc = crate::serve_runtime::parse_oidc_env()?;
    cfg.masking = crate::serve_runtime::load_masking_config(opts.masking_config.as_deref())?;
    cfg.validate()
        .map_err(|e| if e.is_unimplemented() { CliError::from(e) } else { CliError::refused(e.into_inner().message) })?;
    let listening = |port| crate::pid_file::Listening { port, socket_dir: opts.socket_dir.as_deref().and_then(|p| p.to_str()), host: &primary_host };
    let pid_file = crate::pid_file::PidFileGuard::create(&params.target.db_path, &listening(opts.port))?;
    let postmaster_pid_path = crate::pid_file::path(&params.target.db_path);
    let external_pid = resolved
        .external_pid_file
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|p| crate::pid_file::ExternalPidFileGuard::create_with_conflict_check(p, &postmaster_pid_path))
        .transpose()?;
    if let Some(name) = resolved.cluster_name.as_deref().filter(|s| !s.is_empty()) {
        ctx.info(&format!("pgarbor: cluster_name: {name}"));
    }
    let metrics_port = crate::serve_runtime::parse_metrics_port_env()?;
    let audit_log = crate::serve_runtime::open_audit_log_env()?;
    let limits = crate::serve_runtime::parse_pool_and_quota_env(resolved.max_connections)?;
    let online_gc = crate::serve_runtime::parse_online_gc_env()?;
    let metrics_registry = metrics_port.map(|_| std::sync::Arc::new(pgarbor_wire::metrics::MetricsRegistry::new()));
    cfg.metrics = metrics_registry.clone();
    cfg.audit_log = audit_log.clone();
    if let Some(ref pool_cfg) = limits.pool {
        cfg.pool = Some(crate::serve_runtime::build_connection_pool(pool_cfg)?);
    }
    cfg.branch_session_check =
        crate::serve_runtime::build_branch_session_check(&db, &limits.quota, &limits.activity_tracker);
    let repl_server = serve_run::start_repl_server(&db, &mut cfg, &metrics_registry, repl_cfg)?;
    let server = match pgarbor_wire::Server::start(db.clone(), cfg.clone()) {
        Ok(s) => s,
        Err(err) => {
            if let Some(repl) = repl_server {
                let _ = repl.shutdown();
            }
            return Err(err.into());
        }
    };
    crate::serve_runtime::install_config_reload_hook(
        &db,
        server.handle(),
        cfg.hba.is_some(),
        cfg.tls_identity.is_some(),
    );
    let (real_port, listen_label) = resolve_listen_info(&server, &primary_host, opts.port)?;
    let (metrics_server, repl_server) =
        serve_run::start_metrics_server(ctx, metrics_port, metrics_registry.as_ref(), &server, repl_server)?;
    pid_file.ready(&listening(real_port))?;
    if let Some(ref repl) = repl_server {
        ctx.info(&format!("pgarbor: replication listening on {}", repl.local_addr()));
    }
    let url = server.url("postgres", "postgres");
    let socket_dir = opts.socket_dir.as_ref().map(|p| p.display().to_string());
    let control = if opts.no_registry {
        None
    } else {
        serve_run::start_registry_and_control(
            ctx,
            &db,
            serve_run::RegistryContext {
                db_path: &params.target.db_path,
                branch: &branch,
                branch_id,
                primary_host: &primary_host,
                real_port,
                socket_dir: socket_dir.as_deref(),
                cfg,
            },
        )
    };
    if ctx.json {
        ctx.emit_json_line(&crate::reports::ListeningEvent {
            event: "listening",
            host: primary_host.clone(),
            port: real_port,
            url: url.clone(),
            socket_dir,
            branch,
            pid: std::process::id(),
            db_path: params.target.db_path.display().to_string(),
        })?;
    } else {
        ctx.out_line(&format!("pgarbor: listening on {listen_label}"));
        ctx.info(&format!("pgarbor: url: {url}"));
    }
    if let Some(ref audit) = audit_log {
        let _ = audit.append(pgarbor_wire::audit_log::AuditEvent {
            event: "server_start".into(),
            branch: server.config().branch.clone(),
            client: listen_label.clone(),
            detail: format!("pid={}", std::process::id()),
            ..pgarbor_wire::audit_log::AuditEvent::default()
        });
    }
    let (sweep_stop, sweep_thread, reclaim_worker) = crate::serve_runtime::start_runtime_workers(
        ctx,
        &db,
        opts.read_only,
        &server.config().branch,
        server.handle(),
        &limits,
        online_gc.as_ref(),
    );
    let (waited, closing) = serve_run::wait_for_shutdown(&server, &metrics_registry, &audit_log, &listen_label);
    if let Some(w) = reclaim_worker {
        w.stop();
    }
    sweep_stop.store(true, std::sync::atomic::Ordering::Release);
    if let Some(t) = sweep_thread {
        let _ = t.join();
    }
    if let Some(c) = control { c.stop()?; }
    server.shutdown()?;
    if let Some(ms) = metrics_server { ms.shutdown(); }
    if let Some(repl) = repl_server { repl.shutdown()?; }
    if let Some(ref audit) = audit_log {
        let closed = closing.saturating_sub(server.connection_count());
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
    if let Some(ep) = external_pid { ep.remove()?; }
    db.close()?;
    waited?;
    if ctx.json {
        ctx.emit_json_line(&crate::reports::StoppedEvent {
            event: "stopped",
            signal: match crate::signals::last_signal() { 0 => None, n => Some(n) },
            connections_closed: closing.saturating_sub(server.connection_count()),
        })?;
    }
    Ok(Exit::OK)
}

/// Server-level settings that serve applies itself (`command_line_settings`, `run_serve`).
const SERVED_SERVER_SETTINGS: &[&str] = &[
    "authentication_timeout",
    "fsync",
    "max_connections",
    "max_prepared_transactions",
    "max_notify_queue_pages",
    "max_pred_locks_per_transaction",
    "max_locks_per_transaction",
    "max_logical_replication_workers",
    "reserved_connections",
    "superuser_reserved_connections",
    "listen_addresses",
    "wal_level",
    "pgarbor.branch_ports",
    "pgarbor.replication_listen",
    "hba_file",
    "ident_file",
    "ssl",
    "ssl_cert_file",
    "ssl_key_file",
    "ssl_min_protocol_version",
    "ssl_ca_file",
    "ssl_crl_file",
    "ssl_crl_dir",
    "ssl_ciphers",
    "ssl_tls13_ciphers",
    "ssl_prefer_server_ciphers",
    "tcp_keepalives_idle",
    "tcp_keepalives_interval",
    "tcp_keepalives_count",
    "trace_connection_negotiation",
    "pre_auth_delay",
    "post_auth_delay",
    "external_pid_file",
    "cluster_name",
    "synchronous_standby_names",
    "synchronized_standby_slots",
    "sync_replication_slots",
    "archive_timeout",
    "io_combine_limit",
    "io_max_combine_limit",
    "io_method",
    "io_max_concurrency",
    "io_workers",
    "extension_control_path",
    "synchronize_seqscans",
    "ignore_system_indexes",
    "backtrace_functions",
    "debug_logical_replication_streaming",
    "lc_messages",
    "lc_monetary",
    "lc_numeric",
    "lc_time",
    "hot_standby_feedback",
    "primary_slot_name",
    "log_connections",
    "log_hostname",
    "log_line_prefix",
    "log_timezone",
    "log_recovery_conflict_waits",
    "log_startup_progress_interval",
    "max_active_replication_origins",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn served_server_settings_accepts_runtime_honored_gucs_and_rejects_unserved() {
        let valid = [
            "hot_standby_feedback=on",
            "primary_slot_name=slot_1",
            "log_connections=all",
            "log_hostname=on",
            "log_line_prefix=%m [%p] ",
            "log_timezone=UTC",
            "log_recovery_conflict_waits=on",
            "log_startup_progress_interval=5s",
            "max_active_replication_origins=4",
        ];
        for pair in valid {
            let parsed = command_line_settings(&[pair.to_string()])
                .unwrap_or_else(|e| panic!("expected {pair} to be accepted, got {e:?}"));
            assert_eq!(parsed.len(), 1, "{pair}");
        }
        let err = command_line_settings(&["max_active_replication_origins=-1".to_string()])
            .expect_err("negative max_active_replication_origins must be rejected");
        assert!(err.message.contains("max_active_replication_origins"), "{}", err.message);
        let unserved = command_line_settings(&["shared_buffers=256MB".to_string()])
            .expect_err("unserved server setting must remain fail-closed");
        assert_eq!(unserved.sqlstate.as_deref(), Some("0A000"), "{unserved:?}");
    }
}
