//! `pgarbor open [CLIENT]`: print a connection URL or launch a SQL client / dashboard for a branch.
use std::path::Path;
use std::process::Command;

use serde::Serialize;

use crate::cli::{OpenArgs, OpenClient};
use crate::cmd::branch::url::{encode_component, resolve_branch_url, BranchUrlReport};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, serve_registry};

/// Resolved URI / command for an `open` target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenTarget {
    pub client: &'static str,
    pub branch: String,
    pub url: Option<String>,
    pub uri: String,
    pub command: Option<Vec<String>>,
}

pub fn client_name(client: OpenClient) -> &'static str {
    match client {
        OpenClient::Url => "url",
        OpenClient::Psql => "psql",
        OpenClient::Tableplus => "tableplus",
        OpenClient::Dbeaver => "dbeaver",
        OpenClient::Datagrip => "datagrip",
        OpenClient::Pgadmin => "pgadmin",
        OpenClient::Dashboard => "dashboard",
    }
}

fn format_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Extract the raw database field (including `@branch` if wire-routed) from a resolved URL.
fn database_part_from_url(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    let after_scheme = without_query.split_once("://").map(|(_, rest)| rest).unwrap_or(without_query);
    after_scheme.split_once('/').map(|(_, db)| db.to_string()).unwrap_or_else(|| "postgres".to_string())
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Build the URI or command for `client` without performing I/O or spawning a process.
pub fn build_open_target(
    client: OpenClient,
    report: &BranchUrlReport,
    user: &str,
    db_path: &Path,
) -> OpenTarget {
    if client == OpenClient::Dashboard {
        return build_dashboard_target(db_path, Some(&report.branch));
    }
    let name = client_name(client);
    let host = format_host(&report.host);
    let db_encoded = database_part_from_url(&report.url);
    let db_raw = percent_decode(&db_encoded);
    let conn_name = format!("pgarbor-{}", report.branch);
    let enc_user = encode_component(user);
    let enc_host = encode_component(&report.host);
    let enc_db = encode_component(&db_raw);
    let enc_name = encode_component(&conn_name);
    let (uri, command) = match client {
        OpenClient::Url => (report.url.clone(), None),
        OpenClient::Psql => (
            report.url.clone(),
            Some(vec!["psql".to_string(), report.url.clone()]),
        ),
        OpenClient::Tableplus => (
            format!(
                "tableplus://connection?environment=local&name={enc_name}&username={enc_user}&host={enc_host}&port={}&database={enc_db}&sslMode=disable",
                report.port
            ),
            None,
        ),
        OpenClient::Dbeaver => (
            format!(
                "dbeaver://connect?driver=postgresql&host={enc_host}&port={}&database={enc_db}&user={enc_user}",
                report.port
            ),
            None,
        ),
        OpenClient::Datagrip => {
            let jdbc = format!(
                "jdbc:postgresql://{host}:{}/{db_encoded}?user={enc_user}&sslmode=disable",
                report.port
            );
            (format!("datagrip://connect?url={}", encode_component(&jdbc)), None)
        }
        OpenClient::Pgadmin => (
            format!(
                "pgadmin4://connect?host={enc_host}&port={}&database={enc_db}&user={enc_user}&sslmode=disable",
                report.port
            ),
            None,
        ),
        OpenClient::Dashboard => unreachable!("handled above"),
    };
    OpenTarget {
        client: name,
        branch: report.branch.clone(),
        url: Some(report.url.clone()),
        uri,
        command,
    }
}

/// Build the local dashboard command target for `db_path`.
pub fn build_dashboard_target(db_path: &Path, branch: Option<&str>) -> OpenTarget {
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir_text = dir.display().to_string();
    OpenTarget {
        client: "dashboard",
        branch: branch.unwrap_or("default").to_string(),
        url: None,
        uri: format!("pgarbor dashboard start --dir {dir_text}"),
        command: Some(vec![
            "pgarbor".to_string(),
            "dashboard".to_string(),
            "start".to_string(),
            "--dir".to_string(),
            dir_text,
        ]),
    }
}

fn display_target(target: &OpenTarget) -> String {
    match (&target.command, target.client) {
        (Some(parts), "psql") => {
            if let Some(url) = parts.get(1) {
                format!("psql '{url}'")
            } else {
                parts.join(" ")
            }
        }
        (Some(parts), _) => parts.join(" "),
        (None, _) => target.uri.clone(),
    }
}

fn resolve_branch_name(db_path: &Path, explicit: Option<&str>) -> CliResult<String> {
    if let Some(name) = explicit {
        return Ok(name.to_string());
    }
    if let Some(info) = serve_registry::read_info(db_path)? {
        if let Some(first) = info.listeners.first() {
            return Ok(first.branch.clone());
        }
    }
    let db = open::open_database(db_path, &open::OpenSpec::read_only())?;
    let default = db
        .list_branches(false)?
        .into_iter()
        .find(|b| b.is_default)
        .map(|b| b.name);
    let _ = db.close();
    default.ok_or_else(|| CliError::usage("database has no default branch: pass --branch"))
}

fn os_opener_for_target(os: &str, uri: &str) -> (&'static str, Vec<String>) {
    match os {
        "macos" => ("open", vec![uri.to_string()]),
        // Use rundll32 instead of `cmd /C start` so `&`, `|`, `^`, and `%` in URIs are never
        // interpreted by cmd.exe.
        "windows" => ("rundll32", vec!["url.dll,FileProtocolHandler".to_string(), uri.to_string()]),
        _ => ("xdg-open", vec![uri.to_string()]),
    }
}

fn open_uri_with_os(uri: &str) -> CliResult<Exit> {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unix"
    };
    let (program, args) = os_opener_for_target(os, uri);
    let mut cmd = Command::new(program);
    cmd.args(&args);
    let status = cmd.status().map_err(|e| {
        CliError::io("could not launch client URI", &e)
            .with_hint("pass --print to see the URI without launching a GUI")
    })?;
    if status.success() {
        Ok(Exit::OK)
    } else {
        Err(CliError::failure(format!("URI opener exited with {status}"))
            .with_hint("pass --print to see the URI without launching a GUI"))
    }
}

pub fn run(ctx: &mut Ctx, args: &OpenArgs) -> CliResult<Exit> {
    let db_path = paths::resolve_db(None, args.db.db.as_deref())?;
    let target = if args.client == OpenClient::Dashboard {
        build_dashboard_target(&db_path, args.branch.as_deref())
    } else {
        let branch = resolve_branch_name(&db_path, args.branch.as_deref())?;
        let report = resolve_branch_url(&db_path, &branch, &args.user, &args.database, &args.host)?;
        build_open_target(args.client, &report, &args.user, &db_path)
    };

    let printed = args.print || args.client == OpenClient::Url;
    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "client": target.client,
            "branch": target.branch,
            "url": target.url,
            "uri": target.uri,
            "command": target.command,
            "printed": printed,
        }))?;
        return Ok(Exit::OK);
    }

    if printed {
        ctx.out_line(&display_target(&target));
        return Ok(Exit::OK);
    }

    match args.client {
        OpenClient::Url => unreachable!("handled by printed"),
        OpenClient::Psql => {
            let url = target.url.as_deref().unwrap_or(target.uri.as_str());
            let status = Command::new("psql").arg(url).status().map_err(|e| {
                CliError::io("could not run psql", &e)
                    .with_hint("install psql or pass --print to display the command")
            })?;
            Ok(Exit(status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)))
        }
        OpenClient::Dashboard => {
            let dir = db_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf);
            crate::cmd::dashboard::run(ctx, &crate::cli::DashboardCommand::Start { dir, port: 0 })
        }
        OpenClient::Tableplus | OpenClient::Dbeaver | OpenClient::Datagrip | OpenClient::Pgadmin => {
            open_uri_with_os(&target.uri)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report(url: &str, host: &str, branch: &str) -> BranchUrlReport {
        BranchUrlReport {
            branch: branch.to_string(),
            branch_id: "id-1".to_string(),
            host: host.to_string(),
            port: 5433,
            url: url.to_string(),
            live: true,
        }
    }

    #[test]
    fn builds_uris_for_every_supported_client() {
        let report = sample_report(
            "postgres://alice@127.0.0.1:5433/app%40feature%2Flogin?sslmode=disable",
            "127.0.0.1",
            "feature/login",
        );
        let db = Path::new("/tmp/dev.pga");

        let url = build_open_target(OpenClient::Url, &report, "alice", db);
        assert_eq!(url.client, "url");
        assert_eq!(url.uri, report.url);
        assert!(url.command.is_none());

        let psql = build_open_target(OpenClient::Psql, &report, "alice", db);
        assert_eq!(psql.client, "psql");
        assert_eq!(psql.command, Some(vec!["psql".to_string(), report.url.clone()]));
        assert_eq!(display_target(&psql), format!("psql '{}'", report.url));

        let tableplus = build_open_target(OpenClient::Tableplus, &report, "alice", db);
        assert_eq!(tableplus.client, "tableplus");
        assert!(tableplus.uri.starts_with("tableplus://connection?"), "{}", tableplus.uri);
        assert!(tableplus.uri.contains("username=alice"), "{}", tableplus.uri);
        assert!(tableplus.uri.contains("port=5433"), "{}", tableplus.uri);
        assert!(tableplus.uri.contains("database=app%40feature%2Flogin"), "{}", tableplus.uri);
        assert!(tableplus.uri.contains("name=pgarbor-feature%2Flogin"), "{}", tableplus.uri);

        let dbeaver = build_open_target(OpenClient::Dbeaver, &report, "alice", db);
        assert_eq!(dbeaver.client, "dbeaver");
        assert!(dbeaver.uri.starts_with("dbeaver://connect?driver=postgresql"), "{}", dbeaver.uri);
        assert!(dbeaver.uri.contains("database=app%40feature%2Flogin"), "{}", dbeaver.uri);
        assert!(dbeaver.uri.contains("user=alice"), "{}", dbeaver.uri);

        let datagrip = build_open_target(OpenClient::Datagrip, &report, "alice", db);
        assert_eq!(datagrip.client, "datagrip");
        assert!(datagrip.uri.starts_with("datagrip://connect?url=jdbc%3Apostgresql%3A%2F%2F"), "{}", datagrip.uri);
        assert!(datagrip.uri.contains("127.0.0.1%3A5433"), "{}", datagrip.uri);

        let pgadmin = build_open_target(OpenClient::Pgadmin, &report, "alice", db);
        assert_eq!(pgadmin.client, "pgadmin");
        assert!(pgadmin.uri.starts_with("pgadmin4://connect?"), "{}", pgadmin.uri);
        assert!(pgadmin.uri.contains("host=127.0.0.1&port=5433&database=app%40feature%2Flogin&user=alice"), "{}", pgadmin.uri);

        let dash = build_open_target(OpenClient::Dashboard, &report, "alice", db);
        assert_eq!(dash.client, "dashboard");
        assert_eq!(dash.uri, "pgarbor dashboard start --dir /tmp");
        assert_eq!(display_target(&dash), "pgarbor dashboard start --dir /tmp");
        assert!(dash.url.is_none());
    }

    #[test]
    fn brackets_ipv6_host_in_datagrip_jdbc_uri() {
        let report = sample_report(
            "postgres://postgres@[::1]:5433/postgres?sslmode=disable",
            "::1",
            "main",
        );
        let datagrip = build_open_target(OpenClient::Datagrip, &report, "postgres", Path::new("dev.pga"));
        let decoded = percent_decode(&datagrip.uri);
        assert!(decoded.contains("jdbc:postgresql://[::1]:5433/postgres"), "{decoded}");
        let dash = build_dashboard_target(Path::new("dev.pga"), None);
        assert_eq!(dash.uri, "pgarbor dashboard start --dir .");
    }

    #[test]
    fn windows_opener_avoids_cmd_shell_injection() {
        let malicious = "dbeaver://connect?driver=postgresql&host=127.0.0.1&port=5432&database=app&whoami";
        let (prog, args) = os_opener_for_target("windows", malicious);
        assert_eq!(prog, "rundll32");
        assert_eq!(args, vec!["url.dll,FileProtocolHandler", malicious]);

        let (mac_prog, mac_args) = os_opener_for_target("macos", malicious);
        assert_eq!(mac_prog, "open");
        assert_eq!(mac_args, vec![malicious]);

        let (linux_prog, linux_args) = os_opener_for_target("unix", malicious);
        assert_eq!(linux_prog, "xdg-open");
        assert_eq!(linux_args, vec![malicious]);
    }
}
