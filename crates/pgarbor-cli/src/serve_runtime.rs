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
mod tests {
    use super::*;

    #[test]
    fn reload_authentication_timeout_updates_handle_live() {
        let dir = tempfile::tempdir().expect("td");
        let db_path = dir.path().join("auth_timeout.pga");
        let db = Database::create(&db_path, pgarbor::OpenOptions::default()).expect("db");
        let cfg = pgarbor_wire::ServerConfig::loopback("main");
        let server = pgarbor_wire::Server::start(db.clone(), cfg).expect("server");
        let handle = server.handle();
        install_config_reload_hook(&db, handle.clone(), false, false);
        assert!(server.handle().local_addr().is_some());

        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        s.simple_query("ALTER SYSTEM SET authentication_timeout = '12s'").expect("alter system");
        s.simple_query("SELECT pg_reload_conf()").expect("reload");
        assert_eq!(db.server_setting("authentication_timeout").as_deref(), Some("12s"));
        s.simple_query("ALTER SYSTEM RESET authentication_timeout").expect("reset");
        s.simple_query("SELECT pg_reload_conf()").expect("reload reset");
        server.shutdown().expect("shutdown");
        db.close().expect("close");
    }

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

    #[test]
    fn parse_listen_addresses_handles_empty_wildcard_and_dedup() {
        assert_eq!(parse_listen_addresses(""), Vec::<String>::new());
        assert_eq!(parse_listen_addresses("  ,  "), Vec::<String>::new());
        assert_eq!(parse_listen_addresses("*"), vec!["0.0.0.0"]);
        assert_eq!(parse_listen_addresses(" 127.0.0.1 , *, ::1, 127.0.0.1 "), vec!["127.0.0.1", "0.0.0.0", "::1"]);
        assert_eq!(parse_listen_addresses("[::1], ::1, localhost, LOCALHOST"), vec!["::1", "localhost"]);
        assert_eq!(format_host_port("::1", 5432), "[::1]:5432");
        assert_eq!(format_host_port("[::1]", 5432), "[::1]:5432");
        assert_eq!(format_host_port("127.0.0.1", 5432), "127.0.0.1:5432");
    }

    #[test]
    fn parse_oidc_from_enforces_exclusivity_length_and_no_secret_echo() {
        use std::collections::HashMap;
        let map_lookup = |pairs: &[(&str, &str)]| {
            let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            move |k: &str| Ok(m.get(k).cloned())
        };
        assert!(parse_oidc_from(map_lookup(&[])).expect("unset").is_none());
        assert!(parse_oidc_from(map_lookup(&[("PGARBOR_OIDC_ISSUER", "https://idp")])).is_err());
        let short = "super-short-secret-value";
        let err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET", short),
        ])).expect_err("short secret");
        assert!(!err.message.contains(short), "secret leaked in error: {}", err.message);
        let good_secret = "0123456789abcdef0123456789abcdef";
        assert!(parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_HS256_SECRET_ENV", "MY_SEC"),
        ])).is_err());
        let dir = tempfile::tempdir().expect("td");
        let sec_path = dir.path().join("oidc.key");
        std::fs::write(&sec_path, format!("{good_secret}\n")).expect("write");
        let auth = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET_FILE", sec_path.to_str().expect("utf8")),
            ("PGARBOR_OIDC_KID", "k1"), ("PGARBOR_OIDC_LEEWAY_SECS", "30"),
            ("PGARBOR_OIDC_ALLOWED_ROLES", "app, admin"), ("PGARBOR_OIDC_REQUIRE_EMAIL_VERIFIED", "false"),
            ("PGARBOR_OIDC_REQUIRE_TYP_JWT", "true"),
        ])).expect("valid").expect("some");
        assert_eq!(auth.config().leeway_secs, 30);
        assert!(!auth.config().require_email_verified && auth.config().require_typ_jwt);
        assert!(auth.config().allowed_roles.as_ref().is_some_and(|r| r.contains("app") && r.contains("admin")));
        #[cfg(unix)]
        {
            let link = dir.path().join("oidc-link.key");
            std::os::unix::fs::symlink(&sec_path, &link).expect("symlink");
            assert!(parse_oidc_from(map_lookup(&[
                ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
                ("PGARBOR_OIDC_HS256_SECRET_FILE", link.to_str().expect("utf8")),
            ])).is_err());
        }
        assert!(parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET_ENV", "MY_OIDC_SEC"), ("MY_OIDC_SEC", good_secret),
            ("PGARBOR_OIDC_LEEWAY_SECS", "301"),
        ])).is_err());
        assert!(parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_ALLOWED_ROLES", " , "),
        ])).is_err());
        // Blank and leading/trailing-whitespace KID must be rejected (B-P2-3, B-P2-5).
        for padded_kid in ["   ", " k1", "k1 ", "\tk1", "k1\t"] {
            let err = parse_oidc_from(map_lookup(&[
                ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
                ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_KID", padded_kid),
            ])).expect_err("blank or padded kid");
            assert!(err.message.contains("PGARBOR_OIDC_KID"), "kid={padded_kid:?} -> {}", err.message);
        }
        // Control and invisible formatting characters in PGARBOR_OIDC_KID must be rejected (B-P2-W51-4, B-1).
        for bad_kid in [
            "k1\u{0000}", "k1\n", "k\u{00AD}1", "k\u{034F}1", "\u{061C}k1", "k\u{180E}1",
            "k\u{200B}1", "k\u{200C}1", "k\u{200D}1", "k\u{2060}1", "\u{FEFF}k1", "k\u{202E}1",
        ] {
            let err = parse_oidc_from(map_lookup(&[
                ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
                ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_KID", bad_kid),
            ])).expect_err("bad kid");
            assert!(
                err.message.contains("control or invisible formatting characters"),
                "kid={bad_kid:?} -> {}",
                err.message
            );
        }
        // Oversized KID (> 256 bytes) must be rejected via try_with_kid (B-1).
        let long_kid = "k".repeat(257);
        let err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_KID", &long_kid),
        ])).expect_err("oversized kid");
        assert!(err.message.contains("256"), "oversized kid error -> {}", err.message);
        // Asymmetric files mutually exclusive with HS256 and each other.
        let jwks_path = dir.path().join("jwks.json");
        let pem_path = dir.path().join("pub.pem");
        std::fs::write(&jwks_path, b"{\"keys\":[]}").expect("write jwks");
        std::fs::write(&pem_path, b"-----BEGIN PUBLIC KEY-----\n-----END PUBLIC KEY-----\n").expect("write pem");
        let jwks_s = jwks_path.to_str().expect("utf8");
        let pem_s = pem_path.to_str().expect("utf8");
        for pairs in [
            vec![("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"), ("PGARBOR_OIDC_JWKS_FILE", jwks_s), ("PGARBOR_OIDC_PUBLIC_KEY_FILE", pem_s)],
            vec![("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"), ("PGARBOR_OIDC_JWKS_FILE", jwks_s), ("PGARBOR_OIDC_HS256_SECRET", good_secret)],
            vec![("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"), ("PGARBOR_OIDC_PUBLIC_KEY_FILE", pem_s), ("PGARBOR_OIDC_HS256_SECRET", good_secret)],
        ] {
            let err = parse_oidc_from(map_lookup(&pairs)).expect_err("must reject multiple sources");
            assert!(err.message.contains("exactly one"), "{}", err.message);
        }
        #[cfg(unix)]
        {
            let jwks_link = dir.path().join("jwks-link.json");
            std::os::unix::fs::symlink(&jwks_path, &jwks_link).expect("symlink");
            let err = parse_oidc_from(map_lookup(&[
                ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
                ("PGARBOR_OIDC_JWKS_FILE", jwks_link.to_str().expect("utf8")),
            ])).expect_err("symlink jwks");
            assert!(err.message.contains("PGARBOR_OIDC_JWKS_FILE"), "{}", err.message);
        }
        // Single JWKS/PEM source reaches AsymmetricVerifier loader (not rejected by env parser).
        let jwks_err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_JWKS_FILE", jwks_s),
        ])).expect_err("jwks stub/empty");
        assert!(!jwks_err.message.contains("exactly one") && !jwks_err.message.contains("could not open"), "{}", jwks_err.message);
        let pem_err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_PUBLIC_KEY_FILE", pem_s),
        ])).expect_err("pem stub/invalid");
        assert!(!pem_err.message.contains("exactly one") && !pem_err.message.contains("could not open"), "{}", pem_err.message);
    }

    #[test]
    fn parse_masking_config_validates_rules_salt_keys_and_files() {
        use std::collections::HashMap;
        let toml_ok = r#"
            salt = "my-secret-salt"

            [[rules]]
            table = "users"
            column = "email"
            rule = "salted_email"
            exempt_roles = ["admin"]
            exempt_branches = ["staging"]

            [[rules]]
            schema = "billing"
            table = "cards"
            column = "number"
            rule = "last4"
        "#;
        let parsed = parse_masking_config_toml(toml_ok).expect("valid masking config");
        assert_eq!(parsed.salt, b"my-secret-salt");
        let email_pol = parsed.registry.policy_for("public", "users", "email").expect("email policy");
        assert_eq!(email_pol.rule, pgarbor::MaskRule::SaltedEmail);
        assert!(email_pol.exempt_roles.contains("admin"));
        assert!(email_pol.exempt_branches.contains("staging"));
        let card_pol = parsed.registry.policy_for("billing", "cards", "number").expect("card policy");
        assert_eq!(card_pol.rule, pgarbor::MaskRule::Last4);

        // Unkeyed-only config does not require salt.
        let unkeyed = "[[rules]]\ntable = \"u\"\ncolumn = \"ssn\"\nrule = \"redact\"\n";
        assert!(parse_masking_config_toml(unkeyed).expect("unkeyed ok").salt.is_empty());

        // Keyed rule without salt fails closed.
        let keyed_no_salt = "[[rules]]\ntable = \"u\"\ncolumn = \"ssn\"\nrule = \"salted_hash\"\n";
        assert!(parse_masking_config_toml(keyed_no_salt).is_err());

        // Unknown rule names (including zero/constant) and unknown keys fail closed.
        for bad in [
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"zero\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"constant\"\n",
            "bogus = true\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nunknown = 1\n",
            "[[rules]]\nschema = \"\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            // Wave 48: B-P2-3 whitespace salt, padded identifiers, and duplicate target rules.
            "salt = \"   \\t\\n \"\n[[rules]]\ntable = \"u\"\ncolumn = \"ssn\"\nrule = \"salted_hash\"\n",
            "[[rules]]\nschema = \" public\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u \"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \" c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\" admin\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"staging \"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n[[rules]]\nschema = \"public\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"redact\"\n",
            // Wave 49: NUL and control characters rejected in masking identifiers and exemptions.
            "[[rules]]\nschema = \"pub\\u0000lic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\\nb\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u007fd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\tin\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u001faging\"]\n",
            // Wave 50: Unicode C1 control characters (U+0080..=U+009F) rejected as well.
            "[[rules]]\nschema = \"pub\\u0085lic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u009bd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u0080in\"]\n",
            // Wave 51: line/paragraph separators and Unicode bidi format chars rejected as well.
            "[[rules]]\nschema = \"pub\\u2028lic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\\u2029b\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200ed\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200fd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u202ain\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u202ein\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u2066aging\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u2069aging\"]\n",
            // Wave 52: B-P2-W51-4 — soft hyphen, ALM, ZWSP/ZWNJ/ZWJ, and BOM rejected too.
            "[[rules]]\nschema = \"pub\\u00adlic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\\u061cb\"\ncolumn = \"c\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200bd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200cd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200dd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"\\ufeffadmin\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u200baging\"]\n",
            // Wave 54: B-1 shared is_forbidden_kid_char rejects U+034F, U+180E, and U+2060 too.
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u034fd\"\nrule = \"keep\"\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u180ein\"]\n",
            "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u2060aging\"]\n",
        ] {
            let err = parse_masking_config_toml(bad).expect_err(&format!("expected rejected: {bad}"));
            if bad.contains("\\u") {
                assert!(
                    err.message.contains("control or invisible formatting characters"),
                    "bad={bad} -> {}",
                    err.message
                );
            }
        }

        // File + env fallback + symlink check.
        let dir = tempfile::tempdir().expect("td");
        let cfg_path = dir.path().join("mask.toml");
        std::fs::write(&cfg_path, toml_ok).expect("write");
        let env_map: HashMap<String, String> = [("PGARBOR_MASKING_CONFIG".to_string(), cfg_path.to_str().expect("utf8").to_string())].into_iter().collect();
        let lookup = |k: &str| Ok(env_map.get(k).cloned());
        assert!(load_masking_config_from(None, lookup).expect("from env").is_some());
        assert!(load_masking_config_from(Some(&cfg_path), |_| Ok(None)).expect("from cli").is_some());
        assert!(load_masking_config_from(None, |_| Ok(None)).expect("unset").is_none());
        #[cfg(unix)]
        {
            let link = dir.path().join("mask-link.toml");
            std::os::unix::fs::symlink(&cfg_path, &link).expect("symlink");
            assert!(load_masking_config_from(Some(&link), |_| Ok(None)).is_err());
        }
    }
}
