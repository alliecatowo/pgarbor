//! Foreign tables: what a wrapper's handler does for the executor. PG `fdwapi.h`, `nodeForeignscan.c`.
//!
//! The planner asks [`pgarbor_catalog::ddl::foreign::handler`] which handler a wrapper has and records
//! what the wrapper decided in the [`ForeignScan`] node; [`ForeignRows`] is what runs it.
pub(crate) mod connect;
pub(crate) mod dblink;
mod dblink_sql;
pub(crate) mod file;
pub mod postgres_fdw;
pub(crate) mod pq;
mod program;


use pgarbor_catalog::ddl::foreign::{Handler, OptionCheck};
use pgarbor_common::{PgError, Result};
use pgarbor_types::Datum;
use pgarbor_plan::plan::ForeignScan;
use pgarbor_sql::ir::BoundExpr;

use crate::build::BuildCtx;
use crate::context::ExecContext;
use crate::runtime::{Executor, Row, RowSource};

const LEASE: &str = "FDW-1";

/// The running scan of one foreign table (PG `IterateForeignScan` / `ReScanForeignScan`).
pub(crate) trait ForeignRows {
    /// The next row, in the shape of the table (dropped columns are NULL).
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>>;
    /// Read from the start again.
    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()>;
}

/// A handler that runs inside the engine needs files, processes or sockets.
pub(crate) fn require_host() -> Result<()> {
    if cfg!(target_arch = "wasm32") {
        return Err(PgError::unimplemented(LEASE, "foreign-data wrappers in the browser build"));
    }
    Ok(())
}

struct ForeignScanSource {
    rows: Box<dyn ForeignRows>,
    table: pgarbor_common::Oid,
    with_rowid: bool,
    system: Vec<i16>,
    filter: Option<BoundExpr>,
    removed: u64,
}

impl RowSource for ForeignScanSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(mut row) = self.rows.next(ex)? {
            // A row of a foreign table has no identity: nothing locks or finds it again.
            if self.with_rowid {
                row.push(Datum::Null);
            }
            // `tableoid` is the only system column a row without a heap tuple has.
            for attnum in &self.system {
                row.push(if *attnum == TABLE_OID_ATTNUM { Datum::Oid(self.table) } else { Datum::Null });
            }
            let keep = match &self.filter {
                Some(qual) => crate::eval::eval_qual(ex, qual, &row)?,
                None => true,
            };
            if keep {
                return Ok(Some(row));
            }
            self.removed += 1;
        }
        Ok(None)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.rows.rescan(ex, params)
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.is_some().then_some(self.removed)
    }
}

/// PG `TableOidAttributeNumber`.
const TABLE_OID_ATTNUM: i16 = -6;

/// Open the handler scan for foreign table `oid`, returning the row iterator and any residual filter.
pub(crate) fn open_scan(
    cx: &ExecContext,
    oid: pgarbor_common::Oid,
    filter: Option<&BoundExpr>,
) -> Result<(Box<dyn ForeignRows>, Option<BoundExpr>)> {
    require_host()?;
    let snap = cx.se.env.snapshot();
    match pgarbor_catalog::ddl::foreign::table_handler(snap, oid) {
        Some(Handler::File) => Ok((Box::new(file::scan(cx, oid)?), filter.cloned())),
        Some(Handler::Postgres) => {
            let info = postgres_fdw::table_info(cx, oid)?;
            let (pushed, residual) = postgres_fdw::split_filter(&info, filter)?;
            Ok((Box::new(postgres_fdw::scan(cx, oid, pushed.as_deref())?), residual))
        }
        None => Err(pgarbor_catalog::ddl::foreign::no_access(snap, oid)),
    }
}

pub(crate) fn build_scan(n: &ForeignScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    require_host()?;
    crate::perm::require_scan_select(&b.cx.se, &n.table)?;
    let oid = n.table.oid;
    let (rows, filter) = open_scan(b.cx, oid, n.filter.as_ref())?;
    Ok(Box::new(ForeignScanSource { rows, table: oid, with_rowid: n.with_rowid, system: n.system.clone(), filter, removed: 0 }))
}

/// Run the option validator of a wrapper PGArbor has, if `symbol` names one.
pub(crate) fn validate_options(cx: &mut ExecContext, symbol: &str, check: &OptionCheck) -> Result<bool> {
    match symbol {
        "file_fdw_validator" => file::validate(cx, &check.options, check.catalog)?,
        "dblink_fdw_validator" => validate_dblink(&check.options, check.catalog)?,
        "postgres_fdw_validator" => postgres_fdw::validate(cx, &check.options, check.catalog)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// PG `dblink_fdw_validator`: libpq's options, `user` and the secret ones for a user mapping.
fn validate_dblink(options: &[String], catalog: pgarbor_common::Oid) -> Result<()> {
    const SERVER: &[&str] = &[
        "service", "passfile", "channel_binding", "connect_timeout", "dbname", "host", "hostaddr", "port",
        "options", "application_name", "keepalives", "keepalives_idle", "keepalives_interval", "keepalives_count",
        "tcp_user_timeout", "sslmode", "sslnegotiation", "sslcompression", "sslcert", "sslkey", "sslcertmode",
        "sslrootcert", "sslcrl", "sslcrldir", "sslsni", "requirepeer", "require_auth", "min_protocol_version",
        "max_protocol_version", "ssl_min_protocol_version", "ssl_max_protocol_version", "gssencmode", "krbsrvname",
        "gsslib", "gssdelegation", "target_session_attrs", "load_balance_hosts", "use_scram_passthrough",
    ];
    const MAPPING: &[&str] = &["user", "password", "sslpassword", "use_scram_passthrough"];
    // `pg_foreign_server` and `pg_user_mapping`.
    let valid: &[&str] = match catalog {
        1417 => SERVER,
        1418 => MAPPING,
        _ => &[],
    };
    match split_options(options).into_iter().find(|(name, _)| !valid.contains(name)) {
        Some((name, _)) => Err(invalid_option(name, valid)),
        None => Ok(()),
    }
}

/// `name=value` as `pg_options_to_table` splits it.
fn split_options(options: &[String]) -> Vec<(&str, &str)> {
    options.iter().map(|o| o.split_once('=').unwrap_or((o, ""))).collect()
}

/// PG's error for an option its wrapper does not know, with the closest name it does (`updateClosestMatch`).
fn invalid_option(name: &str, valid: &[&str]) -> PgError {
    let error = PgError::new(pgarbor_common::SqlState(*b"HV00D"), format!("invalid option \"{name}\""));
    if valid.is_empty() {
        return error.with_hint("There are no valid options in this context.");
    }
    match pgarbor_catalog::ddl::foreign::closest(name, valid) {
        Some(near) => error.with_hint(format!("Perhaps you meant the option \"{near}\".")),
        None => error,
    }
}
