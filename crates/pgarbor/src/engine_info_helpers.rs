//! Pure mapping helpers and `pg_stat_statements` native library registration for [`super::SessionServices`].

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::session::{ActivityRow, LockRow, PreparedStatementRow};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::array::Array;
use pgarbor_types::numeric::Numeric;
use pgarbor_types::{oids, Datum};

use crate::prepared::PreparedStatement;

/// Predefined role OID for `pg_read_all_stats` (PostgreSQL `pg_authid.dat`).
const PG_READ_ALL_STATS: Oid = 3375;

/// PostgreSQL epoch (2000-01-01 00:00:00 UTC) in unix microseconds.
pub(super) const PG_EPOCH_UNIX_US: i64 = 946_684_800_000_000;

fn pgss_1_12(call: &mut pgarbor_exec::native::NativeCall<'_, '_>) -> Result<Datum> {
    let showtext = matches!(call.args.first(), Some(Datum::Bool(true)));
    let user = call.cx.se.env.current_user();
    let graph = RoleGraph::build(call.cx.se.env.snapshot(), call.cx.se.env.database())?;
    let is_allowed_role = graph.is_superuser(user) || graph.has_privs_of_role(user, PG_READ_ALL_STATS)?;
    let rows = crate::pg_stat_statements::global().entries(showtext, user, is_allowed_role);
    let zero_num = Numeric::from_i64(0);
    let items: Vec<Datum> = rows
        .into_iter()
        .map(|r| {
            Datum::Record(
                vec![
                    Datum::Oid(r.userid),
                    Datum::Oid(r.dbid),
                    Datum::Bool(r.toplevel),
                    r.queryid.map_or(Datum::Null, Datum::Int8),
                    r.query.map_or(Datum::Null, Datum::Text),
                    Datum::Int8(r.plans),
                    Datum::Float8(r.total_plan_time),
                    Datum::Float8(r.min_plan_time),
                    Datum::Float8(r.max_plan_time),
                    Datum::Float8(r.mean_plan_time),
                    Datum::Float8(r.stddev_plan_time),
                    Datum::Int8(r.calls),
                    Datum::Float8(r.total_exec_time),
                    Datum::Float8(r.min_exec_time),
                    Datum::Float8(r.max_exec_time),
                    Datum::Float8(r.mean_exec_time),
                    Datum::Float8(r.stddev_exec_time),
                    Datum::Int8(r.rows),
                    Datum::Int8(0), // shared_blks_hit
                    Datum::Int8(0), // shared_blks_read
                    Datum::Int8(0), // shared_blks_dirtied
                    Datum::Int8(0), // shared_blks_written
                    Datum::Int8(0), // local_blks_hit
                    Datum::Int8(0), // local_blks_read
                    Datum::Int8(0), // local_blks_dirtied
                    Datum::Int8(0), // local_blks_written
                    Datum::Int8(0), // temp_blks_read
                    Datum::Int8(0), // temp_blks_written
                    Datum::Float8(0.0), // shared_blk_read_time
                    Datum::Float8(0.0), // shared_blk_write_time
                    Datum::Float8(0.0), // local_blk_read_time
                    Datum::Float8(0.0), // local_blk_write_time
                    Datum::Float8(0.0), // temp_blk_read_time
                    Datum::Float8(0.0), // temp_blk_write_time
                    Datum::Int8(0), // wal_records
                    Datum::Int8(0), // wal_fpi
                    Datum::Numeric(zero_num.clone()), // wal_bytes
                    Datum::Int8(0), // wal_buffers_full
                    Datum::Int8(0), // jit_functions
                    Datum::Float8(0.0), // jit_generation_time
                    Datum::Int8(0), // jit_inlining_count
                    Datum::Float8(0.0), // jit_inlining_time
                    Datum::Int8(0), // jit_optimization_count
                    Datum::Float8(0.0), // jit_optimization_time
                    Datum::Int8(0), // jit_emission_count
                    Datum::Float8(0.0), // jit_emission_time
                    Datum::Int8(0), // jit_deform_count
                    Datum::Float8(0.0), // jit_deform_time
                    Datum::Int8(0), // parallel_workers_to_launch
                    Datum::Int8(0), // parallel_workers_launched
                    Datum::TimestampTz(r.stats_since),
                    Datum::TimestampTz(r.minmax_stats_since),
                ]
                .into(),
            )
        })
        .collect();
    Ok(Datum::Array(Box::new(Array::from_vec(oids::RECORD, items))))
}

fn pgss_info(_call: &mut pgarbor_exec::native::NativeCall<'_, '_>) -> Result<Datum> {
    let info = crate::pg_stat_statements::global().info();
    Ok(Datum::Record(vec![Datum::Int8(info.dealloc), Datum::TimestampTz(info.stats_reset)].into()))
}

fn pgss_reset_1_11(call: &mut pgarbor_exec::native::NativeCall<'_, '_>) -> Result<Datum> {
    let userid = match call.args.first() {
        Some(Datum::Oid(o)) => *o,
        Some(Datum::Null) | None => 0,
        _ => return Err(PgError::internal("pg_stat_statements_reset userid argument is not oid")),
    };
    let dbid = match call.args.get(1) {
        Some(Datum::Oid(o)) => *o,
        Some(Datum::Null) | None => 0,
        _ => return Err(PgError::internal("pg_stat_statements_reset dbid argument is not oid")),
    };
    let queryid = match call.args.get(2) {
        Some(Datum::Int8(q)) => *q,
        Some(Datum::Null) | None => 0,
        _ => return Err(PgError::internal("pg_stat_statements_reset queryid argument is not bigint")),
    };
    let minmax_only = match call.args.get(3) {
        Some(Datum::Bool(b)) => *b,
        Some(Datum::Null) | None => false,
        _ => return Err(PgError::internal("pg_stat_statements_reset minmax_only argument is not boolean")),
    };
    let ts = crate::pg_stat_statements::global().reset(userid, dbid, queryid, minmax_only);
    Ok(Datum::TimestampTz(ts))
}

fn pgss_symbol(name: &str) -> Option<pgarbor_catalog::native::Symbol> {
    static F_1_12: pgarbor_exec::native::NativeFunction = pgarbor_exec::native::NativeFunction::Value(pgss_1_12);
    static F_INFO: pgarbor_exec::native::NativeFunction = pgarbor_exec::native::NativeFunction::Value(pgss_info);
    static F_RESET: pgarbor_exec::native::NativeFunction = pgarbor_exec::native::NativeFunction::Value(pgss_reset_1_11);
    match name {
        "pg_stat_statements_1_12" => Some(&F_1_12),
        "pg_stat_statements_info" => Some(&F_INFO),
        "pg_stat_statements_reset_1_11" => Some(&F_RESET),
        _ => None,
    }
}

static PGSS_LIBRARY: pgarbor_catalog::native::Library = pgarbor_catalog::native::Library {
    name: "pg_stat_statements",
    symbol: pgss_symbol,
};

pub(super) fn ensure_pgss_registered() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| pgarbor_exec::native::register(&PGSS_LIBRARY));
}

/// Unix milliseconds (core diagnostics) -> `timestamptz` microseconds since 2000-01-01.
pub(crate) fn unix_ms_to_timestamptz(ms: u64) -> i64 {
    let ms = i64::try_from(ms).unwrap_or(i64::MAX / 1000);
    ms.saturating_mul(1000).saturating_sub(PG_EPOCH_UNIX_US)
}

/// Unix microseconds as a timestamptz.
pub(crate) fn unix_us_to_timestamptz(us: u64) -> i64 {
    i64::try_from(us).unwrap_or(i64::MAX).saturating_sub(PG_EPOCH_UNIX_US)
}

/// One `pg_stat_activity` row from the core diagnostics row (field-for-field, times converted).
pub(super) fn activity_from_diag(r: pgarbor_core::diag::ActivityRow) -> ActivityRow {
    ActivityRow {
        datid: r.datid,
        datname: r.datname,
        pid: r.pid,
        number: r.number,
        leader_pid: r.leader_pid,
        usesysid: r.usesysid,
        usename: r.usename,
        application_name: r.application_name,
        client_addr: r.client_addr,
        client_hostname: r.client_hostname,
        client_port: r.client_port,
        server_addr: r.server_addr,
        server_port: r.server_port,
        tls: r.tls,
        backend_start: Some(unix_ms_to_timestamptz(r.backend_start_ms)),
        xact_start: r.xact_start_us.map(unix_us_to_timestamptz),
        query_start: r.query_start_us.map(unix_us_to_timestamptz),
        state_change: r.state_change_ms.map(unix_ms_to_timestamptz),
        wait_event_type: r.wait_event_type,
        wait_event: r.wait_event,
        state: r.state,
        backend_xid: r.backend_xid,
        backend_xmin: r.backend_xmin,
        query_id: r.query_id,
        query: r.query,
        backend_type: r.backend_type,
    }
}

/// One `pg_locks` row from the core diagnostics row (`waitstart` and the tuple's place converted).
pub(super) fn lock_from_diag(r: pgarbor_core::diag::LockRow) -> Result<LockRow> {
    let place = match r.slot {
        Some(slot) => Some(pgarbor_types::tid::block_and_offset(&pgarbor_types::tid::from_rowid(slot)?)?),
        None => None,
    };
    // A shared catalog belongs to no database, and its locks do not take the fast path.
    let shared = r.locktype == "relation" && r.relation.is_some_and(|oid| pgarbor_catalog::vrel::pg_class::SHARED_CATALOGS.contains(&oid));
    Ok(LockRow {
        locktype: r.locktype,
        database: if shared { Some(0) } else { r.database },
        relation: r.relation,
        page: place.map(|(page, _)| page as i32),
        tuple: place.map(|(_, tuple)| tuple as i16),
        virtualxid: r.virtualxid,
        transactionid: r.transactionid,
        classid: r.classid,
        objid: r.objid,
        objsubid: r.objsubid,
        virtualtransaction: r.virtualtransaction,
        pid: r.pid,
        mode: r.mode,
        granted: r.granted,
        fastpath: r.fastpath && !shared,
        waitstart: r.waitstart_ms.map(unix_ms_to_timestamptz),
    })
}

/// One `pg_prepared_statements` row for a named prepared statement.
pub(super) fn prepared_row(ps: &PreparedStatement) -> PreparedStatementRow {
    PreparedStatementRow {
        name: ps.name.clone(),
        statement: ps.text.clone(),
        prepare_time: ps.prepare_time,
        parameter_types: ps.param_types.iter().map(|t| t.oid).collect::<Vec<Oid>>(),
        result_types: ps.columns.as_ref().map(|cols| cols.iter().map(|c| c.type_oid).collect::<Vec<Oid>>()),
        from_sql: ps.from_sql,
        generic_plans: ps.generic_plans,
        custom_plans: ps.custom_plans,
    }
}
