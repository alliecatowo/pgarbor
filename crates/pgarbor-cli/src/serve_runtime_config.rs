// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! OIDC, masking, online GC, runtime worker, and HBA+TLS reload helpers for `pgarbor serve`.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pgarbor::reclaim_worker::{ReclaimWorker, ReclaimWorkerConfig};
use pgarbor::Database;
use pgarbor_common::{PgError, SqlState};
use pgarbor_wire::audit_log::AuditLog;
use pgarbor_wire::ServerHandle;

use crate::ctx::{CliError, CliResult, Ctx};

use super::{
    audit_reload, parse_history_size_mb_str, parse_history_window_secs_str,
    parse_online_gc_bool_str, read_optional_env_utf8, spawn_branch_sweep, ServePoolAndQuota,
};

fn parse_strict_bool(name: &str, raw: &str) -> CliResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(CliError::refused(format!("invalid {name}: expected 1/0, true/false, yes/no, or on/off"))),
    }
}

const MAX_SECRET_FILE_BYTES: usize = 64 * 1024;
const MAX_CONFIG_FILE_BYTES: usize = 1024 * 1024;

fn read_regular_file_bounded(
    path: &Path,
    label: &str,
    max_bytes: usize,
    strip_trailing_newline: bool,
) -> CliResult<Vec<u8>> {
    use std::io::Read as _;
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| CliError::refused(format!("could not inspect {label}: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(CliError::refused(format!("{label} must not be a symlink")));
        }
        if !meta.file_type().is_file() {
            return Err(CliError::refused(format!("{label} must be a regular file")));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts
        .open(path)
        .map_err(|e| CliError::refused(format!("could not open {label}: {e}")))?;
    if !crate::open::is_regular_disk_file(&file)
        .map_err(|e| CliError::refused(format!("could not stat {label}: {e}")))?
    {
        return Err(CliError::refused(format!("{label} must be a regular file")));
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| CliError::refused(format!("could not read {label}: {e}")))?;
    if buf.len() > max_bytes {
        return Err(CliError::refused(format!("{label} exceeds {max_bytes} byte limit")));
    }
    if strip_trailing_newline {
        if buf.ends_with(b"\r\n") {
            buf.truncate(buf.len() - 2);
        } else if buf.ends_with(b"\n") {
            buf.pop();
        }
    }
    Ok(buf)
}

pub(super) fn parse_oidc_from(
    lookup: impl Fn(&str) -> CliResult<Option<String>>,
) -> CliResult<Option<pgarbor_wire::auth::oidc::OidcAuth>> {
    use pgarbor_wire::auth::oidc::{
        AsymmetricVerifier, Hs256Verifier, OidcAuth, OidcConfig, SignatureVerifier, MAX_LEEWAY_SECS,
    };
    let get = |k| -> CliResult<Option<String>> { Ok(lookup(k)?.filter(|s| !s.is_empty())) };
    let (issuer, audience) = (get("PGARBOR_OIDC_ISSUER")?, get("PGARBOR_OIDC_AUDIENCE")?);
    let (sec_file, sec_env, sec_lit) = (
        get("PGARBOR_OIDC_HS256_SECRET_FILE")?,
        get("PGARBOR_OIDC_HS256_SECRET_ENV")?,
        get("PGARBOR_OIDC_HS256_SECRET")?,
    );
    let (jwks_file, pubkey_file) = (
        get("PGARBOR_OIDC_JWKS_FILE")?,
        get("PGARBOR_OIDC_PUBLIC_KEY_FILE")?,
    );
    let kid = match lookup("PGARBOR_OIDC_KID")? {
        Some(raw) if !raw.is_empty() => {
            if raw.chars().any(pgarbor_wire::auth::oidc::is_forbidden_kid_char) {
                return Err(CliError::refused(
                    "PGARBOR_OIDC_KID must not contain control or invisible formatting characters",
                ));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CliError::refused("PGARBOR_OIDC_KID must not be blank"));
            }
            if raw != trimmed {
                return Err(CliError::refused(
                    "PGARBOR_OIDC_KID must not have leading or trailing whitespace",
                ));
            }
            Some(raw)
        }
        _ => None,
    };
    let leeway_raw = get("PGARBOR_OIDC_LEEWAY_SECS")?;
    let roles_raw = get("PGARBOR_OIDC_ALLOWED_ROLES")?;
    let email_ver_raw = get("PGARBOR_OIDC_REQUIRE_EMAIL_VERIFIED")?;
    let typ_jwt_raw = get("PGARBOR_OIDC_REQUIRE_TYP_JWT")?;
    let any_set = [
        &issuer, &audience, &sec_file, &sec_env, &sec_lit, &jwks_file, &pubkey_file,
        &kid, &leeway_raw, &roles_raw, &email_ver_raw, &typ_jwt_raw,
    ]
    .iter()
    .any(|v| v.is_some());
    if !any_set {
        return Ok(None);
    }
    let issuer = issuer
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CliError::refused("OIDC configuration requires PGARBOR_OIDC_ISSUER"))?;
    let audience = audience
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CliError::refused("OIDC configuration requires PGARBOR_OIDC_AUDIENCE"))?;
    let sources = usize::from(sec_file.is_some())
        + usize::from(sec_env.is_some())
        + usize::from(sec_lit.is_some())
        + usize::from(jwks_file.is_some())
        + usize::from(pubkey_file.is_some());
    if sources != 1 {
        return Err(CliError::refused(
            "OIDC configuration requires exactly one of PGARBOR_OIDC_HS256_SECRET_FILE, PGARBOR_OIDC_HS256_SECRET_ENV, PGARBOR_OIDC_HS256_SECRET, PGARBOR_OIDC_JWKS_FILE, or PGARBOR_OIDC_PUBLIC_KEY_FILE",
        ));
    }
    let mut config = OidcConfig::new(issuer, audience);
    if let Some(raw) = leeway_raw {
        let n: i64 = raw.trim().parse().ok().filter(|v| (0..=MAX_LEEWAY_SECS).contains(v))
            .ok_or_else(|| CliError::refused(format!("invalid PGARBOR_OIDC_LEEWAY_SECS: expected integer 0..={MAX_LEEWAY_SECS}")))?;
        config = config.with_leeway_secs(n);
    }
    if let Some(raw) = roles_raw {
        let roles: Vec<String> = raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if roles.is_empty() {
            return Err(CliError::refused("PGARBOR_OIDC_ALLOWED_ROLES must contain at least one role"));
        }
        config = config.with_allowed_roles(roles);
    }
    if let Some(raw) = email_ver_raw {
        config = config.with_require_email_verified(parse_strict_bool("PGARBOR_OIDC_REQUIRE_EMAIL_VERIFIED", &raw)?);
    }
    if let Some(raw) = typ_jwt_raw {
        config = config.with_require_typ_jwt(parse_strict_bool("PGARBOR_OIDC_REQUIRE_TYP_JWT", &raw)?);
    }
    let verifier: Arc<dyn SignatureVerifier> = if let Some(path) = jwks_file {
        let bytes = read_regular_file_bounded(Path::new(&path), "PGARBOR_OIDC_JWKS_FILE", MAX_CONFIG_FILE_BYTES, false)?;
        Arc::new(AsymmetricVerifier::from_jwks_json(&bytes, kid).map_err(|e| CliError::refused(e.into_inner().message))?)
    } else if let Some(path) = pubkey_file {
        let bytes = read_regular_file_bounded(Path::new(&path), "PGARBOR_OIDC_PUBLIC_KEY_FILE", MAX_SECRET_FILE_BYTES, false)?;
        Arc::new(AsymmetricVerifier::from_pem(&bytes, kid).map_err(|e| CliError::refused(e.into_inner().message))?)
    } else {
        let secret = if let Some(path) = sec_file {
            read_regular_file_bounded(Path::new(&path), "PGARBOR_OIDC_HS256_SECRET_FILE", MAX_SECRET_FILE_BYTES, true)?
        } else if let Some(var_name) = sec_env {
            let name = var_name.trim();
            if name.is_empty() || name == "PGARBOR_OIDC_HS256_SECRET_ENV" {
                return Err(CliError::refused("invalid PGARBOR_OIDC_HS256_SECRET_ENV variable name"));
            }
            get(name)?.ok_or_else(|| CliError::refused(format!("PGARBOR_OIDC_HS256_SECRET_ENV target \"{name}\" is unset or empty")))?.into_bytes()
        } else {
            sec_lit.unwrap_or_default().into_bytes()
        };
        if secret.len() < 32 {
            return Err(CliError::refused("OIDC HS256 secret must be at least 32 bytes"));
        }
        let mut v = Hs256Verifier::new(secret).map_err(|e| CliError::refused(e.into_inner().message))?;
        if let Some(k) = kid {
            v = v.try_with_kid(k).map_err(|e| CliError::refused(e.into_inner().message))?;
        }
        Arc::new(v)
    };
    OidcAuth::new(config, verifier).map(Some).map_err(|e| CliError::refused(e.into_inner().message))
}

pub(crate) fn parse_oidc_env() -> CliResult<Option<pgarbor_wire::auth::oidc::OidcAuth>> {
    parse_oidc_from(read_optional_env_utf8)
}

fn parse_mask_rule(raw: &str) -> CliResult<pgarbor::MaskRule> {
    use pgarbor::MaskRule;
    match raw.trim().to_ascii_lowercase().as_str() {
        "keep" => Ok(MaskRule::Keep),
        "redact" => Ok(MaskRule::Redact),
        "nullify" => Ok(MaskRule::Nullify),
        "email" => Ok(MaskRule::Email),
        "phone" => Ok(MaskRule::Phone),
        "last4" => Ok(MaskRule::Last4),
        "sha256_hash" => Ok(MaskRule::Sha256Hash),
        "salted_email" => Ok(MaskRule::SaltedEmail),
        "salted_phone" => Ok(MaskRule::SaltedPhone),
        "salted_hash" => Ok(MaskRule::SaltedHash),
        "fake_name" => Ok(MaskRule::FakeName),
        other => Err(CliError::refused(format!(
            "unknown masking rule \"{other}\": expected one of keep, redact, nullify, email, phone, last4, sha256_hash, salted_email, salted_phone, salted_hash, fake_name"
        ))),
    }
}

fn parse_mask_string_array(item: &toml_edit::Item, key: &str, idx: usize) -> CliResult<Vec<String>> {
    let arr = item
        .as_array()
        .ok_or_else(|| CliError::refused(format!("masking rule #{idx} key '{key}' must be an array of strings")))?;
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v
            .as_str()
            .ok_or_else(|| CliError::refused(format!("masking rule #{idx} key '{key}' must contain only strings")))?;
        if s.trim().is_empty() {
            return Err(CliError::refused(format!("masking rule #{idx} key '{key}' must not contain blank entries")));
        }
        if s != s.trim() {
            return Err(CliError::refused(format!("masking rule #{idx} key '{key}' entries must not have leading or trailing whitespace")));
        }
        if s.chars().any(pgarbor_wire::auth::oidc::is_forbidden_kid_char) {
            return Err(CliError::refused(format!("masking rule #{idx} key '{key}' entries must not contain control or invisible formatting characters")));
        }
        out.push(s.to_string());
    }
    Ok(out)
}

pub(super) fn parse_masking_config_toml(text: &str) -> CliResult<pgarbor_wire::config::ServerMasking> {
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| CliError::refused(format!("invalid masking config TOML: {e}")))?;
    for (k, _) in doc.as_table().iter() {
        if !matches!(k, "salt" | "rules") {
            return Err(CliError::refused(format!("unknown masking config top-level key '{k}'")));
        }
    }
    let mut salt = match doc.get("salt") {
        Some(item) => {
            let s = item
                .as_str()
                .ok_or_else(|| CliError::refused("masking config key 'salt' must be a string"))?;
            s.as_bytes().to_vec()
        }
        None => Vec::new(),
    };
    let res = (|| -> CliResult<pgarbor::MaskRegistry> {
        let mut registry = pgarbor::MaskRegistry::new();
        let mut seen_targets = std::collections::HashSet::new();
        let mut needs_salt = false;
        if let Some(rules_item) = doc.get("rules") {
            let rules = rules_item
                .as_array_of_tables()
                .ok_or_else(|| CliError::refused("masking config key 'rules' must be an array of tables ([[rules]])"))?;
            for (i, tbl) in rules.iter().enumerate() {
                let idx = i + 1;
                for (k, _) in tbl.iter() {
                    if !matches!(k, "schema" | "table" | "column" | "rule" | "exempt_roles" | "exempt_branches") {
                        return Err(CliError::refused(format!("unknown masking rule #{idx} key '{k}'")));
                    }
                }
                let validate_ident = |key: &str, s: &str| -> CliResult<String> {
                    if s.trim().is_empty() {
                        return Err(CliError::refused(format!("masking rule #{idx} key '{key}' must not be empty")));
                    }
                    if s != s.trim() {
                        return Err(CliError::refused(format!("masking rule #{idx} key '{key}' must not have leading or trailing whitespace")));
                    }
                    if s.chars().any(pgarbor_wire::auth::oidc::is_forbidden_kid_char) {
                        return Err(CliError::refused(format!("masking rule #{idx} key '{key}' must not contain control or invisible formatting characters")));
                    }
                    Ok(s.to_string())
                };
                let req_nonempty = |key: &str| -> CliResult<String> {
                    let s = tbl
                        .get(key)
                        .and_then(toml_edit::Item::as_str)
                        .ok_or_else(|| CliError::refused(format!("masking rule #{idx} requires string key '{key}'")))?;
                    if s.trim().is_empty() {
                        return Err(CliError::refused(format!("masking rule #{idx} key '{key}' must not be empty")));
                    }
                    Ok(s.to_string())
                };
                let schema = match tbl.get("schema") {
                    Some(item) => {
                        let s = item
                            .as_str()
                            .ok_or_else(|| CliError::refused(format!("masking rule #{idx} key 'schema' must be a string")))?;
                        validate_ident("schema", s)?
                    }
                    None => "public".to_string(),
                };
                let table = validate_ident("table", &req_nonempty("table")?)?;
                let column = validate_ident("column", &req_nonempty("column")?)?;
                if !seen_targets.insert((schema.clone(), table.clone(), column.clone())) {
                    return Err(CliError::refused(format!(
                        "duplicate masking rule #{idx} for '{schema}.{table}.{column}'"
                    )));
                }
                let rule_str = req_nonempty("rule")?;
                let rule = parse_mask_rule(&rule_str)?;
                needs_salt |= rule.is_keyed();
                let mut policy = pgarbor::MaskPolicy::new(schema, table, column, rule);
                if let Some(item) = tbl.get("exempt_roles") {
                    policy = policy.with_exempt_roles(parse_mask_string_array(item, "exempt_roles", idx)?);
                }
                if let Some(item) = tbl.get("exempt_branches") {
                    policy = policy.with_exempt_branches(parse_mask_string_array(item, "exempt_branches", idx)?);
                }
                registry.register(policy);
            }
        }
        let salt_blank = std::str::from_utf8(&salt).is_ok_and(|s| s.trim().is_empty());
        if needs_salt && salt_blank {
            return Err(CliError::refused("masking config requires a non-empty, non-whitespace 'salt' when any keyed rule is configured"));
        }
        Ok(registry)
    })();
    let registry = match res {
        Ok(r) => r,
        Err(e) => {
            crate::open::zeroize_bytes(&mut salt);
            return Err(e);
        }
    };
    Ok(pgarbor_wire::config::ServerMasking {
        registry: Arc::new(registry),
        salt,
    })
}

pub(super) fn load_masking_config_from(
    cli_path: Option<&Path>,
    lookup: impl Fn(&str) -> CliResult<Option<String>>,
) -> CliResult<Option<pgarbor_wire::config::ServerMasking>> {
    let owned_env;
    let (path, label) = if let Some(p) = cli_path {
        (p, "--masking-config")
    } else if let Some(raw) = lookup("PGARBOR_MASKING_CONFIG")?.filter(|s| !s.is_empty()) {
        owned_env = PathBuf::from(raw);
        (owned_env.as_path(), "PGARBOR_MASKING_CONFIG")
    } else {
        return Ok(None);
    };
    let bytes = read_regular_file_bounded(path, label, MAX_CONFIG_FILE_BYTES, false)?;
    let text = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => {
            let mut raw = e.into_bytes();
            crate::open::zeroize_bytes(&mut raw);
            return Err(CliError::refused(format!("{label} must be valid UTF-8")));
        }
    };
    let parsed = parse_masking_config_toml(&text);
    let mut text_bytes = text.into_bytes();
    crate::open::zeroize_bytes(&mut text_bytes);
    parsed.map(Some)
}

pub(crate) fn load_masking_config(
    cli_path: Option<&Path>,
) -> CliResult<Option<pgarbor_wire::config::ServerMasking>> {
    load_masking_config_from(cli_path, read_optional_env_utf8)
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
    let read_setting = db.server_setting_reader();
    db.on_config_reload(move || {
        super::reload_authentication_timeout_with(&read_setting, &handle);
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
