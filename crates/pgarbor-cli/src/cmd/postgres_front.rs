//! Drop-in `postgres` server front-end (Docker `postgres:18` entrypoint compatible).
//!
//! Features:
//! * Parses PostgreSQL postmaster options (`-D`, `-c`, `-h`, `-p`, `-k`, `-N`, `-B`, `-C`,
//!   `--config-file`, `--hba-file`, `--help`, `--version`).
//! * Honors `PGDATA`, `POSTGRES_USER`/`_FILE`, `POSTGRES_PASSWORD`/`_FILE`, `POSTGRES_DB`/`_FILE`,
//!   `POSTGRES_HOST_AUTH_METHOD`, `POSTGRES_INITDB_ARGS`, and `PGPORT`.
//! * Refuses real PostgreSQL clusters (`PG_VERSION` + `base/`) and initializes first start
//!   atomically via `pgarbor.pga.init` -> `pgarbor.pga`.
//! * Runs `/docker-entrypoint-initdb.d/*` scripts on first start (`*.sql` via embedded API;
//!   executable `*.sh` via system `/bin/sh`; `*.sql.gz` fails explicitly with `0A000`).
//! * Loads `postgresql.conf`, `postgresql.auto.conf`, and `pg_hba.conf`; supports live `SIGHUP`
//!   reload while `SIGTERM` / `SIGINT` perform graceful shutdown.
//! * Emits PostgreSQL-compatible startup log lines including
//!   `database system is ready to accept connections`.
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use crate::ctx::{CliError, CliResult};
use crate::exit::Exit;

/// Exact PostgreSQL readiness log marker matched by healthchecks and Docker tooling.
pub const READY_LOG_LINE: &str = "database system is ready to accept connections";
/// Default Docker init-scripts directory.
pub const DEFAULT_INITDB_D: &str = "/docker-entrypoint-initdb.d";

/// Install `SIGHUP` (live reload) and `SIGINT`/`SIGTERM` (graceful shutdown) handlers.
pub fn install_front_signals() -> std::io::Result<()> {
    crate::signals::install_front_handlers()
}

/// True when `SIGTERM` or `SIGINT` was received.
pub fn shutdown_requested() -> bool {
    crate::signals::front_shutdown_requested()
}

/// Atomically consume a pending `SIGHUP` reload request.
pub fn take_reload_request() -> bool {
    crate::signals::take_front_reload_request()
}

/// Trigger a live reload request (for tests / programmatic callers).
pub fn request_reload() {
    crate::signals::request_front_reload();
}

/// Trigger a shutdown request (for tests / programmatic callers).
pub fn request_shutdown() {
    crate::signals::request_front_shutdown();
}

/// Parsed `postgres` front-end action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostgresAction {
    Help,
    Version,
    ShowConfig(String),
    Serve(PostgresCliOpts),
}

/// Parsed `postgres` command-line options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostgresCliOpts {
    pub data_dir: Option<String>,
    pub config_file: Option<String>,
    pub hba_file: Option<String>,
    pub listen_addresses: Option<String>,
    pub port: Option<u16>,
    pub socket_dir: Option<String>,
    pub max_connections: Option<usize>,
    pub branch_routing: bool,
    pub auto_branch: bool,
    pub settings: Vec<(String, String)>,
}

/// Parse `postgres` postmaster arguments.
pub fn parse_postgres_args(args: &[String]) -> CliResult<PostgresAction> {
    let mut opts = PostgresCliOpts::default();
    let mut show_param: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--help" | "-?" => return Ok(PostgresAction::Help),
            "--version" | "-V" => return Ok(PostgresAction::Version),
            "--branch-routing" => opts.branch_routing = true,
            "--auto-branch" => { opts.auto_branch = true; opts.branch_routing = true; }
            "-D" => { i += 1; opts.data_dir = Some(args.get(i).ok_or_else(|| CliError::usage("option -D requires an argument"))?.clone()); }
            "-c" => { i += 1; let (k, val) = parse_c_setting(args.get(i).ok_or_else(|| CliError::usage("option -c requires name=value"))?)?; apply_cli_setting(&mut opts, k, val)?; }
            "-h" => { i += 1; opts.listen_addresses = Some(args.get(i).ok_or_else(|| CliError::usage("option -h requires a host"))?.clone()); }
            "-p" => { i += 1; let v = args.get(i).ok_or_else(|| CliError::usage("option -p requires a port"))?; opts.port = Some(v.parse().map_err(|_| CliError::usage(format!("invalid port \"{v}\"")))?); }
            "-k" => { i += 1; opts.socket_dir = Some(args.get(i).ok_or_else(|| CliError::usage("option -k requires a socket directory"))?.clone()); }
            "-N" => { i += 1; let v = args.get(i).ok_or_else(|| CliError::usage("option -N requires a number"))?; opts.max_connections = Some(v.parse().map_err(|_| CliError::usage(format!("invalid max_connections \"{v}\"")))?); }
            "-B" => { i += 1; let v = args.get(i).ok_or_else(|| CliError::usage("option -B requires a buffer count"))?; opts.settings.push(("shared_buffers".to_string(), v.clone())); }
            "-C" => { i += 1; show_param = Some(args.get(i).ok_or_else(|| CliError::usage("option -C requires a parameter name"))?.clone()); }
            s if s.starts_with("--config-file=") => opts.config_file = Some(s["--config-file=".len()..].to_string()),
            s if s.starts_with("--hba-file=") => opts.hba_file = Some(s["--hba-file=".len()..].to_string()),
            s if s.starts_with("--") && s.contains('=') => {
                let (k, val) = parse_c_setting(&s[2..])?;
                apply_cli_setting(&mut opts, k, val)?;
            }
            s if s.starts_with("-c") && s.len() > 2 => {
                let (k, val) = parse_c_setting(&s[2..])?;
                apply_cli_setting(&mut opts, k, val)?;
            }
            s if s.starts_with("-D") && s.len() > 2 => opts.data_dir = Some(s[2..].to_string()),
            s if s.starts_with('-') => return Err(CliError::usage(format!("unrecognized postgres option \"{s}\""))),
            other => return Err(CliError::usage(format!("unexpected argument \"{other}\""))),
        }
        i += 1;
    }
    if let Some(param) = show_param {
        return Ok(PostgresAction::ShowConfig(param));
    }
    Ok(PostgresAction::Serve(opts))
}

fn apply_cli_setting(opts: &mut PostgresCliOpts, k: String, val: String) -> CliResult<()> {
    match k.to_ascii_lowercase().as_str() {
        "pgarbor.branch_routing" => opts.branch_routing = parse_pg_bool_opt(&k, &val)?,
        "pgarbor.auto_branch" => {
            let on = parse_pg_bool_opt(&k, &val)?;
            opts.auto_branch = on;
            if on { opts.branch_routing = true; }
        }
        _ => {}
    }
    opts.settings.push((k, val));
    Ok(())
}

fn parse_pg_bool_opt(name: &str, raw: &str) -> CliResult<bool> {
    parse_pg_bool(raw).ok_or_else(|| CliError::usage(format!("invalid value for parameter \"{name}\": \"{raw}\"")))
}

fn parse_pg_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn parse_c_setting(raw: &str) -> CliResult<(String, String)> {
    let Some((name, value)) = raw.split_once('=') else {
        return Err(CliError::usage(format!("invalid -c setting \"{raw}\": expected name=value")));
    };
    let name = name.trim();
    if name.is_empty() {
        return Err(CliError::usage(format!("invalid -c setting \"{raw}\": empty parameter name")));
    }
    Ok((name.to_string(), value.to_string()))
}

/// Split `POSTGRES_INITDB_ARGS` into argv tokens without invoking a shell.
pub fn split_initdb_args(raw: &str) -> CliResult<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = raw.chars();
    let mut in_token = false;
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                let mut closed = false;
                for qc in chars.by_ref() {
                    if qc == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(qc);
                }
                if !closed {
                    return Err(CliError::usage("unterminated single quote in POSTGRES_INITDB_ARGS"));
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(qc) = chars.next() {
                    if qc == '"' { closed = true; break; }
                    if qc == '\\' {
                        cur.push(chars.next().ok_or_else(|| CliError::usage("unterminated escape in POSTGRES_INITDB_ARGS"))?);
                    } else { cur.push(qc); }
                }
                if !closed {
                    return Err(CliError::usage("unterminated double quote in POSTGRES_INITDB_ARGS"));
                }
            }
            other => {
                in_token = true;
                cur.push(other);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

/// Environment passed to `*.sql` and executable `*.sh` scripts in `/docker-entrypoint-initdb.d`.
#[cfg(not(target_arch = "wasm32"))]
pub struct InitdbScriptCtx<'a> {
    pub initdb_d: &'a Path,
    pub user: &'a str,
    pub database: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub password: Option<&'a str>,
    pub data_dir: &'a Path,
}

/// Run init scripts inside `initdb_d` in lexicographical order (official Docker behavior).
/// Returns the number of scripts executed.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_initdb_d_scripts(
    db: &pgarbor::Database,
    ctx: &InitdbScriptCtx<'_>,
    log: &mut dyn FnMut(&str),
) -> CliResult<usize> {
    let InitdbScriptCtx { initdb_d, user, database, host, port, password, data_dir } = *ctx;
    if !initdb_d.is_dir() {
        return Ok(0);
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(initdb_d)
        .map_err(|e| CliError::io(&format!("could not read \"{}\"", initdb_d.display()), &e))?
    {
        let entry = entry.map_err(|e| CliError::io("read initdb.d entry", &e))?;
        let p = entry.path();
        if p.is_file() {
            paths.push(p);
        }
    }
    paths.sort();

    let mut count = 0usize;
    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".sql") {
            log(&format!("LOG:  running init script {}", path.display()));
            let sql = std::fs::read_to_string(&path)
                .map_err(|e| CliError::io(&format!("could not read \"{}\"", path.display()), &e))?;
            let items = crate::sql_script::split_script(&sql)?;
            let mut session = db.connect(
                None,
                pgarbor::SessionOptions {
                    user: user.to_string(),
                    database: database.to_string(),
                    ..Default::default()
                },
            )?;
            for item in items {
                if item.kind == crate::sql_script::ItemKind::Statement {
                    let q = crate::sql_script::query_text(&item.text);
                    if !q.trim().is_empty() && q.trim() != ";" {
                        session.simple_query(&q)?;
                    }
                }
            }
            session.close();
            count += 1;
        } else if name.ends_with(".sql.gz") || name.ends_with(".sql.xz") || name.ends_with(".sql.zst") {
            return Err(CliError::from(pgarbor_common::PgError::unimplemented(
                "INITDB-COMPRESSED",
                format!("compressed init script \"{name}\" in {}", initdb_d.display()),
            )));
        } else if name.ends_with(".sh") {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&path)
                    .map_err(|e| CliError::io(&format!("could not stat \"{}\"", path.display()), &e))?
                    .permissions()
                    .mode();
                if mode & 0o111 == 0 {
                    log(&format!(
                        "LOG:  skipping non-executable shell script {} (PGArbor does not source scripts in-process)",
                        path.display()
                    ));
                    continue;
                }
                log(&format!("LOG:  executing init script {}", path.display()));
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.arg(&path)
                    .env("PGHOST", host)
                    .env("PGPORT", port.to_string())
                    .env("PGUSER", user)
                    .env("PGDATABASE", database)
                    .env("PGDATA", data_dir);
                if let Some(pw) = password {
                    cmd.env("PGPASSWORD", pw);
                }
                let status = cmd.status().map_err(|e| {
                    CliError::io(&format!("could not execute \"{}\"", path.display()), &e)
                })?;
                if !status.success() {
                    return Err(CliError::new(
                        Exit::FAILURE,
                        format!("init script \"{}\" failed with status {status}", path.display()),
                    ));
                }
                count += 1;
            }
            #[cfg(not(unix))]
            {
                log(&format!("LOG:  skipping shell init script {} on non-unix target", path.display()));
            }
        } else {
            log(&format!("LOG:  ignoring {}", path.display()));
        }
    }
    Ok(count)
}

#[cfg(not(target_arch = "wasm32"))]
fn has_shell_init_scripts(initdb_d: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(initdb_d) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".sh"))
    })
}

/// Run `/docker-entrypoint-initdb.d/*` scripts, starting a temporary loopback listener first when
/// any `*.sh` script is present (matching the official `postgres:18` docker-entrypoint behavior).
#[cfg(not(target_arch = "wasm32"))]
pub fn run_first_start_initdb_d(
    db: &pgarbor::Database,
    ctx: &InitdbScriptCtx<'_>,
    default_branch: &str,
    default_branch_id: pgarbor_common::BranchId,
    log: &mut dyn FnMut(&str),
) -> CliResult<usize> {
    if !has_shell_init_scripts(ctx.initdb_d) {
        return run_initdb_d_scripts(db, ctx, log);
    }
    let mut temp_cfg = pgarbor_wire::ServerConfig::loopback(default_branch).with_branch_id(default_branch_id);
    temp_cfg.listen = vec![pgarbor_wire::ListenAddr::Tcp { host: "127.0.0.1".to_string(), port: 0 }];
    temp_cfg.allow_nonloopback = false;
    temp_cfg.auth = if ctx.password.is_some() {
        pgarbor_wire::AuthPolicy::ScramSha256
    } else {
        pgarbor_wire::AuthPolicy::Trust
    };
    let temp_server = pgarbor_wire::Server::start(db.clone(), temp_cfg)?;
    let bound_port = match temp_server.tcp_addr() {
        Some(addr) => addr.port(),
        None => {
            let _ = temp_server.shutdown();
            return Err(CliError::internal("temporary initdb listener has no TCP address"));
        }
    };
    let bound_ctx = InitdbScriptCtx { host: "127.0.0.1", port: bound_port, ..*ctx };
    let run_res = run_initdb_d_scripts(db, &bound_ctx, log);
    let stop_res = temp_server.shutdown().map_err(CliError::from);
    let count = run_res?;
    stop_res?;
    Ok(count)
}

#[cfg(not(target_arch = "wasm32"))]
fn wire_runtime_cfg(
    cfg: &mut pgarbor_wire::ServerConfig,
    metrics_port: Option<u16>,
    audit_log: Option<std::sync::Arc<pgarbor_wire::audit_log::AuditLog>>,
    pool_cfg: Option<&pgarbor_wire::pool::PoolConfig>,
) -> CliResult<Option<std::sync::Arc<pgarbor_wire::metrics::MetricsRegistry>>> {
    let reg = metrics_port.map(|_| std::sync::Arc::new(pgarbor_wire::metrics::MetricsRegistry::new()));
    if let Some(ref m) = reg {
        let mh = std::sync::Arc::clone(m);
        cfg.on_commit = Some(std::sync::Arc::new(move |_| mh.inc_commits()));
    }
    cfg.metrics = reg.clone();
    cfg.audit_log = audit_log;
    if let Some(pc) = pool_cfg {
        cfg.pool = Some(crate::serve_runtime::build_connection_pool(pc)?);
    }
    Ok(reg)
}

#[cfg(not(target_arch = "wasm32"))]
fn start_front_metrics(
    port: Option<u16>,
    reg: Option<&std::sync::Arc<pgarbor_wire::metrics::MetricsRegistry>>,
) -> CliResult<Option<pgarbor_wire::metrics::MetricsServer>> {
    let (Some(port), Some(reg)) = (port, reg) else { return Ok(None) };
    let bind = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let srv = pgarbor_wire::metrics::spawn_metrics_server(bind, std::sync::Arc::clone(reg), stop)
        .map_err(|e| CliError::refused(format!("failed to bind metrics server on {bind}: {e}")))?;
    eprintln!("LOG:  metrics listening on http://{}", srv.local_addr());
    Ok(Some(srv))
}

#[cfg(not(target_arch = "wasm32"))]
fn configure_optional_tls(
    cfg: &mut pgarbor_wire::ServerConfig,
    loaded: &crate::config_file::LoadedConfig,
    data_dir: &Path,
) -> CliResult<()> {
    let resolve = |raw: &str| {
        let p = Path::new(raw);
        if p.is_absolute() { p.to_path_buf() } else { data_dir.join(p) }
    };
    let cert_path = loaded.get("ssl_cert_file").filter(|s| !s.is_empty()).map(resolve).unwrap_or_else(|| data_dir.join("server.crt"));
    let key_path = loaded.get("ssl_key_file").filter(|s| !s.is_empty()).map(resolve).unwrap_or_else(|| data_dir.join("server.key"));
    let ca_path = loaded.get("ssl_ca_file").filter(|s| !s.is_empty()).map(resolve);
    let crl_path = loaded.get("ssl_crl_file").filter(|s| !s.trim().is_empty()).map(resolve);
    let crl_dir_path = loaded.get("ssl_crl_dir").filter(|s| !s.trim().is_empty()).map(resolve);
    let minimum = loaded.get("ssl_min_protocol_version").unwrap_or("TLSv1.2");
    if let Some(v) = loaded.get("ssl_ciphers") { cfg.cipher_policy.ssl_ciphers = v.to_owned(); }
    if let Some(v) = loaded.get("ssl_tls13_ciphers") { cfg.cipher_policy.ssl_tls13_ciphers = v.to_owned(); }
    if let Some(v) = loaded.get("ssl_prefer_server_ciphers") {
        cfg.cipher_policy.prefer_server_ciphers = parse_pg_bool_opt("ssl_prefer_server_ciphers", v)?;
    }
    let crls = pgarbor_wire::tls::CrlSources { file: crl_path.as_deref(), dir: crl_dir_path.as_deref() };
    cfg.enable_optional_tls_with_crls(&cert_path, &key_path, minimum, ca_path.as_deref(), crls)
        .map_err(|e| CliError::refused(e.into_inner().message))
}

#[cfg(not(target_arch = "wasm32"))]
fn open_settings_for_dropin(loaded: &crate::config_file::LoadedConfig, cli: &[(String, String)]) -> Vec<(String, String)> {
    let cli_keys: std::collections::BTreeSet<String> = cli.iter().map(|(k, _)| k.to_ascii_lowercase()).collect();
    let mut out: Vec<(String, String)> = loaded.effective.values()
        .filter(|e| !cli_keys.contains(&e.name.to_ascii_lowercase()) && crate::config_file::is_postmaster_param(&e.name))
        .map(|e| (e.name.clone(), e.value.clone())).collect();
    out.extend(cli.iter().cloned());
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn main_conf_pairs(loaded: &crate::config_file::LoadedConfig) -> Vec<(String, String)> {
    loaded.main_entries.iter().map(|e| (e.name.clone(), e.value.clone())).collect()
}

/// Entry point for the drop-in `postgres` front-end.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_postgres(args: &[String]) -> CliResult<Exit> {
    let action = parse_postgres_args(args)?;
    match action {
        PostgresAction::Help => {
            print!(
                "postgres is the PGArbor PostgreSQL {}-compatible server.\n\
                 Usage: postgres [OPTION]...\n\
                 \x20 -D DATADIR                 database directory\n\
                 \x20 -c NAME=VALUE              set run-time parameter\n\
                 \x20 -h HOSTNAME                host name or IP address to listen on\n\
                 \x20 -p PORT                    port number to listen on\n\
                 \x20 -k DIR                     Unix-domain socket directory\n\
                 \x20 -N MAX-CONNECT             maximum number of allowed connections\n\
                 \x20 -C NAME                    print value of run-time parameter, then exit\n\
                 \x20 --config-file=FILE         main configuration file\n\
                 \x20 --hba-file=FILE            host-based authentication file\n\
                 \x20 --branch-routing           enable database@branch connection routing\n\
                 \x20 --auto-branch              auto-create missing branches (implies --branch-routing)\n\
                 \x20 -V, --version              output version information, then exit\n",
                crate::cmd::initdb::PG_COMPAT_VERSION
            );
            Ok(Exit::OK)
        }
        PostgresAction::Version => {
            println!("postgres (PostgreSQL) {}", crate::cmd::initdb::PG_COMPAT_VERSION);
            Ok(Exit::OK)
        }
        PostgresAction::ShowConfig(param) => {
            let table = pgarbor::GucTable::new(true);
            let value = table.show(&param)?;
            println!("{value}");
            Ok(Exit::OK)
        }
        PostgresAction::Serve(cli) => serve_dropin(cli),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn serve_dropin(cli: PostgresCliOpts) -> CliResult<Exit> {
    install_front_signals().map_err(|e| CliError::io("could not install signal handlers", &e))?;

    let data_dir = cli
        .data_dir
        .clone()
        .or_else(|| std::env::var("PGDATA").ok().filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .ok_or_else(|| CliError::usage("PGDATA is not set and -D was not specified"))?;

    // Safety check FIRST: refuse and never touch a real PostgreSQL cluster.
    crate::cmd::initdb::ensure_not_real_postgres_cluster(&data_dir)?;
    if let Some(fstype) = crate::cmd::initdb::detect_network_fs(&data_dir) {
        eprintln!(
            "WARNING:  data directory \"{}\" appears to be on a network filesystem ({fstype})",
            data_dir.display()
        );
    }

    let env_lookup = |k: &str| std::env::var(k).ok();
    let pg_user = crate::cmd::initdb::resolve_env_or_file("POSTGRES_USER", env_lookup)?
        .unwrap_or_else(|| "postgres".to_string());
    let pg_password = crate::cmd::initdb::resolve_env_or_file("POSTGRES_PASSWORD", env_lookup)?;
    let pg_db = crate::cmd::initdb::resolve_env_or_file("POSTGRES_DB", env_lookup)?
        .unwrap_or_else(|| pg_user.clone());
    let host_auth_method = std::env::var("POSTGRES_HOST_AUTH_METHOD").ok().filter(|s| !s.is_empty());

    let db_path = data_dir.join(crate::cmd::initdb::DB_FILE_NAME);
    let default_hba_file = data_dir.join("pg_hba.conf");
    let hba_existed = default_hba_file.exists();
    let mut init_auth_host: Option<String> = None;
    let first_start = !db_path.exists();
    if first_start {
        if pg_password.is_none() && host_auth_method.as_deref() != Some("trust") {
            return Err(CliError::usage(
                "Error: Database is uninitialized and superuser password is not specified. \
                 You must specify POSTGRES_PASSWORD or POSTGRES_PASSWORD_FILE, or set POSTGRES_HOST_AUTH_METHOD=trust.",
            ));
        }
        let mut init_opts = crate::cmd::initdb::InitdbOpts::new(&data_dir);
        init_opts.superuser = pg_user.clone();
        init_opts.password = pg_password.clone();
        init_opts.database = pg_db.clone();
        init_opts.auth_host = host_auth_method.clone().unwrap_or_else(|| "scram-sha-256".to_string());
        if let Some(raw_args) = std::env::var("POSTGRES_INITDB_ARGS").ok().filter(|s| !s.is_empty()) {
            let parsed = split_initdb_args(&raw_args)?;
            if let crate::cmd::initdb::InitdbAction::Init(extra) = crate::cmd::initdb::parse_initdb_args(&parsed)? {
                if extra.no_sync { init_opts.no_sync = true; }
                if let Some(a) = extra.auth { init_opts.auth_local = a.clone(); init_opts.auth_host = a; }
                if let Some(a) = extra.auth_local { init_opts.auth_local = a; }
                if let Some(a) = extra.auth_host { init_opts.auth_host = a; }
            }
        }
        if let Some(host) = &cli.listen_addresses { init_opts.listen_addresses = host.clone(); }
        if let Some(port) = cli.port { init_opts.port = port; }
        if let Some(max_c) = cli.max_connections { init_opts.max_connections = max_c; }
        let outcome = crate::cmd::initdb::init_data_dir(&init_opts)?;
        for w in &outcome.warnings { eprintln!("{w}"); }
        init_auth_host = Some(init_opts.auth_host);
    }

    // Build effective -c overrides (CLI flags + explicit -c pairs).
    let mut cli_overrides = cli.settings.clone();
    if let Some(h) = &cli.listen_addresses { cli_overrides.push(("listen_addresses".into(), h.clone())); }
    if let Some(p) = cli.port { cli_overrides.push(("port".into(), p.to_string())); }
    if let Some(k) = &cli.socket_dir { cli_overrides.push(("unix_socket_directories".into(), k.clone())); }
    if let Some(n) = cli.max_connections { cli_overrides.push(("max_connections".into(), n.to_string())); }

    let config_override = cli.config_file.as_deref().map(Path::new);
    let mut loaded = crate::config_file::load_data_dir(&data_dir, config_override, &cli_overrides)?;

    let hba_path = cli.hba_file.as_deref().map(PathBuf::from)
        .or_else(|| crate::serve_runtime::resolve_optional_path(&data_dir, loaded.get("hba_file")))
        .unwrap_or_else(|| data_dir.join("pg_hba.conf"));
    let ident_path = crate::serve_runtime::resolve_optional_path(&data_dir, loaded.get("ident_file"));

    let raw_listen = loaded.get("listen_addresses").unwrap_or("127.0.0.1").to_string();
    let listen_hosts = crate::serve_runtime::parse_listen_addresses(&raw_listen);
    let primary_host = listen_hosts.first().cloned().unwrap_or_default();
    let allow_nonloopback = listen_hosts.iter().any(|h| !pgarbor_wire::config::is_loopback_host(h));

    // Match official postgres:18 docker-entrypoint behavior: on first init with a non-loopback
    // listener and no user-supplied pg_hba.conf, allow remote TCP clients using init_auth_host.
    if let Some(auth_host) = init_auth_host
        && !hba_existed
        && cli.hba_file.is_none()
        && allow_nonloopback
        && hba_path == default_hba_file
    {
        append_remote_hba_rule(&default_hba_file, &auth_host)?;
    }

    let hba = if hba_path.exists() {
        Some(crate::serve_runtime::load_hba_with_optional_ident(&hba_path, ident_path.as_deref())?)
    } else if cli.hba_file.is_some() {
        return Err(CliError::not_found(format!("could not open pg_hba.conf file \"{}\"", hba_path.display())));
    } else { None };
    let port: u16 = match loaded.get("port") {
        Some(s) => s.parse().map_err(|_| CliError::usage(format!("invalid port \"{s}\"")))?,
        None => std::env::var("PGPORT").ok().and_then(|s| s.parse().ok()).unwrap_or(5432),
    };
    let max_connections: usize = loaded.get("max_connections").and_then(|s| s.parse().ok()).unwrap_or(100);
    let max_prepared_transactions: usize = loaded.get("max_prepared_transactions").and_then(|s| s.parse().ok()).unwrap_or(0);
    let socket_dir = loaded.get("unix_socket_directories").filter(|s| !s.is_empty()).map(PathBuf::from);
    let guc_check = pgarbor::GucTable::new(true);
    for (k, v) in loaded.as_pairs() { guc_check.apply_command_line(&k, &v)?; }
    let db = crate::open::open_database(&db_path, &crate::open::OpenSpec {
        max_prepared_transactions, settings: open_settings_for_dropin(&loaded, &cli_overrides), ..crate::open::OpenSpec::existing()
    })?;
    db.set_main_conf_settings(main_conf_pairs(&loaded));
    let auto_conf_path = data_dir.join("postgresql.auto.conf");
    pgarbor::guc_system::reload_database_config(&db, auto_conf_path.is_file().then_some(auto_conf_path.as_path()))?;
    let branch = db.engine().branches().default_branch()?.map(|b| b.name).unwrap_or_else(|| "main".to_string());
    let branch_id = db.engine().branches().get(&pgarbor::BranchRef::name(branch.as_str()))?.id;
    if first_start {
        let mut log = |msg: &str| eprintln!("{msg}");
        let script_ctx = InitdbScriptCtx {
            initdb_d: Path::new(DEFAULT_INITDB_D),
            user: &pg_user,
            database: &pg_db,
            host: "127.0.0.1",
            port: 0,
            password: pg_password.as_deref(),
            data_dir: &data_dir,
        };
        run_first_start_initdb_d(&db, &script_ctx, &branch, branch_id, &mut log)?;
    }

    let mut cfg = pgarbor_wire::ServerConfig::loopback(&branch).with_branch_id(branch_id);
    cfg.listen = listen_hosts.iter().map(|h| pgarbor_wire::ListenAddr::Tcp { host: h.clone(), port }).collect();
    if let Some(dir) = &socket_dir { cfg.listen.push(pgarbor_wire::ListenAddr::Unix { dir: dir.clone(), port }); }
    cfg.max_connections = max_connections;
    if let Some(raw) = loaded.get("reserved_connections") && let Ok(v) = raw.parse::<usize>() { cfg.reserved_connections = v; }
    if let Some(raw) = loaded.get("superuser_reserved_connections") && let Ok(v) = raw.parse::<usize>() { cfg.superuser_reserved_connections = v; }
    else if max_connections > 3usize.saturating_add(cfg.reserved_connections) { cfg.superuser_reserved_connections = 3; }
    if let Some(raw) = loaded.get("authentication_timeout")
        && let Some(secs) = pgarbor::guc_def::find_def("authentication_timeout").and_then(|d| pgarbor::guc_value::parse_int(d, raw).ok())
    { cfg.startup_timeout = std::time::Duration::from_secs(secs.max(1) as u64); }
    cfg.allow_nonloopback = allow_nonloopback;
    cfg.command_line_gucs = cli_overrides.clone();
    cfg.main_conf_gucs = main_conf_pairs(&loaded);
    cfg.tcp_keepalive = pgarbor_wire::tcp_keepalive::TcpKeepaliveConfig::from_settings(
        loaded.as_pairs().iter().map(|(k, v)| (k.as_str(), v.as_str())),
    ).map_err(|e| CliError::refused(e.into_inner().message))?;
    apply_branch_routing(&mut cfg, &cli, &loaded)?;
    if let Some(ssl_raw) = loaded.get("ssl") && parse_pg_bool_opt("ssl", ssl_raw)? {
        configure_optional_tls(&mut cfg, &loaded, &data_dir)?;
    }
    if let Some(hba_cfg) = hba { cfg = cfg.with_hba(hba_cfg); } else if allow_nonloopback { cfg.auth = pgarbor_wire::AuthPolicy::ScramSha256; }
    let metrics_port = crate::serve_runtime::parse_metrics_port_env()?;
    let audit_log = crate::serve_runtime::open_audit_log_env()?;
    let limits = crate::serve_runtime::parse_pool_and_quota_env(max_connections)?;
    let online_gc = crate::serve_runtime::parse_online_gc_env()?;
    let metrics_reg = wire_runtime_cfg(&mut cfg, metrics_port, audit_log.clone(), limits.pool.as_ref())?;
    cfg.branch_session_check = crate::serve_runtime::build_branch_session_check(&db, &limits.quota, &limits.activity_tracker);
    cfg.oidc = crate::serve_runtime::parse_oidc_env()?;
    cfg.masking = crate::serve_runtime::load_masking_config(None)?;
    cfg.validate().map_err(|e| if e.is_unimplemented() { CliError::from(e) } else { CliError::refused(e.into_inner().message) })?;
    let listening = |p| crate::pid_file::Listening { port: p, socket_dir: socket_dir.as_deref().and_then(|d| d.to_str()), host: &primary_host };
    let pid_file = crate::pid_file::PidFileGuard::create(&db_path, &listening(port))?;
    let pm_pid = crate::pid_file::path(&db_path);
    let external_pid = loaded.get("external_pid_file").filter(|s| !s.is_empty())
        .map(|p| crate::pid_file::ExternalPidFileGuard::create_with_conflict_check(p, &pm_pid)).transpose()?;
    if let Some(name) = loaded.get("cluster_name").filter(|s| !s.is_empty()) { eprintln!("LOG:  cluster name: {name}"); }
    let server = pgarbor_wire::Server::start(db.clone(), cfg.clone())?;
    let metrics_server = match start_front_metrics(metrics_port, metrics_reg.as_ref()) {
        Ok(ms) => ms, Err(e) => { let _ = server.shutdown(); return Err(e); }
    };
    let (real_port, listen_label) = match (server.tcp_addr(), server.unix_paths().first()) {
        (Some(a), _) => (a.port(), crate::serve_runtime::format_host_port(&primary_host, a.port())),
        (None, Some(p)) => (p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(".s.PGSQL.")).and_then(|s| s.parse().ok()).unwrap_or(port), p.display().to_string()),
        (None, None) => return Err(CliError::internal("server has no listener")),
    };
    let in_sighup_reload = std::sync::Arc::new(AtomicBool::new(false));
    crate::serve_runtime::install_config_reload_hook_guarded(&db, server.handle(), crate::serve_runtime::ReloadHookOpts {
        has_hba: cfg.hba.is_some(), has_tls: cfg.tls_identity.is_some(),
        skip_guard: Some(std::sync::Arc::clone(&in_sighup_reload)), audit_log: audit_log.clone(),
        branch: branch.clone(), listen_label: listen_label.clone(),
    });
    pid_file.ready(&listening(real_port))?;
    crate::serve_runtime::audit_reload(&audit_log, &branch, &listen_label, "server_start", "ok");
    let (sweep_stop, sweep_thread, reclaim_worker) = crate::serve_runtime::start_runtime_workers_with_log(&mut |m| eprintln!("LOG:  {m}"), &db, false, &branch, server.handle(), &limits, online_gc.as_ref());
    eprintln!("LOG:  starting PostgreSQL {} (PGArbor)", crate::cmd::initdb::PG_COMPAT_VERSION);
    for a in server.tcp_addrs() {
        let fam = if a.is_ipv6() { "IPv6" } else { "IPv4" };
        eprintln!("LOG:  listening on {fam} address \"{}\", port {}", a.ip(), a.port());
    }
    if let Some(dir) = &socket_dir { eprintln!("LOG:  listening on Unix socket \"{}/.s.PGSQL.{real_port}\"", dir.display()); }
    eprintln!("LOG:  {READY_LOG_LINE}");
    let server_handle = server.handle();
    let reload_ctx = ReloadCtx {
        data_dir: &data_dir, config_override, cli_overrides: &cli_overrides, hba_path: &hba_path,
        cfg: &cfg, server_handle: &server_handle, in_sighup_reload: &in_sighup_reload, audit_log: &audit_log, branch: &branch, listen_label: &listen_label,
    };
    while !shutdown_requested() {
        if take_reload_request() {
            eprintln!("LOG:  received SIGHUP, reloading configuration files");
            match reload_all(&db, &reload_ctx, &loaded) {
                Ok(next) => loaded = next,
                Err(e) => eprintln!("LOG:  configuration reload failed (keeping previous configuration): {}", e.message),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    eprintln!("LOG:  received fast shutdown request");
    crate::serve_runtime::stop_runtime_workers(&sweep_stop, sweep_thread, reclaim_worker);
    server.shutdown()?;
    if let Some(ms) = metrics_server { ms.shutdown(); }
    crate::serve_runtime::audit_reload(&audit_log, &branch, &listen_label, "server_stop", "ok");
    pid_file.remove()?;
    if let Some(ep) = external_pid { ep.remove()?; }
    db.close()?;
    eprintln!("LOG:  database system is shut down");
    Ok(Exit::OK)
}

#[cfg(not(target_arch = "wasm32"))]
fn append_remote_hba_rule(path: &Path, auth_method: &str) -> CliResult<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| CliError::io(&format!("could not open \"{}\"", path.display()), &e))?;
    writeln!(file, "host    all             all             all                     {auth_method}")
        .map_err(|e| CliError::io(&format!("could not update \"{}\"", path.display()), &e))?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn apply_branch_routing(cfg: &mut pgarbor_wire::ServerConfig, cli: &PostgresCliOpts, loaded: &crate::config_file::LoadedConfig) -> CliResult<()> {
    let auto = loaded.get("pgarbor.auto_branch")
        .map(|v| parse_pg_bool_opt("pgarbor.auto_branch", v)).transpose()?.unwrap_or(cli.auto_branch);
    let routing = loaded.get("pgarbor.branch_routing")
        .map(|v| parse_pg_bool_opt("pgarbor.branch_routing", v)).transpose()?.unwrap_or(cli.branch_routing);
    cfg.auto_branch = auto || cli.auto_branch;
    cfg.branch_routing = cfg.auto_branch || routing || cli.branch_routing;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
struct ReloadCtx<'a> {
    data_dir: &'a Path, config_override: Option<&'a Path>, cli_overrides: &'a [(String, String)],
    hba_path: &'a Path, cfg: &'a pgarbor_wire::ServerConfig, server_handle: &'a pgarbor_wire::ServerHandle,
    in_sighup_reload: &'a AtomicBool, audit_log: &'a Option<std::sync::Arc<pgarbor_wire::audit_log::AuditLog>>,
    branch: &'a str, listen_label: &'a str,
}

#[cfg(not(target_arch = "wasm32"))]
fn reload_all(db: &pgarbor::Database, ctx: &ReloadCtx<'_>, prev: &crate::config_file::LoadedConfig) -> CliResult<crate::config_file::LoadedConfig> {
    let ReloadCtx { data_dir, config_override, cli_overrides, hba_path, cfg, server_handle, in_sighup_reload, audit_log, branch, listen_label } = *ctx;
    let next = crate::config_file::load_data_dir(data_dir, config_override, cli_overrides)?;
    let guc_check = pgarbor::GucTable::new(true);
    for (k, v) in next.as_pairs() { guc_check.apply_command_line(&k, &v)?; }
    let _ = pgarbor_wire::tcp_keepalive::TcpKeepaliveConfig::from_settings(
        next.as_pairs().iter().map(|(k, v)| (k.as_str(), v.as_str())),
    ).map_err(|e| CliError::refused(e.into_inner().message))?;
    let diff = prev.diff(&next);
    let ident_path = crate::serve_runtime::resolve_optional_path(data_dir, next.get("ident_file"));
    crate::serve_runtime::reload_front_hba_and_tls(hba_path, ident_path.as_deref(), cfg, audit_log, branch, listen_label)?;
    let auto_pairs: Vec<(String, String)> = next.auto_entries.iter().map(|e| (e.name.clone(), e.value.clone())).collect();
    db.engine().branches().alter_auto_conf(|settings| { *settings = auto_pairs; })?;
    server_handle.set_main_conf_settings(main_conf_pairs(&next));
    if let Ok(mut s) = db.connect(None, pgarbor::SessionOptions::default()) {
        struct ResetGuard<'a>(&'a AtomicBool);
        impl Drop for ResetGuard<'_> { fn drop(&mut self) { self.0.store(false, Ordering::Release); } }
        in_sighup_reload.store(true, Ordering::Release);
        let _reset = ResetGuard(in_sighup_reload);
        let _ = s.simple_query("SELECT pg_reload_conf()");
        s.close();
    }
    for (name, _) in &diff.pending_restart {
        eprintln!("LOG:  parameter \"{name}\" cannot be changed without restarting the server");
    }
    Ok(next)
}

#[cfg(test)]
#[path = "postgres_front_tests.rs"]
mod tests;
