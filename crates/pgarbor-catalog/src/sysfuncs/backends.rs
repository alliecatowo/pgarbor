//! `pg_stat_get_backend_*`: what a session shows about the sessions of its branch, each known by
//! its session number (`ProcNumber`).

use super::CatalogCallCtx;
use crate::acl::RoleGraph;
use crate::session::ActivityRow;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::Datum;

pub(super) const NAMES: &[&str] = &[
    "pg_stat_get_backend_pid",
    "pg_stat_get_backend_dbid",
    "pg_stat_get_backend_userid",
    "pg_stat_get_backend_activity",
    "pg_stat_get_backend_activity_start",
    "pg_stat_get_backend_xact_start",
    "pg_stat_get_backend_start",
    "pg_stat_get_backend_client_addr",
    "pg_stat_get_backend_client_port",
    "pg_stat_get_backend_wait_event_type",
    "pg_stat_get_backend_wait_event",
];

pub(super) const SET_NAMES: &[&str] = &["pg_stat_get_backend_idset"];

/// `pg_read_all_stats`.
const PG_READ_ALL_STATS: Oid = 3375;

pub(super) fn call_set(ctx: &CatalogCallCtx) -> Result<Vec<Datum>> {
    let mut numbers: Vec<i32> = ctx.session.activity()?.iter().map(|a| a.number).collect();
    numbers.sort_unstable();
    Ok(numbers.into_iter().map(Datum::Int4).collect())
}

/// Whether the current user may read the statistics of the session's role.
fn visible(ctx: &CatalogCallCtx, backend: &ActivityRow) -> Result<bool> {
    let snap = ctx.env.snapshot();
    let graph = RoleGraph::build(snap, 5)?;
    let me = ctx.env.current_user();
    let owner = snap.role_by_name(&backend.usename).map_or(backend.usesysid, |r| r.oid);
    Ok(graph.has_privs_of_role(me, owner)? || graph.has_privs_of_role(me, PG_READ_ALL_STATS)?)
}

pub(super) fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let number = match args.first() {
        Some(Datum::Int4(n)) => *n,
        // The functions are strict.
        Some(Datum::Null) => return Ok(Datum::Null),
        _ => return Err(PgError::internal(format!("function {} takes a session number", proc.name))),
    };
    let backend = ctx.session.activity()?.into_iter().find(|a| a.number == number);
    if proc.name == "pg_stat_get_backend_activity" {
        let text = match &backend {
            None => "<backend information not available>",
            Some(b) if !visible(ctx, b)? => "<insufficient privilege>",
            Some(b) if b.query.is_empty() => "<command string not enabled>",
            Some(b) => &b.query,
        };
        return Ok(Datum::text(text));
    }
    let Some(b) = backend else { return Ok(Datum::Null) };
    // These three are not restricted.
    match proc.name {
        "pg_stat_get_backend_pid" => return Ok(Datum::Int4(b.pid)),
        "pg_stat_get_backend_dbid" => return Ok(Datum::Oid(b.datid)),
        "pg_stat_get_backend_userid" => return Ok(Datum::Oid(b.usesysid)),
        _ => {}
    }
    if !visible(ctx, &b)? {
        return Ok(Datum::Null);
    }
    let time = |t: Option<i64>| t.map_or(Datum::Null, Datum::TimestampTz);
    Ok(match proc.name {
        "pg_stat_get_backend_activity_start" => time(b.query_start),
        "pg_stat_get_backend_xact_start" => time(b.xact_start),
        "pg_stat_get_backend_start" => time(b.backend_start),
        "pg_stat_get_backend_client_addr" => match &b.client_addr {
            Some(addr) => Datum::Inet(pgarbor_types::network::parse_inet(addr, false)?),
            None => Datum::Null,
        },
        // PG shows -1 for a Unix socket; PGArbor's sessions without an address have no port.
        "pg_stat_get_backend_client_port" => b.client_port.map_or(Datum::Null, Datum::Int4),
        "pg_stat_get_backend_wait_event_type" => b.wait_event_type.as_deref().map_or(Datum::Null, Datum::text),
        "pg_stat_get_backend_wait_event" => b.wait_event.as_deref().map_or(Datum::Null, Datum::text),
        other => return Err(PgError::internal(format!("function {other} is not a backend status function"))),
    })
}
