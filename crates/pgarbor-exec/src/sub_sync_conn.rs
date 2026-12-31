//! Publisher connection and remote replication slot helpers for [`super`].

use std::collections::HashSet;
use std::time::Duration;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::ddl::subscription::{check_proxy_options, check_slot_name, conninfo_options};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::text::format::{quote_identifier, quote_literal};

use crate::context::ExecContext;
use crate::fdw::pq::{Conn, Outcome, Report, Target};

pub(super) const VALID_SSLMODES: &[&str] = &["disable", "allow", "prefer", "require", "verify-ca", "verify-full"];

pub(super) fn connect_err(sub_name: &str, detail: &str) -> PgError {
    PgError::new(
        SqlState::CONNECTION_FAILURE,
        format!("subscription \"{sub_name}\" could not connect to the publisher: {detail}"),
    )
}

pub(super) fn remote_pg_err(report: &Report, context: &str) -> PgError {
    let code: Option<[u8; 5]> = report.field(b'C').and_then(|c| c.as_bytes().try_into().ok());
    let sqlstate = SqlState(code.unwrap_or(*b"08006"));
    let msg = report.field(b'M').unwrap_or("remote error");
    let mut err = PgError::new(sqlstate, format!("{context}: {msg}"));
    if let Some(detail) = report.field(b'D') {
        err = err.with_detail(detail);
    }
    if let Some(hint) = report.field(b'H') {
        err = err.with_hint(hint);
    }
    err
}

/// Build one or more [`Target`] entries from a subscription libpq connection string.
pub(super) fn parse_targets(cx: &ExecContext, sub_name: &str, conninfo: &str) -> Result<Vec<Target>> {
    check_proxy_options(conninfo)?;
    let opts = conninfo_options(conninfo)?;
    let get = |k: &str| {
        opts.iter()
            .rfind(|(name, _)| name == k)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };
    crate::fdw::connect::check_supported_options(&get)?;
    let sslmode = get("sslmode").unwrap_or("prefer");
    if !VALID_SSLMODES.contains(&sslmode) {
        return Err(connect_err(sub_name, &format!("invalid sslmode value: \"{sslmode}\"")));
    }
    let connect_timeout = match get("connect_timeout") {
        Some(raw) => {
            let secs = raw.trim().parse::<i64>().map_err(|_| {
                connect_err(
                    sub_name,
                    &format!("invalid integer value \"{raw}\" for connection option \"connect_timeout\""),
                )
            })?;
            (secs > 0).then(|| Duration::from_secs(secs.unsigned_abs().max(2)))
        }
        None => None,
    };
    let session = cx.txn.parallel_reader().map(|t| std::sync::Arc::clone(t.session()));
    let default_host = session
        .as_ref()
        .and_then(|s| s.server_addr.clone())
        .unwrap_or_else(|| "127.0.0.1".into());
    let default_port = session
        .as_ref()
        .and_then(|s| s.server_port)
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(5432);
    let current = cx.se.env.current_user();
    let user = get("user")
        .map(str::to_string)
        .unwrap_or_else(|| cx.se.env.snapshot().mapping_user_name(current));
    let dbname = get("dbname").map_or_else(|| user.clone(), str::to_string);
    let password = get("password").unwrap_or_default().to_string();
    let mut startup = vec![("replication".to_string(), "database".to_string())];
    for key in ["application_name", "options"] {
        if let Some(val) = get(key) {
            startup.push((key.to_string(), val.to_string()));
        }
    }

    let hosts: Vec<&str> = get("host")
        .map(|h| h.split(',').collect())
        .unwrap_or_else(|| vec![default_host.as_str()]);
    let ports: Vec<&str> = get("port")
        .map(|p| p.split(',').collect())
        .unwrap_or_default();
    if hosts.len() > 1 && ports.len() > 1 && hosts.len() != ports.len() {
        return Err(connect_err(
            sub_name,
            &format!("could not match {} port numbers to {} hosts", ports.len(), hosts.len()),
        ));
    }

    let mut targets = Vec::with_capacity(hosts.len().max(ports.len()));
    for i in 0..hosts.len().max(ports.len()).max(1) {
        let host = hosts
            .get(i)
            .or_else(|| hosts.last())
            .copied()
            .filter(|h| !h.is_empty())
            .unwrap_or(default_host.as_str());
        let port = match ports.get(i).or_else(|| ports.last()).copied().filter(|p| !p.is_empty()) {
            Some(raw) => {
                let trimmed = raw.trim();
                match trimmed.parse::<i64>() {
                    Err(_) => {
                        return Err(connect_err(
                            sub_name,
                            &format!("invalid integer value \"{raw}\" for connection option \"port\""),
                        ))
                    }
                    Ok(n) if (1..=65535).contains(&n) => n as u16,
                    Ok(_) => return Err(connect_err(sub_name, &format!("invalid port number: \"{raw}\""))),
                }
            }
            None => default_port,
        };
        targets.push(Target {
            host: host.to_string(),
            port,
            user: user.clone(),
            password: password.clone(),
            dbname: dbname.clone(),
            sslmode: sslmode.to_string(),
            connect_timeout,
            startup: startup.clone(),
        });
    }
    Ok(targets)
}

pub(super) fn connect_publisher(
    cx: &ExecContext,
    sub_name: &str,
    conninfo: &str,
    password_required: bool,
) -> Result<Conn> {
    crate::fdw::require_host()?;
    let targets = parse_targets(cx, sub_name, conninfo)?;
    let env = &cx.se.env;
    let is_super = RoleGraph::build(env.snapshot(), env.database())?.is_superuser(env.current_user());
    let mut last_err = String::from("no host configured");
    for target in &targets {
        match Conn::connect(target, &|| cx.check_interrupts())? {
            Ok(conn) => {
                if !is_super && password_required && !conn.used_password {
                    return Err(PgError::new(SqlState(*b"2F003"), "password is required")
                        .with_detail("Non-superusers must provide a password in the connection string."));
                }
                return Ok(conn);
            }
            Err(why) => last_err = why.trim_end().to_string(),
        }
    }
    Err(connect_err(sub_name, &last_err))
}

pub(super) fn verify_publications(cx: &ExecContext, conn: &mut Conn, publications: &[String]) -> Result<()> {
    if publications.is_empty() {
        return Ok(());
    }
    let mut quoted = Vec::with_capacity(publications.len());
    for p in publications {
        quoted.push(quote_literal(p)?);
    }
    let sql = format!("SELECT pubname FROM pg_publication WHERE pubname IN ({})", quoted.join(", "));
    let rows = match conn.execute(&sql, &|| cx.check_interrupts())? {
        Outcome::Rows { rows, .. } => rows,
        Outcome::Failed(report) => return Err(remote_pg_err(&report, "could not query publications on publisher")),
        Outcome::Command(_) => Vec::new(),
    };
    let found: HashSet<String> = rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect();
    for p in publications {
        if !found.contains(p) {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("publication \"{p}\" does not exist on the publisher"),
            ));
        }
    }
    Ok(())
}

pub(super) fn format_create_slot_cmd(slot_name: &str, two_phase: bool, failover: bool) -> Result<String> {
    check_slot_name(slot_name)?;
    let qslot = quote_identifier(slot_name)?;
    let mut opts = vec!["SNAPSHOT 'nothing'"];
    if two_phase {
        opts.push("TWO_PHASE");
    }
    if failover {
        opts.push("FAILOVER");
    }
    Ok(format!("CREATE_REPLICATION_SLOT {qslot} LOGICAL pgoutput ({})", opts.join(", ")))
}

pub(super) fn format_drop_slot_cmd(slot_name: &str) -> Result<String> {
    check_slot_name(slot_name)?;
    let qslot = quote_identifier(slot_name)?;
    Ok(format!("DROP_REPLICATION_SLOT {qslot} WAIT"))
}

pub(super) fn create_remote_slot(
    cx: &ExecContext,
    conn: &mut Conn,
    slot_name: &str,
    two_phase: bool,
    failover: bool,
) -> Result<()> {
    let cmd = format_create_slot_cmd(slot_name, two_phase, failover)?;
    match conn.execute(&cmd, &|| cx.check_interrupts())? {
        Outcome::Failed(report) => Err(remote_pg_err(
            &report,
            &format!("could not create replication slot \"{slot_name}\" on publisher"),
        )),
        Outcome::Rows { .. } | Outcome::Command(_) => Ok(()),
    }
}

pub(super) fn drop_remote_slot(cx: &ExecContext, conn: &mut Conn, slot_name: &str) -> Result<()> {
    let cmd = format_drop_slot_cmd(slot_name)?;
    match conn.execute(&cmd, &|| cx.check_interrupts())? {
        Outcome::Failed(report) => Err(remote_pg_err(
            &report,
            &format!("could not drop replication slot \"{slot_name}\" on publisher"),
        )),
        Outcome::Rows { .. } | Outcome::Command(_) => Ok(()),
    }
}
