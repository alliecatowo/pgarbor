//! [`Database`]: an open `.pga` container (ARCHITECTURE §11, lease API-04). Cheap to clone
//! (`Arc` inside), `Send + Sync`; sessions are created from it.
//!
//! ```ignore
//! let db = pgarbor::Database::open("dev.pga", OpenOptions::default())?;      // or ::create / ::in_memory
//! let mut s = db.session("main", SessionOptions::default())?;
//! s.simple_query("CREATE TABLE t(id int primary key); INSERT INTO t VALUES (1)")?;
//! db.create_branch("feature", "main")?;
//! ```
//! ## Operations
//! * [`Database::create`]: `Engine::create(path, &opts.to_engine_options())` then bootstrap the PG catalog
//!   of the initial branch (`bootstrap::bootstrap_branch`). Errors: file exists 58P02.
//! * [`Database::open`]: `Engine::open`; if the initial branch's catalog is not bootstrapped (a crash
//!   between create and bootstrap) bootstrap it now unless read-only (then the first session fails with
//!   XX001 `database is not initialized`). Errors: missing 58P01, locked by another process 55006.
//! * [`Database::open_or_create`]: open if the file exists, else create.
//! * [`Database::in_memory`]: `create("memory.pga")` on a fresh `MemVfs` with `SyncMode::Off`.
//! * [`Database::session`]/[`Database::connect`]: `bootstrap::connect_session` (identity resolution, GUC
//!   startup, registration). Branch must exist and be active (3D000-style error from branches:
//!   `branch "x" does not exist`).
//! * [`Database::role_auth`]: what a wire server needs to authenticate (`RoleAuth`); `Ok(None)` for an
//!   unknown role (the server then fails authentication like PG: 28P01 for password methods, 28000
//!   `role "x" does not exist` for trust).
//! * [`Database::cancel_request`]: `Engine::cancel_request(pid, secret)`.
//! * [`Database::close`]: `Engine::close` (flush sequence state); sessions fail afterwards with 57P01.
//!
//! Branch administration is in `branches.rs` (same type, more `impl` blocks).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::sync::{Arc, Mutex};

use pgarbor_branches::{BranchRef, POSTGRES_DATABASE_OID};
use pgarbor_catalog::persist::is_bootstrapped;
use pgarbor_catalog::CatalogCache;
use pgarbor_common::{stack, PgError, Result};
use pgarbor_core::Engine;
use pgarbor_sql::rewrite::qualify_stored_definitions;

use crate::autovacuum::Autovacuum;
use crate::server_config::{self, ServerSettings};
use crate::bootstrap;
use crate::notify::NotifyHub;
use crate::session::Session;
use crate::types::{OpenOptions, RoleAuth, SessionOptions};

/// Shared state of an open database.
pub(crate) struct DbInner {
    pub(crate) engine: Arc<Engine>,
    pub(crate) catalog_cache: CatalogCache,
    pub(crate) notify: NotifyHub,
    pub(crate) opts: OpenOptions,
    pub(crate) path: PathBuf,
    /// Open time as timestamptz us since 2000-01-01 (`pg_postmaster_start_time()`).
    pub(crate) start_time_us: i64,
    /// See [`Database::on_branch_renamed`].
    pub(crate) rename_hooks: Mutex<Vec<BranchRenameHook>>,
    /// See [`Database::on_config_reload`].
    pub(crate) reload_hooks: Mutex<Vec<ConfigReloadHook>>,
    /// The (branch, database) pairs whose indexes of an older build this process has seen to.
    pub(crate) rebuilt_keys: Mutex<crate::rebuild_keys::Seen>,
    /// When the configuration was last loaded, same unit (`pg_conf_load_time()`).
    pub(crate) conf_load_time_us: AtomicI64,
    /// Initial `wal_sync_method` configured when the database was opened (restored on RESET).
    pub(crate) default_wal_sync_method: pgarbor_storage::WalSyncMethod,
    /// The server settings in force.
    pub(crate) server: ServerSettings,
    /// Whether the autovacuum thread was started.
    pub(crate) autovacuum_runs: AtomicBool,
    /// Optional sub-second autovacuum naptime override in ms (0 = use `autovacuum_naptime` GUC).
    pub(crate) autovacuum_naptime_override_ms: std::sync::atomic::AtomicU64,
    /// The replication origin each backend has set up, and the remote position its commit will reach.
    pub(crate) origin_sessions: Mutex<std::collections::HashMap<i32, (pgarbor_common::Oid, Option<u64>)>>,
    /// See [`Database::on_server_log`].
    log_sink: Mutex<Option<ServerLog>>,
}

type ServerLog = Arc<dyn Fn(&str) + Send + Sync>;

/// Called after a branch was renamed; returns whether to stay registered.
pub(crate) type BranchRenameHook = Box<dyn Fn() -> bool + Send + Sync>;

fn server_setting_inner(inner: &DbInner, name: &str) -> Option<String> {
    if let Some((_, v)) = inner.opts.settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
        return Some(v.clone());
    }
    let loaded = inner.server.current();
    loaded.entries.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
}

fn format_stderr_log_line_with(tz: &str, template: &str, message: &str) -> String {
    let unix_ms = pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    let ctx = crate::log_prefix::LogPrefixContext {
        unix_ms,
        tz,
        pid: pgarbor_common::time::process_id(),
        user: "",
        database: "",
        app_name: "",
        remote_host: "",
        remote_host_port: "",
        sqlstate: "",
        backend_type: "",
        is_session: false,
    };
    let prefix = crate::log_prefix::format_log_line_prefix(template, &ctx);
    let trimmed = message.strip_suffix('\n').unwrap_or(message);
    if !trimmed.contains('\n') {
        return format!("{prefix}{message}");
    }
    let mut out = String::with_capacity(prefix.len() + message.len() + 8);
    let mut lines = trimmed.split('\n');
    if let Some(first) = lines.next() {
        out.push_str(&prefix);
        out.push_str(first);
    }
    for line in lines {
        out.push('\n');
        out.push('\t');
        out.push_str(line);
    }
    if message.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn format_stderr_log_line_inner(inner: &DbInner, message: &str) -> String {
    let tz = server_setting_inner(inner, "log_timezone").unwrap_or_else(|| "UTC".to_string());
    let template = server_setting_inner(inner, "log_line_prefix").unwrap_or_else(|| "%m [%p] ".to_string());
    format_stderr_log_line_with(&tz, &template, message)
}

pub(crate) fn emit_server_log(inner: &DbInner, message: &str) {
    let sink = inner.log_sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match sink {
        Some(sink) => sink(message),
        // A closed standard error loses the message, no more.
        None => {
            use std::io::Write as _;
            let line = format_stderr_log_line_inner(inner, message);
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }
}

/// Called when `pg_reload_conf()` reloads server configuration.
type ConfigReloadHook = Box<dyn Fn() -> Result<()> + Send + Sync>;

/// An open database (module docs).
#[derive(Clone)]
pub struct Database {
    pub(crate) inner: Arc<DbInner>,
    /// `None` for the handle of the autovacuum thread itself, which must not keep it alive. Declared
    /// after `inner`: the thread's own reference is the last one once the drop has joined it.
    pub(crate) autovacuum: Option<Arc<Autovacuum>>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").field("path", &self.inner.path).finish()
    }
}

/// RAII guard for a scratch copy-on-write branch created by [`Database::ephemeral_branch`].
/// Deletes the branch on drop unless [`EphemeralBranch::keep`] is called.
pub struct EphemeralBranch<'a> {
    db: &'a Database,
    name: String,
    keep: bool,
}

static EPHEMERAL_BRANCH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl<'a> EphemeralBranch<'a> {
    /// Name of the scratch branch.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Open a session bound to this scratch branch.
    pub fn open_session(&self, opts: SessionOptions) -> Result<Session> {
        self.db.session(&self.name, opts)
    }

    /// Schema diff of this scratch branch relative to `base`.
    pub fn diff(&self, base: &pgarbor_branches::DiffBase) -> Result<crate::types::BranchDiff> {
        self.db.diff_branch(&self.name, base)
    }

    /// Opt out of automatic deletion on drop and return the branch name.
    pub fn keep(mut self) -> String {
        self.keep = true;
        std::mem::take(&mut self.name)
    }
}

impl Drop for EphemeralBranch<'_> {
    fn drop(&mut self) {
        if !self.keep && !self.name.is_empty() && !self.db.engine().is_closed() {
            let _ = self.db.delete_branch(&self.name, false);
        }
    }
}

impl Database {
    /// Create a unique scratch copy-on-write branch forked from `from`.
    /// The branch is deleted automatically when the returned guard is dropped unless
    /// [`EphemeralBranch::keep`] is called.
    pub fn ephemeral_branch(&self, from: &str) -> Result<EphemeralBranch<'_>> {
        let pid = pgarbor_common::time::process_id();
        loop {
            let seq = EPHEMERAL_BRANCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("ephemeral-{pid}-{seq}");
            match self.create_branch(&name, from) {
                Ok(_) => {
                    return Ok(EphemeralBranch { db: self, name, keep: false });
                }
                Err(e) if e.sqlstate == pgarbor_common::SqlState::DUPLICATE_OBJECT => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Wrap an engine (shared by the constructors and by tests).
    pub(crate) fn from_engine(engine: Arc<Engine>, opts: OpenOptions, path: PathBuf) -> Database {
        #[cfg(feature = "regress-library")]
        pgarbor_regress::register();
        const PG_EPOCH_OFFSET_US: i64 = 946_684_800_000_000;
        let now_us = pgarbor_common::time::SystemTime::now()
            .duration_since(pgarbor_common::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        let default_wal_sync_method = engine.wal_sync_method();
        let db = Database {
            inner: Arc::new(DbInner {
                engine,
                catalog_cache: CatalogCache::default().with_upgrade(qualify_stored_definitions),
                notify: NotifyHub::new(),
                opts,
                path,
                start_time_us: now_us - PG_EPOCH_OFFSET_US,
                rename_hooks: Mutex::new(Vec::new()),
                reload_hooks: Mutex::new(Vec::new()),
                rebuilt_keys: Mutex::default(),
                conf_load_time_us: AtomicI64::new(now_us - PG_EPOCH_OFFSET_US),
                default_wal_sync_method,
                server: ServerSettings::default(),
                autovacuum_runs: AtomicBool::new(false),
                autovacuum_naptime_override_ms: std::sync::atomic::AtomicU64::new(0),
                log_sink: Mutex::default(),
                origin_sessions: Mutex::default(),
            }),
            autovacuum: Some(Arc::default()),
        };
        db.inner.engine.set_checkpointer_log_sink(Some(db.lock_wait_logger()));
        db
    }

    /// The handle of the autovacuum thread.
    pub(crate) fn background(inner: Arc<DbInner>) -> Database {
        Database { inner, autovacuum: None }
    }

    /// Override the `CountOtherDBBackends` busy-wait timeout (tests only; production keeps PG's 5s default).
    #[doc(hidden)]
    pub fn set_database_users_wait(&self, wait: std::time::Duration) {
        self.inner.engine.set_database_users_wait(wait);
    }

    /// Current `CountOtherDBBackends` busy-wait timeout.
    #[doc(hidden)]
    pub fn database_users_wait(&self) -> std::time::Duration {
        self.inner.engine.database_users_wait()
    }

    /// Override autovacuum naptime (tests only; production uses the `autovacuum_naptime` GUC).
    #[doc(hidden)]
    pub fn set_autovacuum_naptime(&self, naptime: std::time::Duration) {
        let ms = naptime.as_millis().min(u64::MAX as u128) as u64;
        self.inner.autovacuum_naptime_override_ms.store(ms, std::sync::atomic::Ordering::Relaxed);
        if let Some(av) = &self.autovacuum {
            av.reloaded();
        }
    }

    /// Receive what the server logs, a message at a time (`LOG:  ...`, `ERROR:  ...`), in place of
    /// standard error. The function must not use the database.
    pub fn on_server_log(&self, sink: impl Fn(&str) + Send + Sync + 'static) {
        *self.inner.log_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(sink));
    }

    /// The commit of a replayed transaction moves its origin forward (PG `replorigin_session_advance`).
    pub(crate) fn end_replayed_transaction(&self, pid: i32, committed: bool) {
        let done = {
            let mut all = self.inner.origin_sessions.lock().unwrap_or_else(|e| e.into_inner());
            all.get_mut(&pid).and_then(|s| s.1.take().map(|lsn| (s.0, lsn)))
        };
        let Some((origin, remote)) = done.filter(|_| committed) else { return };
        let local = self.inner.engine.container().commit_position();
        if let Err(e) = self.inner.engine.branches().set_replication_progress(origin, Some((remote, local))) {
            let verbosity = self.log_error_verbosity();
            let base = PgError::new(e.sqlstate, format!("could not store replication progress: {}", e.message));
            let err = if verbosity == crate::stmt_log::LogErrorVerbosity::Verbose {
                base.with_severity(e.severity)
            } else {
                base
            };
            self.server_log(&crate::stmt_log::format_server_error(&err, verbosity));
        }
    }

    pub(crate) fn log_error_verbosity(&self) -> crate::stmt_log::LogErrorVerbosity {
        self.server_setting("log_error_verbosity")
            .map(|v| crate::stmt_log::LogErrorVerbosity::parse(&v))
            .unwrap_or_default()
    }

    pub(crate) fn log_min_messages(&self) -> crate::stmt_log::LogMessageLevel {
        self.server_setting("log_min_messages")
            .map(|v| crate::stmt_log::LogMessageLevel::parse(&v))
            .unwrap_or_default()
    }

    pub(crate) fn log_timezone_setting(&self) -> String {
        self.server_setting("log_timezone").unwrap_or_else(|| "UTC".to_string())
    }

    pub(crate) fn log_line_prefix_template(&self) -> String {
        self.server_setting("log_line_prefix").unwrap_or_else(|| "%m [%p] ".to_string())
    }

    /// Format a server log message with `log_line_prefix` and `log_timezone` for stderr output.
    /// Continuation lines after `\n` are prefixed with `\t` per PostgreSQL `elog.c`.
    pub fn format_stderr_log_line(&self, message: &str) -> String {
        format_stderr_log_line_with(&self.log_timezone_setting(), &self.log_line_prefix_template(), message)
    }

    pub(crate) fn server_log_at(&self, level: crate::stmt_log::LogMessageLevel, message: &str) {
        if level >= self.log_min_messages() {
            emit_server_log(&self.inner, message);
        }
    }

    pub fn server_log(&self, message: &str) {
        self.server_log_at(crate::stmt_log::LogMessageLevel::from_prefix(message), message);
    }

    /// Server version as an integer (`server_version_num`, `180007` for PostgreSQL 18.7).
    pub fn server_version_num(&self) -> i32 {
        self.server_setting("server_version_num")
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(180007)
    }

    /// Log a standby recovery conflict wait when `log_recovery_conflict_waits` is `on`.
    pub fn log_recovery_conflict_wait(&self, reason: &str, elapsed_ms: f64) {
        let enabled = self
            .server_setting("log_recovery_conflict_waits")
            .and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten())
            .unwrap_or(false);
        if enabled {
            self.server_log(&format!("LOG:  recovery still waiting after {elapsed_ms:.3} ms: {reason}"));
        }
    }

    /// Configured `log_startup_progress_interval` in milliseconds (default `10_000`; `0` disables).
    pub fn startup_progress_interval_ms(&self) -> i64 {
        self.server_setting("log_startup_progress_interval")
            .and_then(|v| {
                let def = crate::guc_def::find_def("log_startup_progress_interval")?;
                crate::guc_value::parse_int(def, &v).ok()
            })
            .unwrap_or(10_000)
    }

    /// Log a startup progress update when `log_startup_progress_interval` is enabled and reached.
    pub fn log_startup_progress(&self, phase: &str, elapsed_ms: f64) {
        let interval = self.startup_progress_interval_ms();
        if interval > 0 && elapsed_ms >= interval as f64 {
            let secs = elapsed_ms / 1000.0;
            self.server_log(&format!("LOG:  {phase}, elapsed time: {secs:.2} s"));
        }
    }

    /// Weak-referenced logger closure for core subsystems (avoids `DbInner` -> `Engine` -> `DbInner` cycles).
    pub(crate) fn lock_wait_logger(&self) -> Arc<dyn Fn(&str) + Send + Sync> {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |message| {
            if let Some(inner) = weak.upgrade() {
                let db = Database::background(inner);
                db.server_log_at(crate::stmt_log::LogMessageLevel::from_prefix(message), message);
            }
        })
    }

    /// Effective server-level value of a GUC from startup `-c` settings or `ALTER SYSTEM` / reload
    /// state (used before a `Session` exists, e.g. for `log_connections`).
    pub fn server_setting(&self, name: &str) -> Option<String> {
        server_setting_inner(&self.inner, name)
    }

    /// Replace the reloadable `postgresql.conf` fallback settings layer atomically.
    /// Precedence: `-c` CLI / `Postmaster` > `ALTER SYSTEM` / `postgresql.auto.conf` > `main_conf`.
    pub fn set_main_conf_settings(&self, settings: Vec<(String, String)>) {
        self.inner.server.set_main_conf(settings);
    }

    /// Weak-referenced lookup for reload hooks (avoids `DbInner` -> `reload_hooks` -> `DbInner` cycles).
    pub fn server_setting_reader(&self) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
        let weak = Arc::downgrade(&self.inner);
        move |name| weak.upgrade().and_then(|inner| server_setting_inner(&inner, name))
    }

    /// The core engine (advanced use: wire server, tooling).
    pub fn engine(&self) -> &Arc<Engine> {
        &self.inner.engine
    }

    /// File path the database was opened with.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Options the database was opened with.
    pub fn options(&self) -> &OpenOptions {
        &self.inner.opts
    }

    /// Run `hook` after every branch rename through this database (SQL or API), before the rename
    /// call returns, until it returns `false`. It must not rename branches, and as the database
    /// keeps it, it must not hold a `Database` itself (hold a `Weak` to its owner).
    pub fn on_branch_renamed(&self, hook: impl Fn() -> bool + Send + Sync + 'static) {
        self.inner.rename_hooks.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(hook));
    }

    pub(crate) fn branch_renamed(&self) {
        self.inner.rename_hooks.lock().unwrap_or_else(|e| e.into_inner()).retain(|hook| hook());
    }

    /// Register a callback invoked by `pg_reload_conf()` to reload external server state (such as
    /// `pg_hba.conf`). If the callback returns an error, the reload fails with that error.
    pub fn on_config_reload(&self, hook: impl Fn() -> Result<()> + Send + Sync + 'static) {
        self.inner.reload_hooks.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(hook));
    }

    pub(crate) fn run_reload_hooks(&self) -> Result<()> {
        let hooks = self.inner.reload_hooks.lock().unwrap_or_else(|e| e.into_inner());
        for hook in hooks.iter() {
            hook()?;
        }
        Ok(())
    }

    /// The notification hub (the wire layer registers wake-up callbacks per session pid).
    pub fn notify_hub(&self) -> &NotifyHub {
        &self.inner.notify
    }

    /// Create a new `.pga` file and bootstrap the catalog of the initial branch (module docs).
    /// Existing file: 58P02 (from the storage layer).
    pub fn create(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Database> {
        stack::deep(|| {
            let path: PathBuf = path.as_ref().to_path_buf();
            server_config::check_start_settings(&opts.settings)?;
            let engine = Engine::create(&path, &opts.try_to_engine_options()?)?;
            let db = Database::from_engine(engine, opts, path);
            crate::guc_system::apply_initial_server_settings(&db)?;
            let initial = db.inner.opts.initial_branch.clone();
            bootstrap::bootstrap_branch(&db, &BranchRef::name(initial))?;
            Ok(db)
        })
    }

    /// Open an existing `.pga` file (module docs). Missing file: 58P01. If the initial branch's
    /// catalog is not bootstrapped (crash between create and bootstrap), bootstrap it now unless
    /// the database is read-only.
    pub fn open(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Database> {
        stack::deep(|| {
            let path: PathBuf = path.as_ref().to_path_buf();
            server_config::check_start_settings(&opts.settings)?;
            let engine = Engine::open(&path, &opts.try_to_engine_options()?)?;
            let db = Database::from_engine(engine, opts, path);
            db.inner.server.load(&db.inner.engine)?;
            crate::guc_system::apply_initial_server_settings(&db)?;
            if !db.inner.opts.read_only {
                bootstrap_initial_branch_if_needed(&db)?;
            }
            Ok(db)
        })
    }

    /// Open if the file exists, else create it (module docs). Existence is checked through
    /// `opts.vfs` when set, otherwise through the OS file system.
    pub fn open_or_create(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Database> {
        stack::deep(|| Database::open_or_create_deep(path, opts))
    }

    fn open_or_create_deep(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Database> {
        let p: &Path = path.as_ref();
        let exists = match &opts.vfs {
            Some(vfs) => vfs.exists(p).map_err(|e| PgError::io("open_or_create", &e))?,
            None => match std::fs::metadata(p) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(PgError::io("open_or_create", &e)),
            },
        };
        if exists {
            Database::open(p, opts)
        } else {
            Database::create(p, opts)
        }
    }

    /// A throw-away database: `create("memory.pga")` on a fresh `MemVfs` with `SyncMode::Off`.
    pub fn in_memory() -> Result<Database> {
        Database::create("memory.pga", OpenOptions::in_memory())
    }

    /// New session bound to `branch` (module docs).
    pub fn session(&self, branch: &str, opts: SessionOptions) -> Result<Session> {
        self.session_on(&BranchRef::name(branch), opts)
    }

    /// [`Database::session`] on a branch given by name or identity. An identity still means the
    /// same branch after a rename, even when another branch has taken over its old name.
    pub fn session_on(&self, branch: &BranchRef, opts: SessionOptions) -> Result<Session> {
        stack::deep(|| bootstrap::connect_session(self, branch, opts))
    }

    /// Wire entry point. Register negotiated TLS metadata before login triggers run.
    pub fn session_on_tls(&self, branch: &BranchRef, opts: SessionOptions, tls: pgarbor_common::serverstats::TlsStats) -> Result<Session> {
        stack::deep(|| bootstrap::connect_client(self, branch, opts, Some(tls)))
    }

    /// Like [`Database::session`] with the default branch when `branch` is `None`. The default
    /// branch is the one set with `set_default_branch`; without one, the initial branch name of the
    /// open options is used.
    pub fn connect(&self, branch: Option<&str>, opts: SessionOptions) -> Result<Session> {
        stack::deep(|| self.connect_deep(branch, opts))
    }

    fn connect_deep(&self, branch: Option<&str>, opts: SessionOptions) -> Result<Session> {
        match branch {
            Some(name) => self.session(name, opts),
            None => {
                let name = match self.inner.engine.branches().default_branch()? {
                    Some(rec) => rec.name,
                    None => self.inner.opts.initial_branch.clone(),
                };
                self.session(&name, opts)
            }
        }
    }

    /// Credentials of `user` as stored in the catalog of `branch` (module docs).
    pub fn role_auth(&self, branch: &str, user: &str) -> Result<Option<RoleAuth>> {
        self.role_auth_on(&BranchRef::name(branch), user)
    }

    /// [`Database::role_auth`] on a branch given by name or identity.
    pub fn role_auth_on(&self, branch: &BranchRef, user: &str) -> Result<Option<RoleAuth>> {
        stack::deep(|| bootstrap::lookup_role_auth(self, branch, user))
    }

    /// Wire CancelRequest: `Engine::cancel_request(pid, secret)`; false for an unknown pid or a
    /// wrong secret.
    pub fn cancel_request(&self, pid: i32, secret: &[u8]) -> Result<bool> {
        self.inner.engine.cancel_request(pid, secret)
    }

    /// Clean shutdown (module docs). Idempotent in the engine.
    pub fn close(&self) -> Result<()> {
        self.inner.reload_hooks.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Some(autovacuum) = &self.autovacuum {
            autovacuum.stop();
        }
        stack::deep(|| {
            self.inner.engine.close()
        })
    }
}

/// Bootstrap the catalog of the initial branch when a crash left it unbootstrapped (module docs).
///
/// If the initial branch has no record (for example the file was created with another initial
/// branch name), there is nothing to bootstrap here; the first session on a missing branch reports
/// `branch "x" does not exist` through the normal path.
fn bootstrap_initial_branch_if_needed(db: &Database) -> Result<()> {
    let name = db.inner.opts.initial_branch.clone();
    let rec = match db.inner.engine.branches().get(&BranchRef::name(name.as_str())) {
        Ok(rec) => rec,
        // Only "branch does not exist" (undefined_object, branches::error::branch_not_found) means
        // there is nothing to bootstrap; any other failure (I/O, corruption) must surface.
        Err(e) if e.sqlstate.code() == "42704" => return Ok(()),
        Err(e) => return Err(e),
    };
    let head = db.inner.engine.branch_head(&rec.id, POSTGRES_DATABASE_OID)?;
    if is_bootstrapped(&head.tree)? {
        return Ok(());
    }
    bootstrap::bootstrap_branch(db, &BranchRef::id(rec.id))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MemVfs, SyncMode, Vfs};

    /// A database built straight on the engine, without the catalog bootstrap (which lives in
    /// API-05), so cancel and close paths can run on their own.
    fn raw_db() -> Database {
        let opts = OpenOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..OpenOptions::default() };
        let path = PathBuf::from("/t/raw.pga");
        let engine = Engine::create(&path, &opts.to_engine_options()).unwrap();
        Database::from_engine(engine, opts, path)
    }

    #[test]
    fn open_missing_file_is_58p01() {
        let opts = OpenOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..OpenOptions::default() };
        let err = Database::open("/t/missing.pga", opts).unwrap_err();
        assert_eq!(err.sqlstate.code(), "58P01");
    }

    #[test]
    fn cancel_with_wrong_secret_returns_false() {
        let db = raw_db();
        assert!(!db.cancel_request(424242, &[1, 2, 3, 4]).unwrap());
    }

    #[test]
    fn close_is_idempotent() {
        let db = raw_db();
        db.close().unwrap();
        db.close().unwrap();
        assert!(db.engine().is_closed());
    }

    #[test]
    fn in_memory_session_main() {
        let db = Database::in_memory().unwrap();
        let _s = db.session("main", SessionOptions::default()).unwrap();
    }

    #[test]
    fn create_over_existing_file_is_58p02() {
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        let opts = OpenOptions { vfs: Some(vfs.clone()), sync: SyncMode::Off, ..OpenOptions::default() };
        Database::create("/t/dup.pga", opts.clone()).unwrap();
        let err = Database::create("/t/dup.pga", opts).unwrap_err();
        assert_eq!(err.sqlstate.code(), "58P02");
    }

    #[test]
    fn open_after_create_and_close_sees_catalog() {
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        let opts = OpenOptions { vfs: Some(vfs.clone()), sync: SyncMode::Off, ..OpenOptions::default() };
        let db = Database::create("/t/rt.pga", opts.clone()).unwrap();
        db.close().unwrap();
        drop(db);
        let db2 = Database::open("/t/rt.pga", opts).unwrap();
        let mut s = db2.session("main", SessionOptions::default()).unwrap();
        s.simple_query("SELECT 1").unwrap();
    }

    #[test]
    fn ephemeral_branch_cleans_up_on_drop_and_isolates_writes() {
        let db = Database::in_memory().unwrap();
        {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            s.simple_query("CREATE TABLE items(id int primary key)").unwrap();
        }
        let branch_name = {
            let scratch = db.ephemeral_branch("main").unwrap();
            assert!(scratch.name().starts_with("ephemeral-"));
            let name = scratch.name().to_string();
            {
                let mut s = scratch.open_session(SessionOptions::default()).unwrap();
                s.simple_query("INSERT INTO items VALUES (1)").unwrap();
                s.simple_query("CREATE TABLE scratch_only(x int)").unwrap();
            }
            let diff = scratch.diff(&pgarbor_branches::DiffBase::ForkPoint).unwrap();
            assert!(diff.schema.iter().any(|c| c.name == "public.scratch_only"));
            let live: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
            assert!(live.contains(&name));
            name
        };
        let live: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
        assert!(!live.contains(&branch_name));
        let mut main = db.session("main", SessionOptions::default()).unwrap();
        let out = main.simple_query("SELECT count(*) FROM items").unwrap();
        assert_eq!(out[0].result.rows().len(), 1);
        assert!(main.simple_query("SELECT * FROM scratch_only").is_err());
    }

    #[test]
    fn ephemeral_branch_keep_preserves_branch() {
        let db = Database::in_memory().unwrap();
        let kept = {
            let scratch = db.ephemeral_branch("main").unwrap();
            scratch.keep()
        };
        let live: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
        assert!(live.contains(&kept));
        db.delete_branch(&kept, false).unwrap();
    }
}

/// The lock file a server of the database at `db` writes, PostgreSQL's `postmaster.pid`.
pub fn server_lock_file(db: &std::path::Path) -> std::path::PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".postmaster.pid");
    name.into()
}

/// Optional synchronous `pg_cron` scheduler.
#[path = "cron.rs"]
pub mod cron;

impl Database {
    /// Execute any active `cron.job` entries due at `now_unix_secs`, recording runs in
    /// `cron.job_run_details`. Returns the count of executed jobs.
    pub fn run_cron_tick(&self, branch: &str, now_unix_secs: i64) -> Result<usize> {
        cron::run_due_jobs(self, branch, now_unix_secs)
    }

    /// Start an optional background `pg_cron` scheduler thread on non-`wasm32` targets.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn start_cron_scheduler(
        &self,
        branch: impl Into<String>,
        poll_interval: std::time::Duration,
    ) -> Result<cron::CronScheduler> {
        cron::CronScheduler::start(self.clone(), branch, poll_interval)
    }
}
