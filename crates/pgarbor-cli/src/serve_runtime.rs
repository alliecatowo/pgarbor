// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Runtime wiring helpers for `pgarbor serve`: pooler, branch disk-delta quotas, idle TTL
//! sweeping, metrics/audit env parsing, and combined HBA+TLS config reload.
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor::Database;
use pgarbor_branches::options::{BranchRef, DeleteOptions};
use pgarbor_branches::quota::{
    check_quota, find_expired_idle, BranchActivityTracker, BranchUsage, QuotaPolicy,
};
use pgarbor_common::{BranchId, Result};
use pgarbor_wire::audit_log::{AuditEvent, AuditLog};
use pgarbor_wire::pool::{ConnectionPool, PoolConfig, PoolMode, PoolSlot};
use pgarbor_wire::ServerHandle;

use crate::ctx::{CliError, CliResult};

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
        cfg.max_backends = size.unwrap_or(if default_max_conns > 0 { default_max_conns } else { cfg.max_backends });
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
) -> Option<pgarbor_wire::config::BranchSessionCheck> {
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

pub(crate) fn format_host_port(host: &str, port: u16) -> String {
    let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

pub(crate) fn parse_listen_addresses(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        let host = match trimmed {
            "" => continue,
            "*" => "0.0.0.0",
            h => h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(h),
        };
        let key = host.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(host.to_string());
        }
    }
    out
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

pub(crate) fn reload_authentication_timeout_with(
    read_setting: &impl Fn(&str) -> Option<String>,
    handle: &ServerHandle,
) {
    let secs = read_setting("authentication_timeout")
        .and_then(|raw| {
            let def = pgarbor::guc_def::find_def("authentication_timeout")?;
            pgarbor::guc_value::parse_int(def, &raw).ok()
        })
        .unwrap_or(60);
    handle.set_startup_timeout(Duration::from_secs(secs.max(1) as u64));
}

#[path = "serve_runtime_config.rs"]
mod config;

pub(crate) use config::{
    install_config_reload_hook, install_config_reload_hook_guarded, load_hba_with_optional_ident,
    load_masking_config, parse_oidc_env, parse_online_gc_env, reload_front_hba_and_tls,
    resolve_optional_path, start_runtime_workers, start_runtime_workers_with_log,
    stop_runtime_workers, ReloadHookOpts,
};
#[cfg(test)]
use config::{load_masking_config_from, parse_masking_config_toml, parse_oidc_from};

#[cfg(test)]
#[path = "serve_runtime_tests.rs"]
mod tests;
