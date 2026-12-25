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

/// The connection string of the foreign server `name`, `None` if there is no such server (PG
/// `get_connect_string`).
fn server_string(cx: &ExecContext, name: &str) -> Result<Option<String>> {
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
    let options = wrapper.iter().chain(&server.options).chain(&mapping.options);
    Ok(Some(
        options
            .filter(|(k, _)| k != "use_scram_passthrough")
            .map(|(k, v)| format!("{k}={}", quoted(v)))
            .collect::<Vec<_>>()
            .join(" "),
    ))
}

fn unable(detail: String) -> PgError {
    PgError::new(SqlState(*b"08001"), "could not establish connection").with_detail(detail)
}

/// Connect to what `text` names: a foreign server of this database, or a connection string.
pub(super) fn open(cx: &ExecContext, text: &str) -> Result<Conn> {
    let conninfo = server_string(cx, text)?.unwrap_or_else(|| text.to_string());
    let superuser = superuser(cx)?;
    let options = pgarbor_catalog::ddl::subscription::conninfo_options(&conninfo).map_err(|e| {
        let msg = e
            .message
            .strip_prefix("invalid connection string syntax: ")
            .unwrap_or(&e.message)
            .trim_end();
        unable(msg.to_string())
    })?;
    let get = |name: &str| options.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    // `libpqsrv_check_proxy_conninfo` holds for a superuser too.
    pgarbor_catalog::ddl::subscription::check_proxy_options(&conninfo)?;
    if !superuser {
        if get("password").is_none() {
            return Err(PgError::new(SqlState(*b"2F003"), "password or GSSAPI delegated credentials required").with_detail(
                "Non-superusers must provide a password in the connection string or send delegated GSSAPI credentials.",
            ));
        }
    }
    if let Some(unknown) = ["service", "passfile", "hostaddr"].into_iter().find(|k| get(k).is_some()) {
        return Err(PgError::unimplemented(super::LEASE, format!("the connection option \"{unknown}\"")));
    }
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
    if !superuser && !conn.used_password {
        return Err(PgError::new(SqlState(*b"2F003"), "password or GSSAPI delegated credentials required")
            .with_detail("Non-superusers may only connect using credentials they provide, eg: password in connection string or delegated GSSAPI credentials")
            .with_hint("Ensure provided credentials match target server's authentication method."));
    }
    Ok(conn)
}
