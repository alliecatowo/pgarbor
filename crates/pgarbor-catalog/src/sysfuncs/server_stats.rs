//! The functions of the server's and the databases' statistics (PG `pgstatfuncs.c`). PGArbor writes no
//! write-ahead log: its log is the commit records of the file (amendment storage-wal-positions), and all
//! file work is done by client backends. What it has no counterpart of stays at zero (amendment
//! pgarbor-catalog-server-statistics).
use pgarbor_common::iocounts::IoCounts;
use pgarbor_common::serverstats::{ContextIo, DbStats, IoContext, Server, Shared, SLRU_NAMES};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::{Datum, Numeric};

use super::stats::{collected, consistency};
use super::CatalogCallCtx;

pub(super) const NAMES: &[&str] = &[
    "pg_stat_reset_shared",
    "pg_stat_reset_slru",
    "pg_stat_reset_subscription_stats",
    "pg_stat_reset_backend_stats",
    "pg_stat_get_io",
    "pg_stat_get_backend_io",
    "pg_stat_get_wal",
    "pg_stat_get_backend_wal",
    "pg_stat_get_slru",
    "pg_stat_get_archiver",
    "pg_stat_get_checkpointer_num_timed",
    "pg_stat_get_checkpointer_num_requested",
    "pg_stat_get_checkpointer_num_performed",
    "pg_stat_get_checkpointer_restartpoints_timed",
    "pg_stat_get_checkpointer_restartpoints_requested",
    "pg_stat_get_checkpointer_restartpoints_performed",
    "pg_stat_get_checkpointer_buffers_written",
    "pg_stat_get_checkpointer_slru_written",
    "pg_stat_get_checkpointer_write_time",
    "pg_stat_get_checkpointer_sync_time",
    "pg_stat_get_checkpointer_stat_reset_time",
    "pg_stat_get_bgwriter_buf_written_clean",
    "pg_stat_get_bgwriter_maxwritten_clean",
    "pg_stat_get_bgwriter_stat_reset_time",
    "pg_stat_get_buf_alloc",
    "pg_stat_get_db_xact_commit",
    "pg_stat_get_db_xact_rollback",
    "pg_stat_get_db_blocks_fetched",
    "pg_stat_get_db_blocks_hit",
    "pg_stat_get_db_tuples_returned",
    "pg_stat_get_db_tuples_fetched",
    "pg_stat_get_db_tuples_inserted",
    "pg_stat_get_db_tuples_updated",
    "pg_stat_get_db_tuples_deleted",
    "pg_stat_get_db_conflict_tablespace",
    "pg_stat_get_db_conflict_lock",
    "pg_stat_get_db_conflict_snapshot",
    "pg_stat_get_db_conflict_bufferpin",
    "pg_stat_get_db_conflict_startup_deadlock",
    "pg_stat_get_db_conflict_logicalslot",
    "pg_stat_get_db_conflict_all",
    "pg_stat_get_db_deadlocks",
    "pg_stat_get_db_temp_files",
    "pg_stat_get_db_temp_bytes",
    "pg_stat_get_db_checksum_failures",
    "pg_stat_get_db_checksum_last_failure",
    "pg_stat_get_db_blk_read_time",
    "pg_stat_get_db_blk_write_time",
    "pg_stat_get_db_session_time",
    "pg_stat_get_db_active_time",
    "pg_stat_get_db_idle_in_transaction_time",
    "pg_stat_get_db_sessions",
    "pg_stat_get_db_sessions_abandoned",
    "pg_stat_get_db_sessions_fatal",
    "pg_stat_get_db_sessions_killed",
    "pg_stat_get_db_parallel_workers_to_launch",
    "pg_stat_get_db_parallel_workers_launched",
    "pg_stat_get_db_stat_reset_time",
];

pub(super) const SET_NAMES: &[&str] = &["pg_stat_get_io", "pg_stat_get_backend_io", "pg_stat_get_slru"];

/// The rows of `pg_stat_io`: backend type, object, context, and the operations PostgreSQL counts for
/// them (read, write, writeback, extend, hit, evict, reuse, fsync; `-` shows NULL).
const IO_ROWS: &[(&str, &str, &str, &str)] = &[
    ("client backend", "relation", "bulkread", "rwb-hvu-"),
    ("client backend", "relation", "bulkwrite", "rwbehvu-"),
    ("client backend", "relation", "init", "rwbehv-f"),
    ("client backend", "relation", "normal", "rwbehv-f"),
    ("client backend", "relation", "vacuum", "rwbehvu-"),
    ("client backend", "temp relation", "normal", "rw-ehv--"),
    ("client backend", "wal", "init", "-w-----f"),
    ("client backend", "wal", "normal", "rw-----f"),
    ("autovacuum launcher", "relation", "bulkread", "rwb-hvu-"),
    ("autovacuum launcher", "relation", "init", "rwb-hv-f"),
    ("autovacuum launcher", "relation", "normal", "rwb-hv-f"),
    ("autovacuum launcher", "wal", "init", "-w-----f"),
    ("autovacuum launcher", "wal", "normal", "-w-----f"),
    ("autovacuum worker", "relation", "bulkread", "rwb-hvu-"),
    ("autovacuum worker", "relation", "init", "rwbehv-f"),
    ("autovacuum worker", "relation", "normal", "rwbehv-f"),
    ("autovacuum worker", "relation", "vacuum", "rwbehvu-"),
    ("autovacuum worker", "wal", "init", "-w-----f"),
    ("autovacuum worker", "wal", "normal", "-w-----f"),
    ("background worker", "relation", "bulkread", "rwb-hvu-"),
    ("background worker", "relation", "bulkwrite", "rwbehvu-"),
    ("background worker", "relation", "init", "rwbehv-f"),
    ("background worker", "relation", "normal", "rwbehv-f"),
    ("background worker", "relation", "vacuum", "rwbehvu-"),
    ("background worker", "temp relation", "normal", "rw-ehv--"),
    ("background worker", "wal", "init", "-w-----f"),
    ("background worker", "wal", "normal", "rw-----f"),
    ("walsender", "relation", "bulkread", "rwb-hvu-"),
    ("walsender", "relation", "bulkwrite", "rwbehvu-"),
    ("walsender", "relation", "init", "rwbehv-f"),
    ("walsender", "relation", "normal", "rwbehv-f"),
    ("walsender", "relation", "vacuum", "rwbehvu-"),
    ("walsender", "temp relation", "normal", "rw-ehv--"),
    ("walsender", "wal", "init", "-w-----f"),
    ("walsender", "wal", "normal", "rw-----f"),
    ("slotsync worker", "relation", "bulkread", "rwb-hvu-"),
    ("slotsync worker", "relation", "bulkwrite", "rwbehvu-"),
    ("slotsync worker", "relation", "init", "rwbehv-f"),
    ("slotsync worker", "relation", "normal", "rwbehv-f"),
    ("slotsync worker", "relation", "vacuum", "rwbehvu-"),
    ("slotsync worker", "temp relation", "normal", "rw-ehv--"),
    ("slotsync worker", "wal", "init", "-w-----f"),
    ("slotsync worker", "wal", "normal", "rw-----f"),
    ("standalone backend", "relation", "bulkread", "rwb-hvu-"),
    ("standalone backend", "relation", "bulkwrite", "rwbehvu-"),
    ("standalone backend", "relation", "init", "rwbehv-f"),
    ("standalone backend", "relation", "normal", "rwbehv-f"),
    ("standalone backend", "relation", "vacuum", "rwbehvu-"),
    ("standalone backend", "wal", "init", "-w-----f"),
    ("standalone backend", "wal", "normal", "rw-----f"),
    ("background writer", "relation", "init", "-wb----f"),
    ("background writer", "relation", "normal", "-wb----f"),
    ("background writer", "wal", "init", "-w-----f"),
    ("background writer", "wal", "normal", "-w-----f"),
    ("checkpointer", "relation", "init", "-wb----f"),
    ("checkpointer", "relation", "normal", "-wb----f"),
    ("checkpointer", "wal", "init", "-w-----f"),
    ("checkpointer", "wal", "normal", "rw-----f"),
    ("io worker", "relation", "bulkread", "rwb-hvu-"),
    ("io worker", "relation", "bulkwrite", "rwbehvu-"),
    ("io worker", "relation", "init", "rwbehv-f"),
    ("io worker", "relation", "normal", "rwbehv-f"),
    ("io worker", "relation", "vacuum", "rwbehvu-"),
    ("io worker", "temp relation", "normal", "rw-ehv--"),
    ("io worker", "wal", "init", "-w-----f"),
    ("io worker", "wal", "normal", "rw-----f"),
    ("startup", "relation", "bulkread", "rwb-hvu-"),
    ("startup", "relation", "bulkwrite", "rwbehvu-"),
    ("startup", "relation", "init", "rwbehv-f"),
    ("startup", "relation", "normal", "rwbehv-f"),
    ("startup", "relation", "vacuum", "rwbehvu-"),
    ("startup", "wal", "init", "-w-----f"),
    ("startup", "wal", "normal", "rw-----f"),
    ("walreceiver", "wal", "init", "-w-----f"),
    ("walreceiver", "wal", "normal", "-w-----f"),
    ("walsummarizer", "wal", "init", "-w-----f"),
    ("walsummarizer", "wal", "normal", "rw-----f"),
    ("walwriter", "wal", "init", "-w-----f"),
    ("walwriter", "wal", "normal", "-w-----f"),
];

fn int(v: u64) -> Datum {
    Datum::Int8(v as i64)
}

fn bytes(v: u64) -> Datum {
    Datum::Numeric(Numeric::from_i64(v as i64))
}

/// One `pg_stat_io` row, its 20 columns in order.
fn io_row(
    row: &(&str, &str, &str, &str),
    counts: IoCounts,
    ctx_io: &[ContextIo; IoContext::COUNT],
    reset: Datum,
) -> Vec<Datum> {
    let &(backend, object, context, ops) = row;
    let is_client = backend == "client backend";
    let (reads, read_bytes, writes, write_bytes, extends, extend_bytes, hits, evictions, reuses, syncs) = if !is_client {
        (0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
    } else {
        match (object, context) {
            ("relation", "normal") => {
                let extra = ctx_io[IoContext::NormalRelation as usize];
                (
                    counts.reads.saturating_add(extra.reads),
                    counts.read_bytes.saturating_add(extra.read_bytes),
                    // A page that makes the file longer is extended and written.
                    counts.writes.saturating_add(extra.writes),
                    counts.write_bytes.saturating_add(extra.write_bytes),
                    counts.extends.saturating_add(extra.extends),
                    counts.extend_bytes.saturating_add(extra.extend_bytes),
                    counts.hits.saturating_add(extra.hits),
                    counts.evictions.saturating_add(extra.evictions),
                    0,
                    counts.syncs.saturating_sub(counts.wal_syncs),
                )
            }
            ("temp relation", "normal") => {
                let extra = ctx_io[IoContext::NormalTempRelation as usize];
                (
                    counts.local_reads.saturating_add(extra.reads),
                    counts.local_read_bytes.saturating_add(extra.read_bytes),
                    counts.local_writes.saturating_add(extra.writes),
                    counts.local_write_bytes.saturating_add(extra.write_bytes),
                    counts.local_extends.saturating_add(extra.extends),
                    counts.local_extend_bytes.saturating_add(extra.extend_bytes),
                    counts.local_hits.saturating_add(extra.hits),
                    counts.local_evictions.saturating_add(extra.evictions),
                    0,
                    0,
                )
            }
            ("relation", "bulkread") => {
                let c = ctx_io[IoContext::BulkRead as usize];
                (c.reads, c.read_bytes, c.writes, c.write_bytes, c.extends, c.extend_bytes, c.hits, c.evictions, c.reuses, 0)
            }
            ("relation", "bulkwrite") => {
                let c = ctx_io[IoContext::BulkWrite as usize];
                (c.reads, c.read_bytes, c.writes, c.write_bytes, c.extends, c.extend_bytes, c.hits, c.evictions, c.reuses, 0)
            }
            ("relation", "init") => {
                let c = ctx_io[IoContext::Init as usize];
                (c.reads, c.read_bytes, c.writes, c.write_bytes, c.extends, c.extend_bytes, c.hits, c.evictions, 0, 0)
            }
            ("relation", "vacuum") => {
                let c = ctx_io[IoContext::Vacuum as usize];
                (c.reads, c.read_bytes, c.writes, c.write_bytes, c.extends, c.extend_bytes, c.hits, c.evictions, c.reuses, 0)
            }
            ("wal", "normal") => (0, 0, counts.wal_records, counts.wal_bytes, 0, 0, 0, 0, 0, counts.wal_syncs),
            _ => (0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
        }
    };
    let counted = |at: usize, value: Datum| if ops.as_bytes().get(at) == Some(&b'-') { Datum::Null } else { value };
    let time = Datum::Float8(0.0);
    vec![
        Datum::text(backend),
        Datum::text(object),
        Datum::text(context),
        counted(0, int(reads)),
        counted(0, bytes(read_bytes)),
        counted(0, time.clone()),
        counted(1, int(writes)),
        counted(1, bytes(write_bytes)),
        counted(1, time.clone()),
        counted(2, int(0)),
        counted(2, time.clone()),
        counted(3, int(extends)),
        counted(3, bytes(extend_bytes)),
        counted(3, time.clone()),
        counted(4, int(hits)),
        counted(5, int(evictions)),
        counted(6, int(reuses)),
        counted(7, int(syncs)),
        counted(7, time),
        reset,
    ]
}

/// `pg_stat_get_io()`.
pub(crate) fn io_rows(ctx: &CatalogCallCtx) -> Result<Vec<Vec<Datum>>> {
    let stats = collected(ctx)?.server();
    let server = stats.server();
    let ctx_io = stats.context_io();
    Ok(IO_ROWS.iter().map(|row| io_row(row, server.io, &ctx_io, Datum::TimestampTz(server.io_reset))).collect())
}

/// `pg_stat_get_slru()`.
pub(crate) fn slru_rows(ctx: &CatalogCallCtx) -> Result<Vec<Vec<Datum>>> {
    let stats = collected(ctx)?;
    let zeroed = stats.slru_zeroed(consistency(ctx)?);
    let server = stats.server().server();
    Ok(SLRU_NAMES
        .iter()
        .zip(server.slru_reset)
        .zip(zeroed)
        .map(|((name, reset), zeroed)| {
            let mut row = vec![Datum::text(*name)];
            row.push(Datum::Int8(zeroed));
            row.extend(std::iter::repeat_n(Datum::Int8(0), 6));
            row.push(Datum::TimestampTz(reset));
            row
        })
        .collect())
}

/// The columns of `pg_stat_wal`.
pub(crate) fn wal_row(counts: IoCounts, reset: Datum) -> Vec<Datum> {
    vec![int(counts.wal_records), int(0), bytes(counts.wal_bytes), int(0), reset]
}

/// The columns of `pg_stat_archiver`: nothing is archived.
pub(crate) fn archiver_row(server: &Server) -> Vec<Datum> {
    vec![
        Datum::Int8(0),
        Datum::Null,
        Datum::Null,
        Datum::Int8(0),
        Datum::Null,
        Datum::Null,
        Datum::TimestampTz(server.archiver_reset),
    ]
}

/// The value of `pg_stat_get_<name>` for the checkpointer and the background writer.
pub(crate) fn server_value(server: &Server, name: &str) -> Option<Datum> {
    Some(match name {
        "checkpointer_num_requested" | "checkpointer_num_performed" => Datum::Int8(server.checkpoints),
        "checkpointer_num_timed"
        | "checkpointer_restartpoints_timed"
        | "checkpointer_restartpoints_requested"
        | "checkpointer_restartpoints_performed"
        | "checkpointer_buffers_written"
        | "checkpointer_slru_written"
        | "bgwriter_buf_written_clean"
        | "bgwriter_maxwritten_clean"
        | "buf_alloc" => Datum::Int8(0),
        "checkpointer_write_time" | "checkpointer_sync_time" => Datum::Float8(0.0),
        "checkpointer_stat_reset_time" => Datum::TimestampTz(server.checkpointer_reset),
        "bgwriter_stat_reset_time" => Datum::TimestampTz(server.bgwriter_reset),
        _ => return None,
    })
}

/// The value of `pg_stat_get_db_<name>`.
pub(crate) fn database_value(db: &DbStats, name: &str) -> Option<Datum> {
    let millis = |us: i64| Datum::Float8(us as f64 / 1000.0);
    Some(match name {
        "xact_commit" => Datum::Int8(db.xact_commit),
        "xact_rollback" => Datum::Int8(db.xact_rollback),
        // Pages asked for, those found in the cache included.
        "blocks_fetched" => Datum::Int8(db.blocks_read + db.blocks_hit),
        "blocks_hit" => Datum::Int8(db.blocks_hit),
        "tuples_returned" => Datum::Int8(db.tuples_returned),
        "tuples_fetched" => Datum::Int8(db.tuples_fetched),
        "tuples_inserted" => Datum::Int8(db.tuples_inserted),
        "tuples_updated" => Datum::Int8(db.tuples_updated),
        "tuples_deleted" => Datum::Int8(db.tuples_deleted),
        "deadlocks" => Datum::Int8(db.deadlocks),
        "temp_files" => Datum::Int8(db.temp_files),
        "temp_bytes" => Datum::Int8(db.temp_bytes),
        "parallel_workers_to_launch" => Datum::Int8(db.parallel_workers_to_launch),
        "parallel_workers_launched" => Datum::Int8(db.parallel_workers_launched),
        "sessions" => Datum::Int8(db.sessions),
        "session_time" => millis(db.session_us),
        "active_time" => millis(db.active_us),
        "idle_in_transaction_time" => millis(db.idle_in_xact_us),
        "stat_reset_time" => db.stats_reset.map_or(Datum::Null, Datum::TimestampTz),
        "checksum_last_failure" => Datum::Null,
        "blk_read_time" | "blk_write_time" => millis(0),
        "conflict_tablespace" | "conflict_lock" | "conflict_snapshot" | "conflict_bufferpin"
        | "conflict_startup_deadlock" | "conflict_logicalslot" | "conflict_all"
        | "checksum_failures" | "sessions_abandoned" | "sessions_fatal" | "sessions_killed" => Datum::Int8(0),
        _ => return None,
    })
}

fn reset_shared(ctx: &CatalogCallCtx, target: Option<&Datum>) -> Result<()> {
    use Shared::{Archiver, Bgwriter, Checkpointer, Io, RecoveryPrefetch, Slru, Wal};
    let server = collected(ctx)?.server();
    let what: &[Shared] = match target {
        Some(Datum::Text(name)) => match name.as_ref() {
            "archiver" => &[Archiver],
            "bgwriter" => &[Bgwriter],
            "checkpointer" => &[Checkpointer],
            "io" => &[Io],
            "recovery_prefetch" => &[RecoveryPrefetch],
            "slru" => &[Slru],
            "wal" => &[Wal],
            other => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized reset target: \"{other}\""),
                )
                .with_hint("Target must be \"archiver\", \"bgwriter\", \"checkpointer\", \"io\", \"recovery_prefetch\", \"slru\", or \"wal\"."));
            }
        },
        _ => &[Archiver, Bgwriter, Checkpointer, Io, RecoveryPrefetch, Slru, Wal],
    };
    what.iter().for_each(|w| server.reset(*w));
    Ok(())
}

fn pid_arg(args: &[Datum]) -> Result<i32> {
    match args.first() {
        Some(Datum::Int4(pid)) => Ok(*pid),
        _ => Err(PgError::internal("a backend statistics function takes a process ID")),
    }
}

pub(super) fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let stats = collected(ctx)?;
    let server = stats.server();
    match proc.name {
        "pg_stat_reset_shared" => reset_shared(ctx, args.first())?,
        "pg_stat_reset_slru" => match args.first() {
            Some(Datum::Text(name)) => server.reset_slru(name.as_ref()),
            _ => server.reset(Shared::Slru),
        },
        // NULL resets every subscription; a subscription that does not exist has no statistics to keep.
        "pg_stat_reset_subscription_stats" => match args.first() {
            Some(Datum::Oid(0)) => {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid subscription OID 0"))
            }
            Some(Datum::Oid(subscription)) => server.reset_subscription(stats.scope(), *subscription),
            _ => {
                for subscription in ctx.env.snapshot().subscriptions() {
                    server.reset_subscription(stats.scope(), subscription.oid);
                }
            }
        },
        "pg_stat_reset_backend_stats" => server.reset_backend(pid_arg(args)?),
        "pg_stat_get_wal" => {
            let server = server.server();
            return Ok(Datum::record(wal_row(server.wal, Datum::TimestampTz(server.wal_reset))));
        }
        "pg_stat_get_backend_wal" => {
            return Ok(server
                .backend(pid_arg(args)?)
                .map_or(Datum::Null, |counts| Datum::record(wal_row(counts, Datum::Null))));
        }
        "pg_stat_get_archiver" => return Ok(Datum::record(archiver_row(&server.server()))),
        name => {
            let name = name.trim_start_matches("pg_stat_get_");
            let value = match name.strip_prefix("db_") {
                Some(name) => {
                    let Some(Datum::Oid(database)) = args.first() else {
                        return Err(PgError::internal("a database statistics function takes an OID"));
                    };
                    let scope: (_, Oid) = (stats.scope().0, *database);
                    database_value(&server.database(scope), name)
                }
                None => server_value(&server.server(), name),
            };
            return value.ok_or_else(|| PgError::internal(format!("no statistics for function {}", proc.name)));
        }
    }
    Ok(Datum::text(""))
}

pub(super) fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    let rows = match proc.name {
        "pg_stat_get_io" => io_rows(ctx)?,
        "pg_stat_get_slru" => slru_rows(ctx)?,
        "pg_stat_get_backend_io" => {
            let counts = collected(ctx)?.server().backend_full(pid_arg(args)?);
            counts.map_or_else(Vec::new, |(counts, ctx_io)| {
                IO_ROWS.iter().filter(|r| r.0 == "client backend").map(|r| io_row(r, counts, &ctx_io, Datum::Null)).collect()
            })
        }
        _ => return Err(PgError::internal(format!("function {} is not a statistics set", proc.name))),
    };
    Ok(rows.into_iter().map(Datum::record).collect())
}
