// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Runtime wiring helpers for `pgarbor serve`: pooler, branch disk-delta quotas, idle TTL
//! sweeping, metrics/audit env parsing, and combined HBA+TLS config reload.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor::reclaim_worker::{ReclaimWorker, ReclaimWorkerConfig};
use pgarbor::Database;
use pgarbor_branches::options::{BranchRef, DeleteOptions};
use pgarbor_branches::quota::{
    check_quota, find_expired_idle, BranchActivityTracker, BranchUsage, QuotaPolicy,
};
use pgarbor_common::{BranchId, PgError, Result, SqlState};
use pgarbor_wire::audit_log::{AuditEvent, AuditLog};
use pgarbor_wire::pool::{ConnectionPool, PoolConfig, PoolMode, PoolSlot};
use pgarbor_wire::ServerHandle;

use crate::ctx::{CliError, CliResult, Ctx};

#[derive(Clone, Debug, Default)]
pub(crate) struct ServePoolAndQuota {
    pub(crate) pool: Option<PoolConfig>,
    pub(crate) quota: QuotaPolicy,
    pub(crate) activity_tracker: BranchActivityTracker,
}

fn read_optional_env_utf8(name: &str) -> CliResult<Option<String>> {
    let Some(raw) = std::env::var_os(name) else { return Ok(None) };
    raw.into_string().map(Some)
        .map_err(|_| CliError::refused(format!("invalid {name}: must be valid UTF-8")))
}

pub(crate) fn parse_pool_mode_str(raw: &str) -> CliResult<Option<PoolMode>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return Ok(None); }
    PoolMode::parse(trimmed).map(Some)
        .map_err(|e| CliError::refused(format!("invalid PGARBOR_POOL_MODE \"{raw}\": {e}")))
}

fn parse_positive_u64_str(name: &str, raw: &str) -> CliResult<Option<u64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return Ok(None); }
    match trimmed.parse::<u64>() {
        Ok(n) if n >= 1 => Ok(Some(n)),
        _ => Err(CliError::refused(format!("invalid {name} \"{raw}\": expected positive integer >= 1"))),
    }
}

pub(crate) fn parse_pool_size_str(raw: &str) -> CliResult<Option<usize>> {
    let Some(n) = parse_positive_u64_str("PGARBOR_POOL_SIZE", raw)? else { return Ok(None) };
    usize::try_from(n).map(Some)
        .map_err(|_| CliError::refused(format!("invalid PGARBOR_POOL_SIZE \"{raw}\": value out of range")))
}

pub(crate) fn parse_branch_quota_mb_str(raw: &str) -> CliResult<Option<u64>> {
    let Some(mb) = parse_positive_u64_str("PGARBOR_BRANCH_QUOTA_MB", raw)? else { return Ok(None) };
    mb.checked_mul(1024 * 1024).map(Some)
        .ok_or_else(|| CliError::refused(format!("invalid PGARBOR_BRANCH_QUOTA_MB \"{raw}\": byte size overflow")))
}

pub(crate) fn parse_branch_idle_ttl_secs_str(raw: &str) -> CliResult<Option<Duration>> {
    Ok(parse_positive_u64_str("PGARBOR_BRANCH_IDLE_TTL_SECS", raw)?.map(Duration::from_secs))
}

pub(crate) fn parse_pool_and_quota_env(default_max_conns: usize) -> CliResult<ServePoolAndQuota> {
    let mode = read_optional_env_utf8("PGARBOR_POOL_MODE")?.map(|s| parse_pool_mode_str(&s)).transpose()?.flatten();
    let size = read_optional_env_utf8("PGARBOR_POOL_SIZE")?.map(|s| parse_pool_size_str(&s)).transpose()?.flatten();
    let max_delta_bytes = read_optional_env_utf8("PGARBOR_BRANCH_QUOTA_MB")?.map(|s| parse_branch_quota_mb_str(&s)).transpose()?.flatten();
    let idle_ttl = read_optional_env_utf8("PGARBOR_BRANCH_IDLE_TTL_SECS")?.map(|s| parse_branch_idle_ttl_secs_str(&s)).transpose()?.flatten();
    let pool = if mode.is_some() || size.is_some() {
        let mut cfg = PoolConfig::default();
        if let Some(m) = mode { cfg.mode = m; }
        cfg.max_backends = size.unwrap_or_else(|| if default_max_conns > 0 { default_max_conns } else { cfg.max_backends });
        cfg.validate().map_err(|e| CliError::refused(e.to_string()))?;
        Some(cfg)
    } else {
        None
    };
    Ok(ServePoolAndQuota {
        pool,
        quota: QuotaPolicy { max_delta_bytes, idle_ttl, exempt_branches: Vec::new() },
        activity_tracker: BranchActivityTracker::new(),
    })
}

pub(crate) fn parse_metrics_port_str(raw: &str) -> CliResult<Option<u16>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return Ok(None); }
    trimmed.parse::<u16>().map(Some)
        .map_err(|_| CliError::refused(format!("invalid PGARBOR_METRICS_PORT \"{raw}\": expected port 0..=65535")))
}

pub(crate) fn parse_metrics_port_env() -> CliResult<Option<u16>> {
    let Some(raw) = std::env::var_os("PGARBOR_METRICS_PORT") else { return Ok(None) };
    let text = raw.into_string()
        .map_err(|_| CliError::refused("invalid PGARBOR_METRICS_PORT: must be valid UTF-8"))?;
    parse_metrics_port_str(&text)
}

pub(crate) fn open_audit_log_env() -> CliResult<Option<Arc<AuditLog>>> {
    let Some(raw) = std::env::var_os("PGARBOR_AUDIT_LOG") else { return Ok(None) };
    if raw.is_empty() { return Ok(None); }
    AuditLog::open(Path::new(&raw)).map(Arc::new).map(Some)
        .map_err(|e| CliError::refused(e.into_inner().message))
}

pub(crate) fn audit_reload(
    audit_log: &Option<Arc<AuditLog>>,
    branch: &str,
    client: &str,
    event: &str,
    detail: &str,
) {
    if let Some(audit) = audit_log {
        let _ = audit.append(AuditEvent {
            event: event.into(),
            branch: branch.into(),
            client: client.into(),
            detail: detail.into(),
            ..AuditEvent::default()
        });
    }
}

/// Build the shared bounded [`ConnectionPool`] enforcing `PGARBOR_POOL_MODE`/`PGARBOR_POOL_SIZE`.
pub(crate) fn build_connection_pool(cfg: &PoolConfig) -> CliResult<Arc<ConnectionPool<PoolSlot>>> {
    let slots = (0..cfg.max_backends).map(|id| PoolSlot { id }).collect();
    ConnectionPool::new_with_reset(cfg.clone(), slots, None)
        .map(Arc::new)
        .map_err(|e| CliError::refused(e.to_string()))
}

/// Evaluate disk-delta quota for `branch_id`, returning `53100 DISK_FULL` for non-protected
/// branches exceeding `policy.max_delta_bytes`.
pub(crate) fn check_branch_quota(
    db: &Database,
    policy: &QuotaPolicy,
    branch_id: &BranchId,
    tracker: &BranchActivityTracker,
) -> Result<()> {
    let now = crate::humanize::now_unix_ms();
    let id_str = branch_id.to_hyphenated();
    if policy.max_delta_bytes.is_none() {
        tracker.touch(&id_str, now);
        return Ok(());
    }
    let mgr = db.engine().branches();
    let rec = mgr.get(&BranchRef::Id(*branch_id))?;
    let protected = mgr.is_protected(branch_id)?;
    if protected || policy.is_exempt(&rec.name) {
        tracker.touch(&id_str, now);
        return Ok(());
    }
    let (spaces, _) = mgr.space()?;
    let exclusive_bytes = spaces
        .iter()
        .find(|s| s.id == *branch_id)
        .map_or(0, |s| s.exclusive_bytes);
    let usage = BranchUsage {
        name: rec.name,
        exclusive_bytes,
        last_active_unix_ms: now,
        protected,
    };
    check_quota(policy, &usage).map_err(|e| e.to_pg_error())?;
    tracker.touch(&id_str, now);
    Ok(())
}

/// Build the session-time hook wired into `ServerConfig::branch_session_check`.
/// Returns `None` when neither quota nor idle TTL is configured (zero overhead when unset).
pub(crate) fn build_branch_session_check(
    db: &Database,
    policy: &QuotaPolicy,
    tracker: &BranchActivityTracker,
) -> Option<Arc<dyn Fn(&BranchId) -> Result<()> + Send + Sync>> {
    if policy.max_delta_bytes.is_none() && policy.idle_ttl.is_none() {
        return None;
    }
    let db = db.clone();
    let policy = policy.clone();
    let tracker = tracker.clone();
    Some(Arc::new(move |branch_id| check_branch_quota(&db, &policy, branch_id, &tracker)))
}

/// Soft-delete expired idle non-protected branches that have no active sessions or active children.
pub(crate) fn sweep_idle_branches(
    db: &Database,
    policy: &QuotaPolicy,
    tracker: &BranchActivityTracker,
    now_unix_ms: u64,
    has_active_sessions: impl Fn(&BranchId) -> bool,
) -> Vec<String> {
    if policy.idle_ttl.is_none() {
        return Vec::new();
    }
    let mgr = db.engine().branches();
    let Ok(active) = mgr.list(false) else {
        return Vec::new();
    };
    let active_parents: BTreeSet<BranchId> = active.iter().filter_map(|r| r.parent).collect();
    let mut usages = Vec::with_capacity(active.len());
    let mut ids_by_name = std::collections::BTreeMap::new();
    for rec in &active {
        let id_str = rec.id.to_hyphenated();
        let active_sessions = has_active_sessions(&rec.id);
        if active_sessions {
            tracker.touch(&id_str, now_unix_ms);
        }
        let is_protected = mgr.is_protected(&rec.id).unwrap_or(true);
        let has_children = active_parents.contains(&rec.id);
        let meta_last = mgr
            .dx_meta(&rec.id)
            .ok()
            .and_then(|m| m.last_connected_unix_ms)
            .unwrap_or(0);
        let tracked = tracker
            .last_active(&id_str)
            .or_else(|| tracker.last_active(&rec.name))
            .unwrap_or(0);
        let last_active_unix_ms = tracked
            .max(meta_last)
            .max(rec.updated_unix_ms)
            .max(rec.created_unix_ms);
        ids_by_name.insert(rec.name.clone(), id_str);
        usages.push(BranchUsage {
            name: rec.name.clone(),
            exclusive_bytes: 0,
            last_active_unix_ms,
            protected: is_protected || active_sessions || has_children,
        });
    }
    let mut deleted = Vec::new();
    for name in find_expired_idle(policy, &usages, now_unix_ms) {
        if mgr
            .delete_checked(&BranchRef::Name(name.clone()), &DeleteOptions { retain: true, allow_default: false })
            .is_ok()
        {
            if let Some(id_str) = ids_by_name.get(&name) {
                tracker.remove(id_str);
            }
            tracker.remove(&name);
            deleted.push(name);
        }
    }
    deleted
}

/// Spawn the background TTL & idle-branch sweep thread when writable.
pub(crate) fn spawn_branch_sweep(
    db: &Database,
    handle: ServerHandle,
    stop_flag: Arc<AtomicBool>,
    tracker: BranchActivityTracker,
    quota: QuotaPolicy,
) -> Option<std::thread::JoinHandle<()>> {
    let sweep_db = db.clone();
    let sweep_interval = quota
        .idle_ttl
        .map(|ttl| ttl.clamp(Duration::from_secs(1), Duration::from_secs(60)))
        .unwrap_or(Duration::from_secs(60));
    std::thread::Builder::new()
        .name("pgarbor-branch-sweep".into())
        .spawn(move || {
            let mut next_sweep = Instant::now() + sweep_interval;
            while !stop_flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(50));
                if Instant::now() >= next_sweep {
                    next_sweep = Instant::now() + sweep_interval;
                    let now = crate::humanize::now_unix_ms();
                    let _ = sweep_db.engine().branches().sweep_expired(now, |id| {
                        let active = handle.has_sessions_on_branch(&id.to_hyphenated());
                        if active { tracker.touch(&id.to_hyphenated(), now); }
                        active
                    });
                    let _ = sweep_idle_branches(&sweep_db, &quota, &tracker, now, |id| {
                        handle.has_sessions_on_branch(&id.to_hyphenated())
                    });
                }
            }
        })
        .ok()
}

pub(crate) fn parse_online_gc_bool_str(raw: &str) -> CliResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "no" | "off" => Ok(false),
        "1" | "true" | "yes" | "on" => Ok(true),
        _ => Err(CliError::refused(format!(
            "invalid PGARBOR_ONLINE_GC \"{raw}\": expected 1/0, true/false, yes/no, or on/off"
        ))),
    }
}

pub(crate) fn parse_history_window_secs_str(raw: &str) -> CliResult<Option<u64>> {
    let Some(secs) = parse_positive_u64_str("PGARBOR_HISTORY_WINDOW_SECS", raw)? else {
        return Ok(None);
    };
    secs.checked_mul(1_000_000).map(Some).ok_or_else(|| {
        CliError::refused(format!("invalid PGARBOR_HISTORY_WINDOW_SECS \"{raw}\": duration overflow"))
    })
}

pub(crate) fn parse_history_size_mb_str(raw: &str) -> CliResult<Option<u64>> {
    let Some(mb) = parse_positive_u64_str("PGARBOR_HISTORY_SIZE_MB", raw)? else {
        return Ok(None);
    };
    mb.checked_mul(1024 * 1024).map(Some).ok_or_else(|| {
        CliError::refused(format!("invalid PGARBOR_HISTORY_SIZE_MB \"{raw}\": byte size overflow"))
    })
}

/// Parse optional online GC env configuration; returns `Ok(None)` when unset or disabled.
pub(crate) fn parse_online_gc_env() -> CliResult<Option<ReclaimWorkerConfig>> {
    let enabled = read_optional_env_utf8("PGARBOR_ONLINE_GC")?
        .map(|s| parse_online_gc_bool_str(&s))
        .transpose()?
        .unwrap_or(false);
    let window_us = read_optional_env_utf8("PGARBOR_HISTORY_WINDOW_SECS")?
        .map(|s| parse_history_window_secs_str(&s))
        .transpose()?
        .flatten();
    let size_bytes = read_optional_env_utf8("PGARBOR_HISTORY_SIZE_MB")?
        .map(|s| parse_history_size_mb_str(&s))
        .transpose()?
        .flatten();
    if !enabled {
        return Ok(None);
    }
    let mut cfg = ReclaimWorkerConfig::default();
    if let Some(w) = window_us { cfg.history_window_us = w; }
    if let Some(s) = size_bytes { cfg.history_size_bytes = s; }
    Ok(Some(cfg))
}

/// Log configured pool/quota/TTL/GC options and start background sweep and optional reclaim worker.
pub(crate) fn start_runtime_workers_with_log(
    log: &mut dyn FnMut(&str),
    db: &Database,
    read_only: bool,
    branch: &str,
    handle: ServerHandle,
    limits: &ServePoolAndQuota,
    online_gc: Option<&ReclaimWorkerConfig>,
) -> (Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>, Option<ReclaimWorker>) {
    if let Some(ref pool) = limits.pool {
        log(&format!("pgarbor: pooler configured: mode={}, size={}", pool.mode, pool.max_backends));
    }
    if let Some(bytes) = limits.quota.max_delta_bytes {
        log(&format!("pgarbor: branch disk-delta quota: {bytes} bytes"));
    }
    if let Some(ttl) = limits.quota.idle_ttl {
        log(&format!("pgarbor: branch idle TTL: {}s", ttl.as_secs()));
        limits.activity_tracker.touch(branch, crate::humanize::now_unix_ms());
    }
    let sweep_stop = Arc::new(AtomicBool::new(false));
    let sweep_thread = (!read_only)
        .then(|| spawn_branch_sweep(db, handle, Arc::clone(&sweep_stop), limits.activity_tracker.clone(), limits.quota.clone()))
        .flatten();
    let reclaim_worker = if !read_only {
        online_gc.and_then(|cfg| {
            match ReclaimWorker::start(db.clone(), cfg.clone()) {
                Ok(w) if w.is_running() => {
                    log(&format!(
                        "pgarbor: online reclaim GC enabled: window={}s, size={}MiB",
                        cfg.history_window_us / 1_000_000,
                        cfg.history_size_bytes / (1024 * 1024),
                    ));
                    Some(w)
                }
                Ok(_) => None,
                Err(e) => {
                    log(&format!("pgarbor: warning: online reclaim GC disabled: {}", e.message));
                    None
                }
            }
        })
    } else {
        None
    };
    (sweep_stop, sweep_thread, reclaim_worker)
}

/// Log configured pool/quota/TTL/GC options and start background sweep and optional reclaim worker.
pub(crate) fn start_runtime_workers(
    ctx: &mut Ctx,
    db: &Database,
    read_only: bool,
    branch: &str,
    handle: ServerHandle,
    limits: &ServePoolAndQuota,
    online_gc: Option<&ReclaimWorkerConfig>,
) -> (Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>, Option<ReclaimWorker>) {
    start_runtime_workers_with_log(&mut |m| ctx.info(m), db, read_only, branch, handle, limits, online_gc)
}

/// Stop background reclaim worker and idle-branch sweep thread cleanly.
pub(crate) fn stop_runtime_workers(
    sweep_stop: &AtomicBool,
    sweep_thread: Option<std::thread::JoinHandle<()>>,
    reclaim_worker: Option<ReclaimWorker>,
) {
    if let Some(w) = reclaim_worker {
        w.stop();
    }
    sweep_stop.store(true, Ordering::Release);
    if let Some(t) = sweep_thread {
        let _ = t.join();
    }
}

/// Resolve an optional config file path relative to `data_dir`.
pub(crate) fn resolve_optional_path(data_dir: &Path, raw: Option<&str>) -> Option<PathBuf> {
    raw.filter(|s| !s.trim().is_empty()).map(|v| {
        let p = Path::new(v);
        if p.is_absolute() { p.to_path_buf() } else { data_dir.join(p) }
    })
}

/// Load `pg_hba.conf`, attaching `pg_ident.conf` when provided.
pub(crate) fn load_hba_with_optional_ident(
    hba_path: &Path,
    ident_path: Option<&Path>,
) -> CliResult<pgarbor_wire::hba::Rules> {
    match ident_path {
        Some(ident) => pgarbor_wire::hba::Rules::load_with_ident(hba_path, ident),
        None => pgarbor_wire::hba::Rules::load(hba_path),
    }
    .map_err(|e| CliError::refused(e.into_inner().message))
}

/// Reload HBA (with optional `ident_file`) and TLS config, recording audit events.
pub(crate) fn reload_front_hba_and_tls(
    hba_path: &Path,
    ident_path: Option<&Path>,
    cfg: &pgarbor_wire::ServerConfig,
    audit_log: &Option<Arc<AuditLog>>,
    branch: &str,
    listen_label: &str,
) -> CliResult<()> {
    if cfg.hba.is_some() && hba_path.exists() {
        match load_hba_with_optional_ident(hba_path, ident_path).and_then(|r| cfg.reload_hba(r).map_err(CliError::from)) {
            Ok(()) => {
                audit_reload(audit_log, branch, listen_label, "hba_reload", "ok");
            }
            Err(err) => {
                audit_reload(audit_log, branch, listen_label, "hba_reload_failed", &err.message);
                return Err(err);
            }
        }
    }
    if let Some(ref id) = cfg.tls_identity {
        match id.reload() {
            Ok(()) => {
                audit_reload(audit_log, branch, listen_label, "tls_reload", "ok");
            }
            Err(err) => {
                audit_reload(audit_log, branch, listen_label, "tls_reload_failed", &err.message);
                return Err(CliError::refused(err.into_inner().message));
            }
        }
    }
    Ok(())
}

/// Register `db.on_config_reload` to reload HBA (with ident maps) and TLS together.
pub(crate) fn install_config_reload_hook(
    db: &Database,
    handle: ServerHandle,
    has_hba: bool,
    has_tls: bool,
) {
    install_config_reload_hook_guarded(db, handle, ReloadHookOpts { has_hba, has_tls, ..Default::default() });
}

#[derive(Default)]
pub(crate) struct ReloadHookOpts {
    pub has_hba: bool,
    pub has_tls: bool,
    pub skip_guard: Option<Arc<AtomicBool>>,
    pub audit_log: Option<Arc<AuditLog>>,
    pub branch: String,
    pub listen_label: String,
}

/// Register `db.on_config_reload` with optional SIGHUP re-entrancy guard and audit logging.
pub(crate) fn install_config_reload_hook_guarded(
    db: &Database,
    handle: ServerHandle,
    opts: ReloadHookOpts,
) {
    let ReloadHookOpts { has_hba, has_tls, skip_guard, audit_log, branch, listen_label } = opts;
    if !has_hba && !has_tls {
        return;
    }
    db.on_config_reload(move || {
        if skip_guard.as_ref().is_some_and(|g| g.load(Ordering::Acquire)) {
            return Ok(());
        }
        let mut errors = Vec::new();
        if has_hba {
            match handle.reload_hba() {
                Ok(()) => audit_reload(&audit_log, &branch, &listen_label, "hba_reload", "ok"),
                Err(err) => {
                    audit_reload(&audit_log, &branch, &listen_label, "hba_reload_failed", &err.message);
                    errors.push(format!("hba: {}", err.message));
                }
            }
        }
        if has_tls {
            match handle.reload_tls() {
                Ok(()) => audit_reload(&audit_log, &branch, &listen_label, "tls_reload", "ok"),
                Err(err) => {
                    audit_reload(&audit_log, &branch, &listen_label, "tls_reload_failed", &err.message);
                    errors.push(format!("tls: {}", err.message));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("config reload failed: {}", errors.join("; ")),
            ))
        }
    });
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
        assert_eq!(parse_branch_idle_ttl_secs_str("300").expect("valid"), Some(Duration::from_secs(300)));
        assert!(parse_branch_idle_ttl_secs_str("0").is_err());
        assert!(parse_branch_idle_ttl_secs_str("nope").is_err());
    }

    #[test]
    fn quota_check_returns_53100_for_over_quota_unprotected_branch_and_spares_main() {
        let db = Database::in_memory().expect("db");
        let main_id = db.engine().branches().get(&BranchRef::name("main")).expect("main").id;
        db.create_branch("feat", "main").expect("create feat");
        let feat_id = db.engine().branches().get(&BranchRef::name("feat")).expect("feat").id;
        {
            let mut s = db.session("feat", pgarbor::SessionOptions::default()).expect("session");
            s.simple_query("CREATE TABLE big (id int, body text); INSERT INTO big SELECT g, repeat('x', 500) FROM generate_series(1, 200) g;").expect("insert");
            s.close();
        }
        let policy = QuotaPolicy { max_delta_bytes: Some(1024), idle_ttl: None, exempt_branches: Vec::new() };
        let tracker = BranchActivityTracker::new();
        assert!(check_branch_quota(&db, &policy, &main_id, &tracker).is_ok());
        let err = check_branch_quota(&db, &policy, &feat_id, &tracker).expect_err("feat over quota");
        assert_eq!(err.sqlstate.code(), "53100");
        assert!(err.message.contains("feat"), "got: {}", err.message);
    }

    #[test]
    fn parse_online_gc_env_helpers_validate_inputs() {
        assert!(!parse_online_gc_bool_str("").expect("empty"));
        assert!(!parse_online_gc_bool_str("0").expect("zero"));
        assert!(!parse_online_gc_bool_str("false").expect("false"));
        assert!(parse_online_gc_bool_str("1").expect("one"));
        assert!(parse_online_gc_bool_str(" true ").expect("true"));
        assert!(parse_online_gc_bool_str("yes").expect("yes"));
        assert!(parse_online_gc_bool_str("on").expect("on"));
        assert!(parse_online_gc_bool_str("maybe").is_err());

        assert_eq!(parse_history_window_secs_str("").expect("empty"), None);
        assert_eq!(parse_history_window_secs_str("3600").expect("hour"), Some(3_600_000_000));
        assert!(parse_history_window_secs_str("0").is_err());
        assert!(parse_history_window_secs_str("9999999999999999").is_err());
        assert!(parse_history_window_secs_str("abc").is_err());

        assert_eq!(parse_history_size_mb_str("").expect("empty"), None);
        assert_eq!(parse_history_size_mb_str("512").expect("512m"), Some(512 * 1024 * 1024));
        assert!(parse_history_size_mb_str("0").is_err());
        assert!(parse_history_size_mb_str("9999999999999999").is_err());
        assert!(parse_history_size_mb_str("nope").is_err());
    }

    #[test]
    fn sweep_idle_branches_deletes_only_expired_unprotected_inactive_branches() {
        let db = Database::in_memory().expect("db");
        db.create_branch("idle-drop", "main").expect("create idle-drop");
        db.create_branch("busy-keep", "main").expect("create busy-keep");
        let busy_id = db.engine().branches().get(&BranchRef::name("busy-keep")).expect("busy").id;
        let policy = QuotaPolicy {
            max_delta_bytes: None,
            idle_ttl: Some(Duration::from_secs(60)),
            exempt_branches: Vec::new(),
        };
        let tracker = BranchActivityTracker::new();
        let future_now = crate::humanize::now_unix_ms().saturating_add(120_000);
        let deleted = sweep_idle_branches(&db, &policy, &tracker, future_now, |id| *id == busy_id);
        assert_eq!(deleted, vec!["idle-drop".to_string()]);
        let remaining: Vec<String> = db.list_branches(false).expect("list").into_iter().map(|b| b.name).collect();
        assert!(remaining.contains(&"main".to_string()));
        assert!(remaining.contains(&"busy-keep".to_string()));
        assert!(!remaining.contains(&"idle-drop".to_string()));
    }
}
