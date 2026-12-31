//! Database-level `ALTER SYSTEM` persistence and `SIGHUP` live reload helpers, split from [`super`].
use std::sync::atomic::Ordering;

#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use pgarbor_common::{PgError, Result, SqlState};

use crate::database::Database;
#[cfg(not(target_arch = "wasm32"))]
use crate::guc::GucTable;
use crate::guc_def::find_def;

#[cfg(not(target_arch = "wasm32"))]
use super::{read_auto_conf_file_if_present, validate_alter_system_param, write_auto_conf_atomic, AlterSystemOp};

/// Return the sidecar `postgresql.auto.conf` path when `db` lives inside a data directory with
/// that file (skipping custom/in-memory VFS databases).
#[cfg(not(target_arch = "wasm32"))]
pub fn active_auto_conf_path(db: &Database) -> Option<PathBuf> {
    if db.options().vfs.is_some() {
        return None;
    }
    let dir = db.path().parent().filter(|p| !p.as_os_str().is_empty())?;
    let path = dir.join("postgresql.auto.conf");
    path.is_file().then_some(path)
}

/// Mirror the database's stored `auto_conf` settings to `postgresql.auto.conf` when a data
/// directory containing that file is active. No-op for single-file `.pga` and in-memory databases.
pub fn sync_auto_conf_file(db: &Database) -> Result<()> {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(path) = active_auto_conf_path(db) {
        let entries = db.engine().branches().auto_conf()?;
        write_auto_conf_atomic(&path, &entries)?;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = db;
    Ok(())
}

/// Apply an `ALTER SYSTEM` mutation to a [`Database`] and optionally mirror it to
/// `postgresql.auto.conf` on disk.
#[cfg(not(target_arch = "wasm32"))]
pub fn alter_system_in_db(db: &Database, auto_conf_path: Option<&Path>, op: AlterSystemOp) -> Result<()> {
    match &op {
        AlterSystemOp::Set { name, values } => {
            let canonical = validate_alter_system_param(name)?;
            let value = GucTable::new(true).file_value(&canonical, values)?;
            let mut updated = Vec::new();
            db.engine().branches().alter_auto_conf(|settings| {
                settings.retain(|(n, _)| !n.eq_ignore_ascii_case(&canonical));
                settings.push((canonical.clone(), value.clone()));
                updated = settings.clone();
            })?;
            if let Some(path) = auto_conf_path {
                write_auto_conf_atomic(path, &updated)?;
            }
        }
        AlterSystemOp::Reset { name } => {
            let canonical = validate_alter_system_param(name)?;
            GucTable::new(true).show_known(&canonical)?;
            let mut updated = Vec::new();
            db.engine().branches().alter_auto_conf(|settings| {
                settings.retain(|(n, _)| !n.eq_ignore_ascii_case(&canonical));
                updated = settings.clone();
            })?;
            if let Some(path) = auto_conf_path {
                write_auto_conf_atomic(path, &updated)?;
            }
        }
        AlterSystemOp::ResetAll => {
            db.engine().branches().alter_auto_conf(Vec::clear)?;
            if let Some(path) = auto_conf_path {
                write_auto_conf_atomic(path, &[])?;
            }
        }
    }
    Ok(())
}

/// Validated engine-level SIGHUP/superuser/user settings ready to apply atomically.
struct EngineSighupSettings {
    wal_sync_method: pgarbor_storage::WalSyncMethod,
    checkpointer: pgarbor_core::checkpointer_config::CheckpointerSettings,
    wal_superuser: pgarbor_storage::WalSuperuserSettings,
    io_reloadable: pgarbor_storage::IoReloadableSettings,
    pred_lock_per_rel: i64,
    pred_lock_per_page: i64,
}

fn parse_sighup_int(name: &str, value: &str) -> Result<i64> {
    let def = find_def(name)
        .ok_or_else(|| PgError::internal(format!("missing GUC definition for \"{name}\"")))?;
    crate::guc_value::parse_int(def, value)
}

fn parse_sighup_bool(name: &str, value: &str) -> Result<bool> {
    crate::guc_value::parse_bool(value)?.ok_or_else(|| {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("parameter \"{name}\" requires a Boolean value"),
        )
    })
}

fn parse_sighup_real(name: &str, value: &str) -> Result<f64> {
    let def = find_def(name)
        .ok_or_else(|| PgError::internal(format!("missing GUC definition for \"{name}\"")))?;
    crate::guc_value::parse_real(def, value)
}

fn parse_sighup_enum(name: &str, value: &str) -> Result<&'static str> {
    let def = find_def(name)
        .ok_or_else(|| PgError::internal(format!("missing GUC definition for \"{name}\"")))?;
    crate::guc_value::parse_enum(def, value)
}

/// Validate all engine-level SIGHUP settings in `entries` without mutating live state.
fn parse_engine_sighup_settings(
    entries: &[(String, String)],
    default_wal_sync_method: pgarbor_storage::WalSyncMethod,
) -> Result<EngineSighupSettings> {
    let mut wal_sync_method = default_wal_sync_method;
    let mut checkpointer = pgarbor_core::checkpointer_config::CheckpointerSettings::default();
    let mut wal_superuser = pgarbor_storage::WalSuperuserSettings::default();
    let mut io_reloadable = pgarbor_storage::IoReloadableSettings::default();
    let mut pred_lock_per_rel: i64 = -2;
    let mut pred_lock_per_page: i64 = 2;
    for (k, v) in entries {
        match k.to_ascii_lowercase().as_str() {
            "wal_sync_method" => wal_sync_method = pgarbor_core::durability::validate_wal_sync_method(v)?.method,
            "checkpoint_timeout" => checkpointer.checkpoint_timeout_s = parse_sighup_int("checkpoint_timeout", v)?.max(30) as u64,
            "checkpoint_warning" => checkpointer.checkpoint_warning_s = parse_sighup_int("checkpoint_warning", v)?.max(0) as u64,
            "checkpoint_completion_target" => checkpointer.checkpoint_completion_target = parse_sighup_real("checkpoint_completion_target", v)?,
            "checkpoint_flush_after" => checkpointer.checkpoint_flush_after_blocks = parse_sighup_int("checkpoint_flush_after", v)?.max(0) as u64,
            "backend_flush_after" => checkpointer.backend_flush_after_blocks = parse_sighup_int("backend_flush_after", v)?.max(0) as u64,
            "wal_init_zero" => wal_superuser.wal_init_zero = parse_sighup_bool("wal_init_zero", v)?,
            "wal_compression" => wal_superuser.wal_compression = pgarbor_storage::WalCompression::parse(parse_sighup_enum("wal_compression", v)?)?,
            "wal_recycle" => wal_superuser.wal_recycle = parse_sighup_bool("wal_recycle", v)?,
            "ignore_checksum_failure" => wal_superuser.ignore_checksum_failure = parse_sighup_bool("ignore_checksum_failure", v)?,
            "zero_damaged_pages" => wal_superuser.zero_damaged_pages = parse_sighup_bool("zero_damaged_pages", v)?,
            "wal_writer_delay" => checkpointer.wal_writer_delay_ms = parse_sighup_int("wal_writer_delay", v)?.max(1) as u64,
            "wal_writer_flush_after" => checkpointer.wal_writer_flush_after_blocks = parse_sighup_int("wal_writer_flush_after", v)?.max(0) as u64,
            "bgwriter_delay" => checkpointer.bgwriter_delay_ms = parse_sighup_int("bgwriter_delay", v)?.max(10) as u64,
            "bgwriter_flush_after" => checkpointer.bgwriter_flush_after_blocks = parse_sighup_int("bgwriter_flush_after", v)?.max(0) as u64,
            "bgwriter_lru_maxpages" => checkpointer.bgwriter_lru_maxpages = parse_sighup_int("bgwriter_lru_maxpages", v)?.max(0) as u64,
            "bgwriter_lru_multiplier" => checkpointer.bgwriter_lru_multiplier = parse_sighup_real("bgwriter_lru_multiplier", v)?,
            "max_wal_size" => checkpointer.max_wal_size_mb = parse_sighup_int("max_wal_size", v)?.max(2) as u64,
            "min_wal_size" => checkpointer.min_wal_size_mb = parse_sighup_int("min_wal_size", v)?.max(2) as u64,
            "max_pred_locks_per_relation" => pred_lock_per_rel = parse_sighup_int("max_pred_locks_per_relation", v)?,
            "max_pred_locks_per_page" => pred_lock_per_page = parse_sighup_int("max_pred_locks_per_page", v)?,
            "io_combine_limit" => io_reloadable.io_combine_limit_blocks = parse_sighup_int("io_combine_limit", v)?.max(1) as u64,
            "io_workers" => io_reloadable.io_workers = parse_sighup_int("io_workers", v)?.max(1) as u64,
            "extension_control_path" => io_reloadable.extension_control_path = v.clone(),
            "synchronize_seqscans" => io_reloadable.synchronize_seqscans = parse_sighup_bool("synchronize_seqscans", v)?,
            "backtrace_functions" => io_reloadable.backtrace_functions = v.clone(),
            _ => {}
        }
    }
    Ok(EngineSighupSettings { wal_sync_method, checkpointer, wal_superuser, io_reloadable, pred_lock_per_rel, pred_lock_per_page })
}

fn apply_engine_sighup_settings(engine: &pgarbor_core::Engine, parsed: &EngineSighupSettings) {
    engine.set_wal_sync_method(parsed.wal_sync_method);
    engine.set_checkpointer_settings(parsed.checkpointer);
    engine.set_wal_superuser_settings(parsed.wal_superuser);
    engine.set_io_reloadable_settings(parsed.io_reloadable.clone());
    engine.ssi().set_pred_lock_limits(parsed.pred_lock_per_rel, parsed.pred_lock_per_page);
}

/// Apply persisted `auto_conf` + startup `-c` SIGHUP settings when opening/creating a database.
pub(crate) fn apply_initial_server_settings(db: &Database) -> Result<()> {
    let loaded = db.inner.server.current();
    let mut combined: Vec<(String, String)> = loaded.entries.as_ref().clone();
    combined.extend(db.inner.opts.settings.iter().cloned());
    if combined.is_empty() {
        return Ok(());
    }
    let parsed = parse_engine_sighup_settings(&combined, db.inner.default_wal_sync_method)?;
    let mut pred_locks_per_xact: Option<i64> = None;
    let mut locks_per_xact: Option<usize> = None;
    let mut notify_queue_pages: Option<u64> = None;
    let mut notify_buffers: Option<u64> = None;
    let mut serializable_buffers: Option<u64> = None;
    let mut wal_pm = pgarbor_storage::WalPostmasterSettings::default();
    let mut wal_pm_set = false;
    let mut io_pm = pgarbor_storage::IoPostmasterSettings::default();
    let mut io_pm_set = false;
    for (k, v) in &combined {
        match k.to_ascii_lowercase().as_str() {
            "max_pred_locks_per_transaction" => pred_locks_per_xact = Some(parse_sighup_int("max_pred_locks_per_transaction", v)?),
            "max_locks_per_transaction" => locks_per_xact = Some(parse_sighup_int("max_locks_per_transaction", v)?.max(10) as usize),
            "max_notify_queue_pages" => notify_queue_pages = Some(parse_sighup_int("max_notify_queue_pages", v)?.max(64) as u64),
            "notify_buffers" => notify_buffers = Some(parse_sighup_int("notify_buffers", v)?.max(16) as u64),
            "serializable_buffers" => serializable_buffers = Some(parse_sighup_int("serializable_buffers", v)?.max(16) as u64),
            "wal_buffers" => { wal_pm.wal_buffers_blocks = parse_sighup_int("wal_buffers", v)?; wal_pm_set = true; }
            "wal_decode_buffer_size" => { wal_pm.wal_decode_buffer_size_bytes = parse_sighup_int("wal_decode_buffer_size", v)?.max(65_536) as u64; wal_pm_set = true; }
            "max_files_per_process" => { wal_pm.max_files_per_process = parse_sighup_int("max_files_per_process", v)?.max(64) as u64; wal_pm_set = true; }
            "io_max_combine_limit" => { io_pm.io_max_combine_limit_blocks = parse_sighup_int("io_max_combine_limit", v)?.max(1) as u64; io_pm_set = true; }
            "io_method" => { io_pm.io_method = pgarbor_storage::IoMethod::parse(parse_sighup_enum("io_method", v)?)?; io_pm_set = true; }
            "io_max_concurrency" => { io_pm.io_max_concurrency = parse_sighup_int("io_max_concurrency", v)?; io_pm_set = true; }
            "ignore_system_indexes" => { io_pm.ignore_system_indexes = parse_sighup_bool("ignore_system_indexes", v)?; io_pm_set = true; }
            _ => {}
        }
    }
    apply_engine_sighup_settings(&db.inner.engine, &parsed);
    if let Some(v) = pred_locks_per_xact { db.inner.engine.ssi().set_max_pred_locks_per_transaction(v); }
    if let Some(v) = locks_per_xact { db.inner.engine.locks().set_max_locks_per_transaction(v); }
    if let Some(v) = notify_queue_pages { db.inner.notify.set_max_queue_pages(v); }
    if let Some(v) = notify_buffers { db.inner.notify.set_notify_buffers(v); }
    if let Some(v) = serializable_buffers { db.inner.engine.ssi().set_serializable_buffers(v); }
    if wal_pm_set { db.inner.engine.set_wal_postmaster_settings(wal_pm); }
    if io_pm_set { db.inner.engine.set_io_postmaster_settings(io_pm); }
    Ok(())
}

/// Inner body of [`reload_server_settings_atomic`]. Caller must already hold
/// `db.inner.server`'s `reload_lock`.
fn reload_server_settings_locked(db: &Database) -> Result<()> {
    let auto_entries = db.engine().branches().auto_conf()?;
    let main_entries = db.inner.server.main_conf_snapshot();
    let mut combined: Vec<(String, String)> = main_entries.as_ref().clone();
    combined.extend(auto_entries.iter().cloned());
    combined.extend(db.inner.opts.settings.iter().cloned());
    let parsed = parse_engine_sighup_settings(&combined, db.inner.default_wal_sync_method)?;
    db.inner.server.install_with(auto_entries, || {
        apply_engine_sighup_settings(&db.inner.engine, &parsed);
    });
    Ok(())
}

/// Read `auto_conf()` once, validate SIGHUP engine settings, then atomically install both
/// `ServerSettings` and the effective engine settings (falling back to defaults when reset).
/// Serialized under `ServerSettings::reload_lock` so concurrent reloads cannot overwrite newer
/// consistent state with older consistent state.
pub(crate) fn reload_server_settings_atomic(db: &Database) -> Result<()> {
    db.inner.server.with_reload_lock(|| reload_server_settings_locked(db))
}

/// Trigger a live configuration reload on `db` (equivalent to `SELECT pg_reload_conf()` / `SIGHUP`).
/// When `auto_conf_path` is supplied and present, its entries are validated before syncing into the
/// database's stored `auto_conf` or reloading live settings. Missing files (`NotFound`) are skipped
/// without clearing stored `auto_conf`. File sync and live install execute under a single
/// `ServerSettings::reload_lock` acquisition so concurrent reloads cannot observe or interleave
/// partial state.
pub fn reload_database_config(
    db: &Database,
    #[cfg(not(target_arch = "wasm32"))] auto_conf_path: Option<&Path>,
) -> Result<()> {
    db.inner.server.with_reload_lock(|| -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = auto_conf_path
            && let Some(file_entries) = read_auto_conf_file_if_present(path)?
        {
            parse_engine_sighup_settings(&file_entries, db.inner.default_wal_sync_method)?;
            db.engine().branches().alter_auto_conf(|settings| {
                *settings = file_entries;
            })?;
        }
        reload_server_settings_locked(db)
    })?;
    if let Some(autovacuum) = &db.autovacuum {
        autovacuum.reloaded();
    }
    db.run_reload_hooks()?;
    db.inner.conf_load_time_us.store(crate::ctx_build::now_pg_us()?, Ordering::Relaxed);
    Ok(())
}
