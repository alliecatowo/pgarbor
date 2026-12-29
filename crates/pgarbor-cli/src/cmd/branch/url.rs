//! `pgarbor branch url NAME`: print the stable connection URL for a branch's listener.
//!
//! Resolution order:
//! 1. Live `pgarbor serve` discovery file (`<db>.serve.json`), matched by branch id then name.
//! 2. Stable recorded port in directory metadata (`Mbranch_ports`).
//! Never silently falls back to another branch's port.
use std::path::Path;

use pgarbor_common::BranchId;
use serde::Serialize;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, serve_registry};

#[derive(Debug, Clone, Serialize)]
pub struct BranchUrlReport {
    pub branch: String,
    pub branch_id: String,
    pub host: String,
    pub port: u16,
    pub url: String,
    pub live: bool,
}

pub(crate) fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn format_url(user: &str, host: &str, port: u16, database: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    format!(
        "postgres://{}@{host}:{port}/{}?sslmode=disable",
        encode_component(user),
        encode_component(database)
    )
}

/// Format a wire-routed URL targeting `database@branch` (matching `startup_flow.rs` rsplit on `@`).
pub fn format_routed_url(user: &str, host: &str, port: u16, database: &str, branch: &str) -> String {
    format_url(user, host, port, &format!("{database}@{branch}"))
}

fn normalize_client_host(host: &str) -> String {
    if host == "0.0.0.0" {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    }
}

fn resolve_from_serve_info(
    info: &crate::reports::ServeInfo,
    branch_name: &str,
    user: &str,
    database: &str,
) -> Option<BranchUrlReport> {
    if let Some(listener) = info.listeners.iter().find(|l| l.branch == branch_name) {
        let host = normalize_client_host(&listener.host);
        let url = format_url(user, &host, listener.port, database);
        return Some(BranchUrlReport {
            branch: listener.branch.clone(),
            branch_id: listener.branch_id.clone().unwrap_or_default(),
            host,
            port: listener.port,
            url,
            live: true,
        });
    }
    if info.branch_routing {
        if let Some(listener) = info.listeners.first() {
            let host = normalize_client_host(&listener.host);
            let url = format_routed_url(user, &host, listener.port, database, branch_name);
            return Some(BranchUrlReport {
                branch: branch_name.to_string(),
                branch_id: String::new(),
                host,
                port: listener.port,
                url,
                live: true,
            });
        }
    }
    None
}

pub fn run(
    ctx: &mut Ctx,
    name: &str,
    db_flag: &DbFlag,
    user: &str,
    database: &str,
    default_host: &str,
) -> CliResult<Exit> {
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let report = resolve_branch_url(&path, name, user, database, default_host)?;
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&report.url);
    }
    Ok(Exit::OK)
}

pub fn resolve_branch_url(
    db_path: &Path,
    branch_name: &str,
    user: &str,
    database: &str,
    default_host: &str,
) -> CliResult<BranchUrlReport> {
    if let Some(info) = serve_registry::read_info(db_path)? {
        if let Some(report) = resolve_from_serve_info(&info, branch_name, user, database) {
            return Ok(report);
        }
    }

    let db = open::open_database(db_path, &open::OpenSpec::read_only())?;
    let branches = db.list_branches(false)?;
    let info = branches
        .iter()
        .find(|b| b.name == branch_name)
        .ok_or_else(|| CliError::from(pgarbor_branches::error::branch_not_found(branch_name)))?;
    let id = BranchId::parse(&info.id)
        .ok_or_else(|| CliError::internal(format!("branch \"{branch_name}\" has a malformed id")))?;
    let recorded_port = db.engine().branches().branch_port(&id)?;
    let _ = db.close();

    let port = recorded_port.ok_or_else(|| {
        CliError::not_found(format!("branch \"{branch_name}\" has no listener port"))
            .with_hint("start `pgarbor serve` with -c pgarbor.branch_ports=5433-5532, or serve this branch explicitly")
    })?;
    let url = format_url(user, default_host, port, database);
    Ok(BranchUrlReport {
        branch: branch_name.to_string(),
        branch_id: id.to_hyphenated(),
        host: default_host.to_string(),
        port,
        url,
        live: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{format_routed_url, format_url, resolve_from_serve_info};
    use crate::reports::{ListenerInfo, ServeInfo};

    fn sample_serve_info(branch_routing: bool, auto_branch: bool) -> ServeInfo {
        ServeInfo {
            format: crate::serve_registry::INFO_FORMAT.to_string(),
            pid: std::process::id(),
            db_path: "dev.pga".to_string(),
            db_uuid: "uuid".to_string(),
            started_unix_ms: 0,
            listeners: vec![ListenerInfo {
                branch: "main".to_string(),
                branch_id: Some("id-main".to_string()),
                host: "0.0.0.0".to_string(),
                port: 5432,
                socket_dir: None,
                on_demand: false,
            }],
            control: None,
            branch_routing,
            auto_branch,
        }
    }

    #[test]
    fn formats_ipv4_and_ipv6_urls() {
        assert_eq!(
            format_url("postgres", "127.0.0.1", 5433, "postgres"),
            "postgres://postgres@127.0.0.1:5433/postgres?sslmode=disable"
        );
        assert_eq!(
            format_url("alice", "::1", 5434, "app db"),
            "postgres://alice@[::1]:5434/app%20db?sslmode=disable"
        );
    }

    #[test]
    fn formats_and_resolves_wire_routed_urls() {
        assert_eq!(
            format_routed_url("postgres", "127.0.0.1", 5432, "postgres", "feature/login"),
            "postgres://postgres@127.0.0.1:5432/postgres%40feature%2Flogin?sslmode=disable"
        );
        let routed = resolve_from_serve_info(&sample_serve_info(true, false), "feature/login", "app", "mydb")
            .expect("wire-routed listener");
        assert!(routed.live);
        assert_eq!(routed.host, "127.0.0.1");
        assert_eq!(routed.port, 5432);
        assert_eq!(routed.url, "postgres://app@127.0.0.1:5432/mydb%40feature%2Flogin?sslmode=disable");

        // Dedicated listener takes precedence over wire routing.
        let direct = resolve_from_serve_info(&sample_serve_info(true, true), "main", "postgres", "postgres")
            .expect("direct listener");
        assert_eq!(direct.url, "postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable");
        assert_eq!(direct.branch_id, "id-main");

        // When branch_routing is off, do not route another branch to main's listener.
        assert!(resolve_from_serve_info(&sample_serve_info(false, false), "feature/login", "postgres", "postgres").is_none());
    }
}
