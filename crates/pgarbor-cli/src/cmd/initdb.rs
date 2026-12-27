//! Drop-in `initdb` front-end and atomic PGArbor data directory initialization.
//!
//! Safety guarantees:
//! * Refuses and NEVER touches any directory containing a real PostgreSQL cluster
//!   (`PG_VERSION` file + `base/` directory).
//! * Builds the initial database file as `pgarbor.pga.init` and atomically renames it to
//!   `pgarbor.pga` only after bootstrap and config generation succeed.
//! * Never writes a `PG_VERSION` file (writes `PGARBOR_VERSION` instead) so real PostgreSQL
//!   binaries will not confuse a PGArbor directory with their own.
use crate::ctx::{CliError, CliResult};
use crate::exit::Exit;

#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

/// Name of the main PGArbor database file inside `PGDATA`.
pub const DB_FILE_NAME: &str = "pgarbor.pga";
/// Temporary file name used during atomic first-start initialization.
pub const INIT_DB_FILE_NAME: &str = "pgarbor.pga.init";
/// Marker file identifying a PGArbor data directory (distinct from PostgreSQL's `PG_VERSION`).
pub const VERSION_MARKER_NAME: &str = "PGARBOR_VERSION";
/// PostgreSQL compatibility version reported by `initdb --version` / `postgres --version`.
pub const PG_COMPAT_VERSION: &str = "18.7";

/// Parsed `initdb` command action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitdbAction {
    Help,
    Version,
    Init(InitdbCliOpts),
}

/// CLI options parsed from `initdb` arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InitdbCliOpts {
    pub pgdata: Option<String>,
    pub username: Option<String>,
    pub pwfile: Option<String>,
    pub auth: Option<String>,
    pub auth_host: Option<String>,
    pub auth_local: Option<String>,
    pub encoding: Option<String>,
    pub locale: Option<String>,
    pub no_sync: bool,
    pub data_checksums: bool,
}

/// Full resolved options for [`init_data_dir`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
pub struct InitdbOpts {
    pub data_dir: PathBuf,
    pub superuser: String,
    pub password: Option<String>,
    pub database: String,
    pub auth_local: String,
    pub auth_host: String,
    pub listen_addresses: String,
    pub port: u16,
    pub max_connections: usize,
    pub page_size: u32,
    pub initial_branch: String,
    pub no_sync: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl InitdbOpts {
    pub fn new(data_dir: impl Into<PathBuf>) -> InitdbOpts {
        InitdbOpts {
            data_dir: data_dir.into(),
            superuser: "postgres".to_string(),
            password: None,
            database: "postgres".to_string(),
            auth_local: "trust".to_string(),
            auth_host: "scram-sha-256".to_string(),
            listen_addresses: "127.0.0.1".to_string(),
            port: 5432,
            max_connections: 100,
            page_size: 8192,
            initial_branch: "main".to_string(),
            no_sync: false,
        }
    }
}

/// Summary of a completed `initdb` run.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
pub struct InitdbOutcome {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub warnings: Vec<String>,
}

/// Parse `initdb` command-line arguments (no `clap` dependency so exact PG flags work).
pub fn parse_initdb_args(args: &[String]) -> CliResult<InitdbAction> {
    let mut opts = InitdbCliOpts::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--help" | "-?" => return Ok(InitdbAction::Help),
            "--version" | "-V" => return Ok(InitdbAction::Version),
            "-D" | "--pgdata" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage(format!("option {arg} requires an argument")))?;
                opts.pgdata = Some(v.clone());
            }
            "-U" | "--username" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage(format!("option {arg} requires an argument")))?;
                opts.username = Some(v.clone());
            }
            "--pwfile" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage("option --pwfile requires an argument"))?;
                opts.pwfile = Some(v.clone());
            }
            "-A" | "--auth" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage(format!("option {arg} requires an argument")))?;
                opts.auth = Some(v.clone());
            }
            "--auth-host" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage("option --auth-host requires an argument"))?;
                opts.auth_host = Some(v.clone());
            }
            "--auth-local" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage("option --auth-local requires an argument"))?;
                opts.auth_local = Some(v.clone());
            }
            "-E" | "--encoding" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage(format!("option {arg} requires an argument")))?;
                opts.encoding = Some(v.clone());
            }
            "--locale" | "--lc-collate" | "--lc-ctype" | "--lc-messages" | "--lc-monetary"
            | "--lc-numeric" | "--lc-time" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| CliError::usage(format!("option {arg} requires an argument")))?;
                opts.locale = Some(v.clone());
            }
            "-N" | "--nosync" | "--no-sync" => opts.no_sync = true,
            "-k" | "--data-checksums" => opts.data_checksums = true,
            s if s.starts_with("--pgdata=") => opts.pgdata = Some(s["--pgdata=".len()..].to_string()),
            s if s.starts_with("-D") && s.len() > 2 => opts.pgdata = Some(s[2..].to_string()),
            s if s.starts_with("--username=") => opts.username = Some(s["--username=".len()..].to_string()),
            s if s.starts_with("--pwfile=") => opts.pwfile = Some(s["--pwfile=".len()..].to_string()),
            s if s.starts_with("--auth=") => opts.auth = Some(s["--auth=".len()..].to_string()),
            s if s.starts_with("--auth-host=") => opts.auth_host = Some(s["--auth-host=".len()..].to_string()),
            s if s.starts_with("--auth-local=") => opts.auth_local = Some(s["--auth-local=".len()..].to_string()),
            s if s.starts_with("--encoding=") => opts.encoding = Some(s["--encoding=".len()..].to_string()),
            s if s.starts_with("--locale=") => opts.locale = Some(s["--locale=".len()..].to_string()),
            s if s.starts_with('-') => {
                return Err(CliError::usage(format!("unrecognized initdb option \"{s}\"")));
            }
            positional => {
                if opts.pgdata.is_some() {
                    return Err(CliError::usage(format!("unexpected extra argument \"{positional}\"")));
                }
                opts.pgdata = Some(positional.to_string());
            }
        }
        i += 1;
    }
    Ok(InitdbAction::Init(opts))
}

/// Resolve a Docker-style `VAR` / `VAR_FILE` pair (mutually exclusive, matching official `postgres:18`).
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_env_or_file(
    var: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> CliResult<Option<String>> {
    let file_var = format!("{var}_FILE");
    let val = lookup(var);
    let file_val = lookup(&file_var);
    match (val, file_val) {
        (Some(_), Some(_)) => Err(CliError::usage(format!(
            "error: both {var} and {file_var} are set (but are exclusive)"
        ))),
        (Some(v), None) => Ok(Some(v)),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                CliError::io(&format!("could not read {file_var} \"{path}\""), &e)
            })?;
            let trimmed = text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(&text);
            Ok(Some(trimmed.to_string()))
        }
        (None, None) => Ok(None),
    }
}

/// True if `dir` looks like a real PostgreSQL cluster (`PG_VERSION` file + `base/` directory).
#[cfg(not(target_arch = "wasm32"))]
pub fn is_real_postgres_cluster(dir: &Path) -> bool {
    dir.join("PG_VERSION").is_file() && dir.join("base").is_dir()
}

/// Refuse to touch any directory containing a real PostgreSQL cluster.
#[cfg(not(target_arch = "wasm32"))]
pub fn ensure_not_real_postgres_cluster(dir: &Path) -> CliResult<()> {
    if is_real_postgres_cluster(dir) {
        return Err(CliError::refused(format!(
            "refusing to touch directory \"{}\": contains a real PostgreSQL cluster (PG_VERSION and base/)",
            dir.display()
        ))
        .with_hint("point PGDATA / -D at a separate empty directory or PGArbor data directory"));
    }
    Ok(())
}

/// Detect whether `dir` resides on a known network filesystem (Linux `/proc/mounts`).
#[cfg(not(target_arch = "wasm32"))]
pub fn detect_network_fs(dir: &Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        const NET_TYPES: &[&str] = &[
            "nfs", "nfs4", "cifs", "smb", "smbfs", "fuse.sshfs", "glusterfs", "ceph", "lustre", "afpfs",
        ];
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
        let mut best: Option<(usize, String)> = None;
        for line in mounts.lines() {
            let mut cols = line.split_whitespace();
            let _dev = cols.next()?;
            let mount_point = cols.next()?;
            let fstype = cols.next()?;
            let mp = Path::new(mount_point);
            if canonical.starts_with(mp) {
                let len = mount_point.len();
                if best.as_ref().is_none_or(|(b, _)| len >= *b) {
                    best = Some((len, fstype.to_string()));
                }
            }
        }
        best.and_then(|(_, fs)| NET_TYPES.contains(&fs.as_str()).then_some(fs))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        None
    }
}

/// Initialize a new PGArbor data directory atomically using `pgarbor.pga.init` -> `pgarbor.pga`.
#[cfg(not(target_arch = "wasm32"))]
pub fn init_data_dir(opts: &InitdbOpts) -> CliResult<InitdbOutcome> {
    ensure_not_real_postgres_cluster(&opts.data_dir)?;

    let mut warnings = Vec::new();
    if let Some(fstype) = detect_network_fs(&opts.data_dir) {
        warnings.push(format!(
            "WARNING: data directory \"{}\" appears to be on a network filesystem ({fstype}); local storage is strongly recommended",
            opts.data_dir.display()
        ));
    }

    if !opts.data_dir.exists() {
        std::fs::create_dir_all(&opts.data_dir).map_err(|e| {
            CliError::io(&format!("could not create directory \"{}\"", opts.data_dir.display()), &e)
        })?;
    }

    let db_path = opts.data_dir.join(DB_FILE_NAME);
    if db_path.exists() {
        return Err(CliError::new(
            Exit::EXISTS,
            format!("directory \"{}\" already contains a PGArbor database ({DB_FILE_NAME})", opts.data_dir.display()),
        ));
    }

    // Re-check after directory creation/existence check before writing anything.
    ensure_not_real_postgres_cluster(&opts.data_dir)?;

    let init_path = opts.data_dir.join(INIT_DB_FILE_NAME);
    if init_path.exists() {
        warnings.push(format!(
            "removing incomplete initialization file \"{}\"",
            init_path.display()
        ));
        std::fs::remove_file(&init_path).map_err(|e| {
            CliError::io(&format!("could not remove stale \"{}\"", init_path.display()), &e)
        })?;
    }

    let result = build_init_cluster(opts, &init_path, &db_path);
    if result.is_err() {
        // Only remove the `.init` file that this invocation owns.
        let _ = std::fs::remove_file(&init_path);
    }
    result?;

    Ok(InitdbOutcome { data_dir: opts.data_dir.clone(), db_path, warnings })
}

#[cfg(not(target_arch = "wasm32"))]
fn build_init_cluster(opts: &InitdbOpts, init_path: &Path, db_path: &Path) -> CliResult<()> {
    let sync = if opts.no_sync { pgarbor::SyncMode::Off } else { pgarbor::SyncMode::Full };
    let db_opts = pgarbor::OpenOptions {
        page_size: opts.page_size,
        initial_branch: opts.initial_branch.clone(),
        sync,
        max_sessions: opts.max_connections,
        ..Default::default()
    };
    let db = pgarbor::Database::create(init_path, db_opts)?;

    // Configure superuser, password, and initial database before closing.
    let setup_res = configure_initial_roles_and_db(&db, opts);
    let close_res = db.close();
    setup_res?;
    close_res?;

    // Write configuration files (only if absent so user-supplied mounts stay intact).
    write_if_missing(
        &opts.data_dir.join("postgresql.conf"),
        &crate::config_file::default_postgresql_conf(&opts.listen_addresses, opts.port, opts.max_connections),
    )?;
    write_if_missing(
        &opts.data_dir.join("postgresql.auto.conf"),
        crate::config_file::AUTO_CONF_HEADER,
    )?;
    write_if_missing(
        &opts.data_dir.join("pg_hba.conf"),
        &crate::hba::default_hba_conf(&opts.auth_local, &opts.auth_host),
    )?;
    write_if_missing(
        &opts.data_dir.join(VERSION_MARKER_NAME),
        &format!("pgarbor-pg{PG_COMPAT_VERSION}\n"),
    )?;

    // Atomically publish the initialized database file.
    std::fs::rename(init_path, db_path).map_err(|e| {
        CliError::io(&format!("could not finalize \"{}\"", db_path.display()), &e)
    })?;
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(&opts.data_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn configure_initial_roles_and_db(db: &pgarbor::Database, opts: &InitdbOpts) -> CliResult<()> {
    let mut session = db.session(&opts.initial_branch, pgarbor::SessionOptions::default())?;
    let owner = opts.superuser.as_str();
    if owner != "postgres" {
        let ident = pgarbor::quote_identifier(owner)?;
        let sql = match &opts.password {
            Some(pw) => format!(
                "CREATE ROLE {ident} WITH SUPERUSER LOGIN PASSWORD {}",
                sql_string_literal(pw)
            ),
            None => format!("CREATE ROLE {ident} WITH SUPERUSER LOGIN"),
        };
        session.simple_query(&sql)?;
    } else if let Some(pw) = &opts.password {
        let sql = format!("ALTER ROLE postgres WITH PASSWORD {}", sql_string_literal(pw));
        session.simple_query(&sql)?;
    }
    if opts.database != "postgres" {
        let db_ident = pgarbor::quote_identifier(&opts.database)?;
        let owner_ident = pgarbor::quote_identifier(owner)?;
        let sql = format!("CREATE DATABASE {db_ident} OWNER {owner_ident}");
        session.simple_query(&sql)?;
    }
    session.close();
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn write_if_missing(path: &Path, content: &str) -> CliResult<()> {
    use std::io::Write as _;
    if path.exists() {
        return Ok(());
    }
    let mut f = std::fs::File::create(path)
        .map_err(|e| CliError::io(&format!("could not create \"{}\"", path.display()), &e))?;
    f.write_all(content.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| CliError::io(&format!("could not write \"{}\"", path.display()), &e))
}

fn sql_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Entry point for a drop-in `initdb` invocation.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_initdb(args: &[String]) -> CliResult<Exit> {
    let action = parse_initdb_args(args)?;
    match action {
        InitdbAction::Help => {
            println!("initdb initializes a PGArbor (PostgreSQL {PG_COMPAT_VERSION}-compatible) database cluster.");
            println!("Usage: initdb [OPTION]... [DATADIR]");
            println!("  -D, --pgdata=DATADIR        location for this database cluster");
            println!("  -U, --username=NAME         database superuser name");
            println!("  -A, --auth=METHOD           default authentication method");
            println!("      --auth-host=METHOD      authentication method for TCP connections");
            println!("      --auth-local=METHOD     authentication method for local connections");
            println!("      --pwfile=FILE           read superuser password from file");
            println!("  -N, --no-sync               do not wait for changes to be written safely");
            println!("  -V, --version               output version information, then exit");
            Ok(Exit::OK)
        }
        InitdbAction::Version => {
            println!("initdb (PostgreSQL) {PG_COMPAT_VERSION}");
            Ok(Exit::OK)
        }
        InitdbAction::Init(cli_opts) => {
            let pgdata = cli_opts
                .pgdata
                .or_else(|| std::env::var("PGDATA").ok().filter(|s| !s.is_empty()))
                .ok_or_else(|| CliError::usage("no data directory specified (use -D or PGDATA)"))?;
            let password = match &cli_opts.pwfile {
                Some(path) => {
                    let text = std::fs::read_to_string(path)
                        .map_err(|e| CliError::io(&format!("could not read pwfile \"{path}\""), &e))?;
                    Some(text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(&text).to_string())
                }
                None => resolve_env_or_file("POSTGRES_PASSWORD", |k| std::env::var(k).ok())?,
            };
            let user = cli_opts
                .username
                .or(resolve_env_or_file("POSTGRES_USER", |k| std::env::var(k).ok())?)
                .unwrap_or_else(|| "postgres".to_string());
            let database = resolve_env_or_file("POSTGRES_DB", |k| std::env::var(k).ok())?
                .unwrap_or_else(|| user.clone());
            let mut opts = InitdbOpts::new(pgdata);
            opts.superuser = user;
            opts.password = password;
            opts.database = database;
            opts.no_sync = cli_opts.no_sync;
            if let Some(a) = cli_opts.auth {
                opts.auth_local = a.clone();
                opts.auth_host = a;
            }
            if let Some(a) = cli_opts.auth_local {
                opts.auth_local = a;
            }
            if let Some(a) = cli_opts.auth_host {
                opts.auth_host = a;
            }
            let outcome = init_data_dir(&opts)?;
            for w in &outcome.warnings {
                eprintln!("{w}");
            }
            println!("Success. PGArbor database initialized at {}", outcome.data_dir.display());
            Ok(Exit::OK)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_real_postgres_cluster_without_touching_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("PG_VERSION"), "18\n").expect("write");
        std::fs::create_dir(dir.path().join("base")).expect("mkdir");
        let sentinel = dir.path().join("base").join("keep.me");
        std::fs::write(&sentinel, b"untouched").expect("write");

        assert!(is_real_postgres_cluster(dir.path()));
        let err = init_data_dir(&InitdbOpts::new(dir.path())).unwrap_err();
        assert_eq!(err.exit, Exit::REFUSED);
        assert!(err.message.contains("real PostgreSQL cluster"));
        assert_eq!(std::fs::read(&sentinel).expect("read"), b"untouched");
        assert!(!dir.path().join(DB_FILE_NAME).exists());
        assert!(!dir.path().join(INIT_DB_FILE_NAME).exists());
    }

    #[test]
    fn initializes_atomically_and_recovers_stale_init_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("pgdata");
        std::fs::create_dir_all(&data).expect("mkdir");
        std::fs::write(data.join(INIT_DB_FILE_NAME), b"partial").expect("stale");

        let mut opts = InitdbOpts::new(&data);
        opts.no_sync = true;
        let outcome = init_data_dir(&opts).expect("init");
        assert!(outcome.db_path.exists());
        assert!(!data.join(INIT_DB_FILE_NAME).exists());
        assert!(data.join("postgresql.conf").exists());
        assert!(data.join("postgresql.auto.conf").exists());
        assert!(data.join("pg_hba.conf").exists());
        assert!(data.join(VERSION_MARKER_NAME).exists());
        assert!(!data.join("PG_VERSION").exists());
    }

    #[test]
    fn resolve_env_or_file_enforces_exclusivity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pw_path = dir.path().join("pw");
        std::fs::write(&pw_path, "s3cr3t\n").expect("write");
        let pw_str = pw_path.display().to_string();

        let from_file = resolve_env_or_file("POSTGRES_PASSWORD", |k| {
            (k == "POSTGRES_PASSWORD_FILE").then(|| pw_str.clone())
        })
        .expect("from file");
        assert_eq!(from_file.as_deref(), Some("s3cr3t"));

        let both = resolve_env_or_file("POSTGRES_PASSWORD", |k| match k {
            "POSTGRES_PASSWORD" => Some("inline".to_string()),
            "POSTGRES_PASSWORD_FILE" => Some(pw_str.clone()),
            _ => None,
        });
        assert_eq!(both.unwrap_err().exit, Exit::USAGE);
    }

    #[test]
    fn parses_initdb_flags() {
        let args: Vec<String> = ["-D", "/data", "-U", "app", "--auth-host=md5", "-N"]
            .into_iter()
            .map(String::from)
            .collect();
        let InitdbAction::Init(opts) = parse_initdb_args(&args).expect("parse") else {
            panic!("expected Init");
        };
        assert_eq!(opts.pgdata.as_deref(), Some("/data"));
        assert_eq!(opts.username.as_deref(), Some("app"));
        assert_eq!(opts.auth_host.as_deref(), Some("md5"));
        assert!(opts.no_sync);
    }
}
