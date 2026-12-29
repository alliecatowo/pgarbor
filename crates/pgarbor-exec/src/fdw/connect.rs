//! From a connection string or a foreign server to a connection, and what a role that is not a
//! superuser must show for it (`dblink_connstr_check`, `dblink_security_check`).
use std::time::Duration;

use pgarbor_catalog::acl::{self, RoleGraph};
use pgarbor_catalog::acl::AclObject;
use pgarbor_catalog::model::acl_mode;
use pgarbor_common::{PgError, Result, SqlState};

use super::pq::{Conn, Target};
use crate::context::ExecContext;

fn superuser(cx: &ExecContext) -> Result<bool> {
    let env = &cx.se.env;
    Ok(RoleGraph::build(env.snapshot(), env.database())?.is_superuser(env.current_user()))
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Explicit allowlist of libpq connection options forwarded to `conninfo_options`
/// (matching `postgres_fdw.rs` `SERVER_LIBPQ_OPTIONS` and `MAPPING_LIBPQ_OPTIONS`).
const LIBPQ_CONN_OPTIONS: &[&str] = &[
    "service", "passfile", "channel_binding", "connect_timeout", "dbname", "host", "hostaddr", "port",
    "options", "application_name", "keepalives", "keepalives_idle", "keepalives_interval", "keepalives_count",
    "tcp_user_timeout", "sslmode", "sslnegotiation", "sslcompression", "sslcert", "sslkey", "sslcertmode",
    "sslrootcert", "sslcrl", "sslcrldir", "sslsni", "requirepeer", "require_auth", "min_protocol_version",
    "max_protocol_version", "ssl_min_protocol_version", "ssl_max_protocol_version", "gssencmode", "krbsrvname",
    "gsslib", "gssdelegation", "target_session_attrs", "load_balance_hosts",
    "user", "password", "sslpassword",
];

fn parse_bool_option(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "t" | "y" | "yes" => Some(true),
        "false" | "off" | "0" | "f" | "n" | "no" => Some(false),
        _ => None,
    }
}

fn format_libpq_conninfo<'a>(options: impl Iterator<Item = &'a (String, String)>) -> String {
    options
        .filter(|(k, _)| LIBPQ_CONN_OPTIONS.contains(&k.as_str()))
        .map(|(k, v)| format!("{k}={}", quoted(v)))
        .collect::<Vec<_>>()
        .join(" ")
}

struct ServerConnInfo {
    conninfo: String,
    password_required: bool,
}

/// The connection string of the foreign server `name`, `None` if there is no such server (PG
/// `get_connect_string`).
fn server_string(cx: &ExecContext, name: &str) -> Result<Option<ServerConnInfo>> {
    let env = &cx.se.env;
    let snap = env.snapshot();
    let Some(server) = snap.foreign_server_by_name(name) else { return Ok(None) };
    let user = env.current_user();
    let mapping = snap.user_mapping(user, server.oid).or_else(|| snap.user_mapping(0, server.oid)).ok_or_else(|| {
        PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("user mapping not found for user \"{}\", server \"{}\"", snap.mapping_user_name(user), server.name),
        )
    })?;
    let graph = RoleGraph::build(snap, env.database())?;
    let rights = acl::effective_acl(AclObject::ForeignServer, server.owner, server.acl.as_ref())?;
    if !acl::has_privilege(&graph, user, server.owner, &rights, acl_mode::USAGE)? {
        return Err(pgarbor_catalog::errors::permission_denied_for("foreign server", &server.name));
    }
    let wrapper = snap.foreign_wrapper(server.wrapper).map(|w| w.options.clone()).unwrap_or_default();
    let password_required = mapping
        .options
        .iter()
        .rfind(|(k, _)| k == "password_required")
        .and_then(|(_, v)| parse_bool_option(v))
        .unwrap_or(true);
    let conninfo = format_libpq_conninfo(wrapper.iter().chain(&server.options).chain(&mapping.options));
    Ok(Some(ServerConnInfo { conninfo, password_required }))
}

fn unable(detail: String) -> PgError {
    PgError::new(SqlState(*b"08001"), "could not establish connection").with_detail(detail)
}

/// Connect to what `text` names: a foreign server of this database, or a connection string.
pub(super) fn open(cx: &ExecContext, text: &str) -> Result<Conn> {
    let (conninfo, password_required) = match server_string(cx, text)? {
        Some(info) => (info.conninfo, info.password_required),
        None => (text.to_string(), true),
    };
    let superuser = superuser(cx)?;
    let options = pgarbor_catalog::ddl::subscription::conninfo_options(&conninfo).map_err(|e| {
        let msg = e
            .message
            .strip_prefix("invalid connection string syntax: ")
            .unwrap_or(&e.message)
            .trim_end();
        unable(msg.to_string())
    })?;
    let get = |name: &str| options.iter().rfind(|(k, _)| k == name).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    // `libpqsrv_check_proxy_conninfo` holds for a superuser too.
    pgarbor_catalog::ddl::subscription::check_proxy_options(&conninfo)?;
    let require_password = !superuser && password_required;
    if require_password && get("password").is_none() {
        return Err(PgError::new(SqlState(*b"2F003"), "password or GSSAPI delegated credentials required").with_detail(
            "Non-superusers must provide a password in the connection string or send delegated GSSAPI credentials.",
        ));
    }
    check_supported_options(&get)?;
    // Without a host or a port the server is this one, as libpq's compiled-in defaults make it for
    // PostgreSQL's own.
    let session = cx.txn.parallel_reader().map(|t| std::sync::Arc::clone(t.session()));
    let own_host = session.as_ref().and_then(|s| s.server_addr.clone());
    let own_port = session.as_ref().and_then(|s| s.server_port).and_then(|p| u16::try_from(p).ok());
    let port = match get("port") {
        Some(p) => {
            let trimmed = p.trim();
            match trimmed.parse::<i64>() {
                Err(_) => return Err(unable(format!("invalid integer value \"{p}\" for connection option \"port\""))),
                Ok(n) if (1..=65535).contains(&n) => n as u16,
                Ok(_) => return Err(unable(format!("invalid port number: \"{p}\""))),
            }
        }
        None => own_port.unwrap_or(5432),
    };
    let current = cx.se.env.current_user();
    let user = match get("user") {
        Some(u) => u.to_string(),
        None => cx.se.env.snapshot().mapping_user_name(current),
    };
    let sslmode = get("sslmode").unwrap_or("prefer");
    if !["disable", "allow", "prefer", "require", "verify-ca", "verify-full"].contains(&sslmode) {
        return Err(unable(format!("invalid sslmode value: \"{sslmode}\"")));
    }
    let timeout = match get("connect_timeout") {
        Some(t) => Some(t.trim().parse::<i64>().map_err(|_| {
            unable(format!("invalid integer value \"{t}\" for connection option \"connect_timeout\""))
        })?),
        None => None,
    };
    let target = Target {
        host: get("host").map(str::to_string).or(own_host).unwrap_or_else(|| "127.0.0.1".into()),
        port,
        dbname: get("dbname").map_or_else(|| user.clone(), str::to_string),
        user,
        password: get("password").unwrap_or_default().to_string(),
        sslmode: sslmode.to_string(),
        connect_timeout: timeout.filter(|t| *t > 0).map(|t| Duration::from_secs(t.unsigned_abs().max(2))),
        startup: ["application_name", "options"].into_iter().filter_map(|k| get(k).map(|v| (k.into(), v.into()))).collect(),
    };
    let conn = Conn::connect(&target, &|| cx.check_interrupts())?.map_err(|why| unable(why.trim_end().to_string()))?;
    if require_password && !conn.used_password {
        return Err(PgError::new(SqlState(*b"2F003"), "password or GSSAPI delegated credentials required")
            .with_detail("Non-superusers may only connect using credentials they provide, eg: password in connection string or delegated GSSAPI credentials")
            .with_hint("Ensure provided credentials match target server's authentication method."));
    }
    Ok(conn)
}

/// Reject libpq connection options not yet implemented by the built-in wire client (`0A000`).
pub(crate) fn check_supported_options<'a>(get: &dyn Fn(&str) -> Option<&'a str>) -> Result<()> {
    if let Some(unknown) = ["service", "passfile", "hostaddr"].into_iter().find(|k| get(k).is_some()) {
        return Err(PgError::unimplemented(super::LEASE, format!("the connection option \"{unknown}\"")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_libpq_conninfo_filters_non_libpq_options() {
        let wrapper = vec![
            ("host".into(), "wrapper-host".into()),
            ("fetch_size".into(), "1000".into()),
        ];
        let server = vec![
            ("host".into(), "server-host".into()),
            ("port".into(), "5433".into()),
            ("updatable".into(), "false".into()),
            ("use_remote_estimate".into(), "true".into()),
            ("use_scram_passthrough".into(), "true".into()),
        ];
        let mapping = vec![
            ("user".into(), "alice".into()),
            ("password_required".into(), "false".into()),
        ];
        let s = format_libpq_conninfo(wrapper.iter().chain(&server).chain(&mapping));
        assert_eq!(s, "host='wrapper-host' host='server-host' port='5433' user='alice'");
        let opts = pgarbor_catalog::ddl::subscription::conninfo_options(&s).unwrap();
        let last_host = opts.iter().rfind(|(k, _)| k == "host").map(|(_, v)| v.as_str());
        assert_eq!(last_host, Some("server-host"));
    }

    #[test]
    fn parse_bool_option_matches_pg() {
        for truthy in ["true", "TRUE", "on", "1", "t", "y", "yes"] {
            assert_eq!(parse_bool_option(truthy), Some(true));
        }
        for falsy in ["false", "FALSE", "off", "0", "f", "n", "no"] {
            assert_eq!(parse_bool_option(falsy), Some(false));
        }
        assert_eq!(parse_bool_option("maybe"), None);
    }
}
