// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Connection logging, audit, peer formatting, and auth-delay helpers extracted from `connection.rs`.
use std::time::Instant;

use pgarbor_common::{PgError, Severity, SqlState};

use crate::shared::Shared;

pub(super) fn audit_auth(
    shared: &Shared,
    event: &str,
    user: &str,
    database: &str,
    branch: &str,
    peer: &crate::transport::PeerInfo,
    detail: &str,
) {
    let Some(audit) = &shared.config.audit_log else { return };
    let client = peer.addr.map_or_else(|| "local".to_owned(), |a| a.to_string());
    let _ = audit.append(crate::audit_log::AuditEvent {
        event: event.to_owned(),
        user: user.to_owned(),
        database: database.to_owned(),
        branch: branch.to_owned(),
        client,
        detail: detail.to_owned(),
    });
}

pub(super) fn fatal_state(state: SqlState, message: impl Into<String>) -> PgError {
    PgError::new(state, message).with_severity(Severity::Fatal)
}

pub(super) fn escape_log_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if crate::auth::oidc::is_forbidden_kid_char(ch) {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn format_masking_branch_error_log(
    conn_id: u64,
    id: pgarbor_common::BranchId,
    error: &PgError,
) -> String {
    format!(
        "pgarbor-wire: connection {conn_id} failed to resolve branch {id} for masking: {}",
        escape_log_controls(&error.to_string())
    )
}

pub(super) fn sanitize_masking_branch_error(
    conn_id: u64,
    id: pgarbor_common::BranchId,
    error: &PgError,
) -> PgError {
    eprintln!("{}", format_masking_branch_error_log(conn_id, id, error));
    fatal_state(SqlState::INTERNAL_ERROR, "cannot resolve branch name for masking")
}

pub(super) fn server_log_connections(shared: &Shared) -> pgarbor::guc_derive::LogConnections {
    shared
        .server_setting("log_connections")
        .and_then(|v| pgarbor::guc_derive::parse_log_connections(&v).ok())
        .unwrap_or_default()
}

pub(super) fn server_log_hostname(shared: &Shared) -> bool {
    shared
        .server_setting("log_hostname")
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .unwrap_or(false)
}

fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
        other @ std::net::IpAddr::V4(_) => other,
    }
}

/// Safe, non-blocking hosts-file lookup for `log_hostname = on` (avoids `unsafe` FFI and DNS hangs).
pub(super) fn lookup_hosts_content(contents: &str, ip: std::net::IpAddr) -> Option<String> {
    let target = canonical_ip(ip);
    for raw in contents.lines() {
        let line = raw.split('#').next().unwrap_or("");
        let mut parts = line.split_whitespace();
        let Some(addr_str) = parts.next() else { continue };
        let Ok(entry_ip) = addr_str.parse::<std::net::IpAddr>() else { continue };
        if canonical_ip(entry_ip) == target
            && let Some(name) = parts.next().filter(|h| !h.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    None
}

fn reverse_dns(ip: std::net::IpAddr) -> Option<String> {
    use std::io::Read as _;
    const MAX_HOSTS_BYTES: u64 = 1024 * 1024;
    #[cfg(unix)]
    let path = "/etc/hosts";
    #[cfg(windows)]
    let path = r"C:\Windows\System32\drivers\etc\hosts";
    #[cfg(not(any(unix, windows)))]
    return None;
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut contents = String::new();
    file.take(MAX_HOSTS_BYTES).read_to_string(&mut contents).ok()?;
    lookup_hosts_content(&contents, ip)
}

pub(super) fn format_peer_host(peer: &crate::transport::PeerInfo, log_hostname: bool) -> String {
    if peer.is_unix {
        "host=[local]".to_owned()
    } else if let Some(sock_addr) = peer.addr {
        let label = if log_hostname {
            reverse_dns(sock_addr.ip())
                .map(|h| escape_log_controls(&h))
                .unwrap_or_else(|| sock_addr.ip().to_string())
        } else {
            sock_addr.ip().to_string()
        };
        format!("host={label} port={}", sock_addr.port())
    } else {
        "host=[local]".to_owned()
    }
}

pub(super) fn log_connection_authorized(
    shared: &Shared,
    session: &pgarbor::Session,
    fallback: pgarbor::guc_derive::LogConnections,
) -> pgarbor::guc_derive::LogConnections {
    let cfg = session
        .setting("log_connections")
        .ok()
        .and_then(|v| pgarbor::guc_derive::parse_log_connections(&v).ok())
        .unwrap_or(fallback);
    if cfg.authorization {
        let u = escape_log_controls(session.user_name());
        let d = escape_log_controls(session.database_name());
        let app = session.setting("application_name").unwrap_or_default();
        if app.is_empty() {
            shared.db.server_log(&format!("LOG:  connection authorized: user={u} database={d}"));
        } else {
            let a = escape_log_controls(&app);
            shared.db.server_log(&format!("LOG:  connection authorized: user={u} database={d} application_name={a}"));
        }
    }
    cfg
}

pub(super) fn log_disconnection(
    session: &pgarbor::Session,
    peer: &crate::transport::PeerInfo,
    conn_start: Instant,
) {
    if session.setting("log_disconnections").ok().as_deref() != Some("on") {
        return;
    }
    let ms = conn_start.elapsed().as_millis();
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1_000) % 60;
    let rem = ms % 1_000;
    let user = escape_log_controls(session.user_name());
    let db = escape_log_controls(session.database_name());
    let log_hostname = session
        .setting("log_hostname")
        .ok()
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .unwrap_or(false);
    let host = format_peer_host(peer, log_hostname);
    session.database().server_log(&format!(
        "LOG:  disconnection: session time: {h}:{m:02}:{s:02}.{rem:03} user={user} database={db} {host}"
    ));
}

pub(crate) fn log_replication_command(shared: &Shared, session: &pgarbor::Session, cmd: &str) {
    let enabled = session
        .setting("log_replication_commands")
        .ok()
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .or_else(|| {
            shared
                .server_setting("log_replication_commands")
                .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        })
        .unwrap_or(false);
    if enabled {
        shared.db.server_log(&format!(
            "LOG:  received replication command: {}",
            escape_log_controls(cmd)
        ));
    }
}

pub(super) fn trace_negotiation(shared: &Shared, phase: &str) {
    let on = shared
        .server_setting("trace_connection_negotiation")
        .and_then(|v| pgarbor::guc_value::parse_bool(&v).ok().flatten())
        .unwrap_or(false);
    if on {
        shared.db.server_log(&format!("LOG:  connection negotiation: {phase}"));
    }
}

pub(super) fn apply_auth_delay(shared: &Shared, guc_name: &str) {
    let Some(secs) = shared
        .server_setting(guc_name)
        .and_then(|v| pgarbor::guc_def::find_def(guc_name).and_then(|d| pgarbor::guc_value::parse_int(d, &v).ok()))
        .filter(|&s| s > 0)
    else {
        return;
    };
    let cap = if guc_name == "pre_auth_delay" { 60 } else { 2147 };
    let until = Instant::now() + std::time::Duration::from_secs((secs as u64).min(cap));
    while !shared.is_stopping() {
        let Some(rem) = until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
            break;
        };
        std::thread::sleep(rem.min(std::time::Duration::from_millis(50)));
    }
}
