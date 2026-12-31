//! Helpers extracted from `serve::run_serve` (settings, TLS/HBA, replication, registry, wait loop).
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pgarbor_branches::options::BranchPortRange;
use pgarbor_common::BranchId;
use pgarbor_wire::audit_log::AuditLog;
use pgarbor_wire::metrics::{MetricsRegistry, MetricsServer};
use pgarbor_wire::tls::ClientCert;

use crate::cli::{AuthArg, ClientCertArg, ReplicationSyncArg, ServeOpts};
use crate::ctx::{CliError, CliResult, Ctx};

pub(super) struct ResolvedServeOpts {
    pub(super) host: String,
    pub(super) max_connections: usize,
    pub(super) reserved_connections: usize,
    pub(super) superuser_reserved_connections: usize,
    pub(super) startup_timeout: std::time::Duration,
    pub(super) max_prepared_transactions: usize,
    pub(super) replication_listen: Option<String>,
    pub(super) branch_port_range: Option<BranchPortRange>,
    pub(super) external_pid_file: Option<String>,
    pub(super) cluster_name: Option<String>,
}

pub(super) fn resolve_serve_opts(
    opts: &ServeOpts,
    settings: &[(String, String)],
) -> CliResult<ResolvedServeOpts> {
    let mut host = opts.host.clone();
    let mut max_connections = opts.max_connections;
    let mut reserved_connections: usize = 0;
    let mut explicit_superuser_reserved: Option<usize> = None;
    let mut startup_timeout = std::time::Duration::from_secs(60);
    let mut max_prepared_transactions = opts.max_prepared_transactions;
    let mut replication_listen = opts.replication_listen.clone();
    let mut external_pid_file: Option<String> = None;
    let mut cluster_name: Option<String> = None;
    let branch_port_range = super::branch_port_range(settings)?;
    let _locale = pgarbor_wire::locale_config::LocaleConfig::from_settings(
        settings.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    )
    .map_err(|e| CliError::refused(e.into_inner().message))?;
    for (name, value) in settings {
        match name.to_ascii_lowercase().as_str() {
            "max_connections" => {
                max_connections = value.parse().map_err(|_| CliError::internal("max_connections out of range"))?;
            }
            "reserved_connections" => {
                reserved_connections =
                    value.parse().map_err(|_| CliError::internal("reserved_connections out of range"))?;
            }
            "superuser_reserved_connections" => {
                let parsed: usize = value
                    .parse()
                    .map_err(|_| CliError::internal("superuser_reserved_connections out of range"))?;
                explicit_superuser_reserved = Some(parsed);
            }
            "authentication_timeout" => {
                let def = pgarbor::guc_def::find_def("authentication_timeout")
                    .ok_or_else(|| CliError::internal("missing authentication_timeout GUC definition"))?;
                let secs = pgarbor::guc_value::parse_int(def, value).map_err(CliError::from)?;
                startup_timeout = std::time::Duration::from_secs(secs.max(1) as u64);
            }
            "max_prepared_transactions" => {
                max_prepared_transactions =
                    value.parse().map_err(|_| CliError::internal("max_prepared_transactions out of range"))?;
            }
            "pgarbor.replication_listen" => {
                replication_listen = Some(value.clone());
            }
            "listen_addresses" => {
                host = value.clone();
            }
            "external_pid_file" => {
                external_pid_file = Some(value.clone());
            }
            "cluster_name" => {
                cluster_name = Some(value.clone());
            }
            _ => {}
        }
    }
    let superuser_reserved_connections = match explicit_superuser_reserved {
        Some(v) => v,
        None if max_connections > 3usize.saturating_add(reserved_connections) => 3,
        None => 0,
    };
    Ok(ResolvedServeOpts {
        host,
        max_connections,
        reserved_connections,
        superuser_reserved_connections,
        startup_timeout,
        max_prepared_transactions,
        replication_listen,
        branch_port_range,
        external_pid_file,
        cluster_name,
    })
}

pub(super) fn sweep_and_record_branch(
    ctx: &mut Ctx,
    db: &pgarbor::Database,
    branch_id: BranchId,
    read_only: bool,
) {
    if !read_only {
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
}

pub(super) fn setup_branch_port(
    ctx: &mut Ctx,
    db: &pgarbor::Database,
    branch_id: BranchId,
    host: &str,
    listen_hosts: &[String],
    range: BranchPortRange,
) -> CliResult<()> {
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
        let probe_hosts = if listen_hosts.is_empty() { vec![host.to_string()] } else { listen_hosts.to_vec() };
        let _ = db.engine().branches().assign_branch_port(&branch_id, range, |p| {
            probe_hosts.iter().any(|h| std::net::TcpListener::bind((h.as_str(), p)).is_err())
        });
    }
    ctx.info(&format!("pgarbor: branch port range enabled: {range}"));
    Ok(())
}

pub(super) fn configure_hba_and_tls(
    opts: &ServeOpts,
    settings: &[(String, String)],
    cfg: &mut pgarbor_wire::ServerConfig,
) -> CliResult<bool> {
    let setting = |name: &str| settings.iter().rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    if let Some(path) = setting("hba_file") {
        if opts.auth != AuthArg::Auto || opts.clientcert.is_some() {
            return Err(CliError::refused("hba_file selects authentication; omit --auth and --clientcert"));
        }
        let rules = match setting("ident_file") {
            Some(ident) => pgarbor_wire::hba::Rules::load_with_ident(Path::new(path), Path::new(ident)),
            None => pgarbor_wire::hba::Rules::load(Path::new(path)),
        }
        .map_err(|e| CliError::refused(e.into_inner().message))?;
        *cfg = cfg.clone().with_hba(rules);
    } else if setting("ident_file").is_some() {
        return Err(CliError::refused("ident_file requires hba_file"));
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
    cfg.tcp_keepalive = pgarbor_wire::tcp_keepalive::TcpKeepaliveConfig::from_settings(
        settings.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    )
    .map_err(|e| CliError::refused(e.into_inner().message))?;
    if setting("ssl") == Some("on") {
        let cert = Path::new(setting("ssl_cert_file").unwrap_or("server.crt"));
        let key = Path::new(setting("ssl_key_file").unwrap_or("server.key"));
        let minimum = setting("ssl_min_protocol_version").unwrap_or("TLSv1.2");
        let crl = setting("ssl_crl_file").filter(|s| !s.trim().is_empty()).map(Path::new);
        let crl_dir = setting("ssl_crl_dir").filter(|s| !s.trim().is_empty()).map(Path::new);
        if let Some(v) = setting("ssl_ciphers") {
            cfg.cipher_policy.ssl_ciphers = v.to_owned();
        }
        if let Some(v) = setting("ssl_tls13_ciphers") {
            cfg.cipher_policy.ssl_tls13_ciphers = v.to_owned();
        }
        if let Some(v) = setting("ssl_prefer_server_ciphers")
            && let Some(b) = pgarbor::guc_value::parse_bool(v).map_err(CliError::from)?
        {
            cfg.cipher_policy.prefer_server_ciphers = b;
        }
        if (crl.is_some() || crl_dir.is_some()) && policy.is_none() && !hba_certs {
            let msg = if crl_dir.is_some() && crl.is_none() {
                "ssl_crl_dir requires --clientcert or --auth cert"
            } else {
                "ssl_crl_file requires --clientcert or --auth cert"
            };
            return Err(CliError::refused(msg));
        }
        let crls = pgarbor_wire::tls::CrlSources { file: crl, dir: crl_dir };
        match (policy, setting("ssl_ca_file")) {
            (None, Some(ca)) if hba_certs => cfg.require_hba_tls_with_crls(cert, key, minimum, Path::new(ca), crls),
            (None, None) if hba_certs => return Err(CliError::refused("hba_file certificate rules require -c ssl_ca_file=FILE")),
            (Some(mode), Some(ca)) => cfg.require_mutual_tls_with_crls(cert, key, minimum, Path::new(ca), mode, crls),
            (Some(_), None) => return Err(CliError::refused("client certificates require -c ssl_ca_file=FILE")),
            (None, Some(_)) => return Err(CliError::refused("ssl_ca_file requires --clientcert or --auth cert")),
            (None, None) => cfg.require_tls(cert, key, minimum),
        }.map_err(|e| CliError::refused(e.into_inner().message))?;
    } else if hba_certs || policy.is_some() || [
        "ssl_cert_file",
        "ssl_key_file",
        "ssl_min_protocol_version",
        "ssl_ca_file",
        "ssl_crl_file",
        "ssl_crl_dir",
        "ssl_ciphers",
        "ssl_tls13_ciphers",
        "ssl_prefer_server_ciphers",
    ]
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
    Ok(has_ssl_setting)
}

pub(super) fn build_repl_config(
    opts: &ServeOpts,
    replication_listen: Option<&str>,
    settings: &[(String, String)],
) -> CliResult<Option<pgarbor_repl::ReplicationServerConfig>> {
    if replication_listen.is_some() && opts.read_only {
        return Err(CliError::refused(
            "cannot enable --replication-listen on a --read-only server",
        ));
    }
    let lookup = |name: &str| {
        settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    };
    let mut rcfg = pgarbor_repl::ReplicationServerConfig::default();
    rcfg.apply_guc_lookup(lookup).map_err(|e| CliError::refused(e.into_inner().message))?;
    if let Some(raw_sync) = lookup("sync_replication_slots")
        && pgarbor::guc_value::parse_bool(&raw_sync)
            .map_err(|e| CliError::refused(e.into_inner().message))? == Some(true)
    {
        let fb_on = lookup("hot_standby_feedback")
            .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
            .unwrap_or(false);
        if !fb_on {
            return Err(CliError::refused(
                "bad configuration for slot synchronization: \"sync_replication_slots\" requires \"hot_standby_feedback\" to be enabled.",
            ));
        }
        let slot = lookup("primary_slot_name").unwrap_or_default();
        pgarbor_common::sync_standby_syntax::validate_slot_name(slot.trim())
            .map_err(|_| CliError::refused(
                "bad configuration for slot synchronization: \"sync_replication_slots\" requires \"primary_slot_name\" to be specified.",
            ))?;
    }
    let Some(raw_addr) = replication_listen else {
        return Ok(None);
    };
    let (rhost, rport) = pgarbor_repl::parse_listen_addr(raw_addr)
        .map_err(|e| CliError::refused(e.into_inner().message))?;
    let sync_mode = match opts.replication_sync {
        None | Some(ReplicationSyncArg::Off) => pgarbor_repl::SyncReplMode::Async,
        Some(
            ReplicationSyncArg::On
            | ReplicationSyncArg::RemoteWrite
            | ReplicationSyncArg::RemoteApply,
        ) => pgarbor_repl::SyncReplMode::Sync {
            min_standbys: 1,
            timeout: std::time::Duration::from_millis(opts.replication_sync_timeout_ms),
        },
    };
    rcfg.host = rhost;
    rcfg.port = rport;
    rcfg.sync_mode = sync_mode;
    Ok(Some(rcfg))
}

pub(super) fn start_repl_server(
    db: &pgarbor::Database,
    cfg: &mut pgarbor_wire::ServerConfig,
    metrics_registry: &Option<Arc<MetricsRegistry>>,
    repl_cfg: Option<pgarbor_repl::ReplicationServerConfig>,
) -> CliResult<Option<pgarbor_repl::ReplicationServer>> {
    match repl_cfg {
        Some(rcfg) => {
            let srv = pgarbor_repl::ReplicationServer::start(db.clone(), rcfg)?;
            let hub = srv.hub();
            let metrics_hook = metrics_registry.clone();
            cfg.on_commit = Some(Arc::new(move |seq| {
                if let Some(ref m) = metrics_hook { m.inc_commits(); }
                hub.notify_primary_commit(seq);
            }));
            Ok(Some(srv))
        }
        None => {
            if let Some(m) = metrics_registry {
                let metrics_hook = Arc::clone(m);
                cfg.on_commit = Some(Arc::new(move |_seq| {
                    metrics_hook.inc_commits();
                }));
            }
            Ok(None)
        }
    }
}

pub(super) fn start_metrics_server(
    ctx: &mut Ctx,
    metrics_port: Option<u16>,
    metrics_registry: Option<&Arc<MetricsRegistry>>,
    server: &pgarbor_wire::Server,
    repl_server: Option<pgarbor_repl::ReplicationServer>,
) -> CliResult<(Option<MetricsServer>, Option<pgarbor_repl::ReplicationServer>)> {
    match (metrics_port, metrics_registry) {
        (Some(port), Some(reg)) => {
            let bind = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            let stop = Arc::new(AtomicBool::new(false));
            match pgarbor_wire::metrics::spawn_metrics_server(bind, Arc::clone(reg), stop) {
                Ok(srv) => {
                    ctx.info(&format!("pgarbor: metrics listening on http://{}", srv.local_addr()));
                    Ok((Some(srv), repl_server))
                }
                Err(err) => {
                    let _ = server.shutdown();
                    if let Some(repl) = repl_server {
                        let _ = repl.shutdown();
                    }
                    Err(CliError::refused(format!("failed to bind metrics server on {bind}: {err}")))
                }
            }
        }
        _ => Ok((None, repl_server)),
    }
}

pub(super) struct RegistryContext<'a> {
    pub(super) db_path: &'a Path,
    pub(super) branch: &'a str,
    pub(super) branch_id: BranchId,
    pub(super) primary_host: &'a str,
    pub(super) real_port: u16,
    pub(super) socket_dir: Option<&'a str>,
    pub(super) cfg: pgarbor_wire::ServerConfig,
}

pub(super) fn start_registry_and_control(
    ctx: &mut Ctx,
    db: &pgarbor::Database,
    reg: RegistryContext<'_>,
) -> Option<crate::control::ControlServer> {
    let canonical = std::fs::canonicalize(reg.db_path)
        .unwrap_or_else(|_| reg.db_path.to_path_buf());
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
            branch: reg.branch.to_string(),
            branch_id: Some(reg.branch_id.to_hyphenated()),
            host: reg.primary_host.to_string(),
            port: reg.real_port,
            socket_dir: reg.socket_dir.map(str::to_string),
            on_demand: false,
        }],
        control: None,
        branch_routing: reg.cfg.branch_routing,
        auto_branch: reg.cfg.auto_branch,
    };
    if let Err(e) = crate::serve_registry::write_info(reg.db_path, &info) {
        ctx.info(&format!("pgarbor: warning: {e}"));
        return None;
    }
    match crate::control::ControlServer::start(
        db.clone(),
        crate::control::ControlConfig {
            db_path: reg.db_path.to_path_buf(),
            primary_branch: reg.branch.to_string(),
            primary_branch_id: reg.branch_id,
            primary_host: reg.primary_host.to_string(),
            primary_port: reg.real_port,
            template: reg.cfg,
        },
    ) {
        Ok(c) => Some(c),
        Err(e) => {
            ctx.info(&format!("pgarbor: warning: {e}"));
            None
        }
    }
}

pub(super) fn wait_for_shutdown(
    server: &pgarbor_wire::Server,
    metrics_registry: &Option<Arc<MetricsRegistry>>,
    audit_log: &Option<Arc<AuditLog>>,
    listen_label: &str,
) -> (CliResult<()>, usize) {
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
        if let Some(m) = metrics_registry {
            m.set_active_connections(server.connection_count() as i64);
        }
        if sighup_enabled && crate::signals::take_reload_request() {
            if let Some(ref handle) = reload_handle {
                match handle.reload_hba() {
                    Ok(()) => {
                        eprintln!("pgarbor: reloaded pg_hba.conf");
                        crate::serve_runtime::audit_reload(audit_log, &server.config().branch, listen_label, "hba_reload", "ok");
                    }
                    Err(err) => {
                        eprintln!("pgarbor: failed to reload pg_hba.conf: {err}");
                        crate::serve_runtime::audit_reload(audit_log, &server.config().branch, listen_label, "hba_reload_failed", &err.to_string());
                    }
                }
            }
            if let Some(ref tls) = tls_reload {
                match tls.reload() {
                    Ok(()) => {
                        eprintln!("pgarbor: reloaded TLS configuration");
                        crate::serve_runtime::audit_reload(audit_log, &server.config().branch, listen_label, "tls_reload", "ok");
                    }
                    Err(err) => {
                        eprintln!("pgarbor: failed to reload TLS configuration: {err}");
                        crate::serve_runtime::audit_reload(audit_log, &server.config().branch, listen_label, "tls_reload_failed", &err.to_string());
                    }
                }
            }
        }
        let stop = crate::signals::shutdown_requested();
        if stop { closing.set(server.connection_count()); }
        stop
    });
    (waited.map_err(CliError::from), closing.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_timeout_and_reserved_connections_resolve_and_clamp() {
        use std::time::Duration;
        let opts = ServeOpts {
            host: "127.0.0.1".into(),
            port: 0,
            max_connections: 100,
            max_prepared_transactions: 0,
            socket_dir: None,
            auth: AuthArg::Trust,
            clientcert: None,
            ssl_cert: None,
            ssl_key: None,
            ssl_ca: None,
            allow_nonloopback: false,
            read_only: false,
            branch_routing: false,
            auto_branch: false,
            statement_timeout: None,
            transcript: None,
            no_registry: true,
            replication_listen: None,
            replication_sync: None,
            replication_sync_timeout_ms: 5000,
            masking_config: None,
            settings: Vec::new(),
        };
        let r = resolve_serve_opts(&opts, &[("authentication_timeout".into(), "15s".into())]).expect("resolve");
        assert_eq!(r.startup_timeout, Duration::from_secs(15));
        assert_eq!(r.reserved_connections, 0);
        assert_eq!(r.superuser_reserved_connections, 3);

        // max_connections=1 without explicit superuser_reserved_connections clamps default to 0.
        let r1 = resolve_serve_opts(&opts, &[("max_connections".into(), "1".into())]).expect("resolve 1");
        assert_eq!(r1.max_connections, 1);
        assert_eq!(r1.superuser_reserved_connections, 0);

        // Explicit superuser_reserved_connections passes through verbatim for validate() to reject.
        let re = resolve_serve_opts(
            &opts,
            &[
                ("max_connections".into(), "4".into()),
                ("reserved_connections".into(), "2".into()),
                ("superuser_reserved_connections".into(), "2".into()),
                ("external_pid_file".into(), "/tmp/pgarbor-test.pid".into()),
                ("cluster_name".into(), "primary-a".into()),
            ],
        )
        .expect("resolve explicit");
        assert_eq!(re.reserved_connections, 2);
        assert_eq!(re.superuser_reserved_connections, 2);
        assert_eq!(re.external_pid_file.as_deref(), Some("/tmp/pgarbor-test.pid"));
        assert_eq!(re.cluster_name.as_deref(), Some("primary-a"));
    }

    #[test]
    fn ssl_cipher_settings_require_ssl_on() {
        let opts = ServeOpts {
            host: "127.0.0.1".into(),
            port: 0,
            max_connections: 100,
            max_prepared_transactions: 0,
            socket_dir: None,
            auth: AuthArg::Trust,
            clientcert: None,
            ssl_cert: None,
            ssl_key: None,
            ssl_ca: None,
            allow_nonloopback: false,
            read_only: false,
            branch_routing: false,
            auto_branch: false,
            statement_timeout: None,
            transcript: None,
            no_registry: true,
            replication_listen: None,
            replication_sync: None,
            replication_sync_timeout_ms: 5000,
            masking_config: None,
            settings: Vec::new(),
        };
        for (name, val) in [
            ("ssl_ciphers", "HIGH:!CHACHA20"),
            ("ssl_tls13_ciphers", "TLS_AES_256_GCM_SHA384"),
            ("ssl_prefer_server_ciphers", "off"),
            ("ssl_crl_dir", "/tmp/crls"),
        ] {
            let mut cfg = pgarbor_wire::ServerConfig::loopback("main");
            let err = configure_hba_and_tls(&opts, &[(name.into(), val.into())], &mut cfg)
                .expect_err("must require ssl=on");
            assert!(err.message.contains("TLS settings require -c ssl=on"), "{name}: {}", err.message);
        }
    }

    #[test]
    fn validates_locale_gucs_and_lists_wave92_served_settings() {
        let opts = ServeOpts {
            host: "127.0.0.1".into(),
            port: 0,
            max_connections: 100,
            max_prepared_transactions: 0,
            socket_dir: None,
            auth: AuthArg::Trust,
            clientcert: None,
            ssl_cert: None,
            ssl_key: None,
            ssl_ca: None,
            allow_nonloopback: false,
            read_only: false,
            branch_routing: false,
            auto_branch: false,
            statement_timeout: None,
            transcript: None,
            no_registry: true,
            replication_listen: None,
            replication_sync: None,
            replication_sync_timeout_ms: 5000,
            masking_config: None,
            settings: Vec::new(),
        };
        resolve_serve_opts(
            &opts,
            &[
                ("lc_messages".into(), "".into()),
                ("lc_monetary".into(), "en_US.UTF-8".into()),
                ("lc_numeric".into(), "C.UTF-8".into()),
                ("lc_time".into(), "POSIX".into()),
            ],
        )
        .expect("valid locale GUCs");
        let err = resolve_serve_opts(&opts, &[("lc_messages".into(), "en_US\0bad".into())])
            .err()
            .expect("must reject control char");
        assert!(err.message.contains("lc_messages"), "{}", err.message);

        for name in [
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
        ] {
            assert!(
                super::super::SERVED_SERVER_SETTINGS.contains(&name),
                "missing {name} in SERVED_SERVER_SETTINGS"
            );
            assert!(
                pgarbor::guc_def::find_def(name).is_some(),
                "missing {name} in guc_table"
            );
        }
    }
}
