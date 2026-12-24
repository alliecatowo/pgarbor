//! The backend IDs of the live sessions (PG `pgstatfuncs.c`: `pg_stat_get_backend_idset`,
//! `pg_stat_get_backend_pid`). PGArbor names the temporary schema of a session `pg_temp_<pid>`
//! (`search_path::temp_namespace_oid`), so the backend ID it reports is the process ID: the two
//! agree, as PG's test of `current_schemas` against the backend ID requires.
use pgarbor_common::{PgError, Result};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::Datum;

use super::CatalogCallCtx;

pub(super) const NAMES: &[&str] = &["pg_stat_get_backend_idset", "pg_stat_get_backend_pid"];

/// Scalar functions: `pg_stat_get_backend_pid(beid)` is the process of a live session, NULL otherwise.
pub(super) fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    if proc.name != "pg_stat_get_backend_pid" {
        return Err(PgError::internal(format!("function {} is not a backend id function", proc.name)));
    }
    let beid = match args.first() {
        Some(Datum::Int4(id)) => *id,
        _ => return Err(PgError::internal("pg_stat_get_backend_pid takes a backend ID")),
    };
    let live = ctx.session.activity()?.iter().any(|row| row.pid == beid);
    Ok(if live { Datum::Int4(beid) } else { Datum::Null })
}

/// `pg_stat_get_backend_idset()`: one backend ID per live session.
pub(super) fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc) -> Result<Vec<Datum>> {
    if proc.name != "pg_stat_get_backend_idset" {
        return Err(PgError::internal(format!("function {} is not a backend id set", proc.name)));
    }
    let mut pids: Vec<i32> = ctx.session.activity()?.iter().map(|row| row.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    Ok(pids.into_iter().map(Datum::Int4).collect())
}
