//! The `pg_stat_*` views of the server and of its databases (`pgarbor_common::serverstats`).
use pgarbor_common::{Oid, Result};
use pgarbor_types::Datum;

use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{self, relid};
use crate::sysfuncs::server_stats::{archiver_row, database_value, io_rows, server_value, slru_rows, wal_row};
use crate::sysfuncs::stats::collected;
use crate::sysfuncs::CatalogCallCtx;

#[derive(Clone, Copy, Debug)]
struct ServerView(Oid);

/// The columns of `pg_stat_database` and the functions that read them.
const DATABASE_COLUMNS: &[(&str, &str)] = &[
    ("xact_commit", "xact_commit"),
    ("xact_rollback", "xact_rollback"),
    ("blks_hit", "blocks_hit"),
    ("tup_returned", "tuples_returned"),
    ("tup_fetched", "tuples_fetched"),
    ("tup_inserted", "tuples_inserted"),
    ("tup_updated", "tuples_updated"),
    ("tup_deleted", "tuples_deleted"),
    ("conflicts", "conflict_all"),
    ("temp_files", "temp_files"),
    ("temp_bytes", "temp_bytes"),
    ("deadlocks", "deadlocks"),
    ("checksum_failures", "checksum_failures"),
    ("checksum_last_failure", "checksum_last_failure"),
    ("blk_read_time", "blk_read_time"),
    ("blk_write_time", "blk_write_time"),
    ("session_time", "session_time"),
    ("active_time", "active_time"),
    ("idle_in_transaction_time", "idle_in_transaction_time"),
    ("sessions", "sessions"),
    ("sessions_abandoned", "sessions_abandoned"),
    ("sessions_fatal", "sessions_fatal"),
    ("sessions_killed", "sessions_killed"),
    ("parallel_workers_to_launch", "parallel_workers_to_launch"),
    ("parallel_workers_launched", "parallel_workers_launched"),
    ("stats_reset", "stat_reset_time"),
];

fn databases(ctx: &ScanContext, conflicts: bool) -> Result<Vec<Row>> {
    let oid = if conflicts { relid::PG_STAT_DATABASE_CONFLICTS } else { relid::PG_STAT_DATABASE };
    let schema = builtin::system_rel(oid).ok_or_else(|| pgarbor_common::PgError::internal("no such system view"))?;
    let call = CatalogCallCtx { env: ctx.env, session: ctx.session, io_config: ctx.io_config };
    let stats = collected(&call)?;
    let snap = ctx.env.snapshot();
    let mut databases: Vec<(Oid, Option<String>)> =
        snap.indexes().databases.values().map(|db| (db.oid, Some(db.name.clone()))).collect();
    databases.sort_by_key(|db| db.0);
    let activity = ctx.session.activity()?;
    // Database 0 holds what belongs to no database: the shared catalogs.
    if !conflicts {
        databases.insert(0, (0, None));
    }
    databases
        .into_iter()
        .map(|(oid, name)| {
            let mut row = RowBuilder::new(schema);
            row.set("datid", d::oid(oid)).set("datname", name.as_deref().map_or(Datum::Null, d::name));
            if conflicts {
                for column in ["tablespace", "lock", "snapshot", "bufferpin", "deadlock"] {
                    row.set(&format!("confl_{column}"), Datum::Int8(0));
                }
                row.set("confl_active_logicalslot", Datum::Int8(0));
            } else {
                let db = stats.server().database((stats.scope().0, oid));
                let backends = activity.iter().filter(|a| a.datid == oid).count() as i32;
                row.set("numbackends", if oid == 0 { Datum::Null } else { d::int4(backends) });
                row.set("blks_read", Datum::Int8(db.blocks_read));
                for (column, function) in DATABASE_COLUMNS {
                    row.set(column, database_value(&db, function).unwrap_or(Datum::Null));
                }
            }
            row.finish()
        })
        .collect()
}

impl VirtualRelation for ServerView {
    fn oid(&self) -> Oid {
        self.0
    }

    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let call = CatalogCallCtx { env: ctx.env, session: ctx.session, io_config: ctx.io_config };
        let server = || collected(&call).map(|stats| stats.server().server());
        let value = |name: &str| -> Result<Datum> { Ok(server_value(&server()?, name).unwrap_or(Datum::Null)) };
        Ok(match self.0 {
            relid::PG_STAT_DATABASE => databases(ctx, false)?,
            relid::PG_STAT_DATABASE_CONFLICTS => databases(ctx, true)?,
            relid::PG_STAT_IO => io_rows(&call)?,
            relid::PG_STAT_SLRU => slru_rows(&call)?,
            // Nothing is ever recovered: only the time of the last reset is not zero.
            relid::PG_STAT_RECOVERY_PREFETCH => {
                let mut row = vec![Datum::TimestampTz(server()?.recovery_prefetch_reset)];
                row.extend(std::iter::repeat_n(Datum::Int8(0), 6));
                row.extend(std::iter::repeat_n(Datum::Int4(0), 3));
                vec![row]
            }
            relid::PG_STAT_WAL => {
                let server = server()?;
                vec![wal_row(server.wal, Datum::TimestampTz(server.wal_reset))]
            }
            relid::PG_STAT_ARCHIVER => vec![archiver_row(&server()?)],
            relid::PG_STAT_BGWRITER => vec![vec![
                value("bgwriter_buf_written_clean")?,
                value("bgwriter_maxwritten_clean")?,
                value("buf_alloc")?,
                value("bgwriter_stat_reset_time")?,
            ]],
            _ => vec![[
                "checkpointer_num_timed",
                "checkpointer_num_requested",
                "checkpointer_num_performed",
                "checkpointer_restartpoints_timed",
                "checkpointer_restartpoints_requested",
                "checkpointer_restartpoints_performed",
                "checkpointer_write_time",
                "checkpointer_sync_time",
                "checkpointer_buffers_written",
                "checkpointer_slru_written",
                "checkpointer_stat_reset_time",
            ]
            .into_iter()
            .map(value)
            .collect::<Result<_>>()?],
        })
    }
}

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &ServerView(relid::PG_STAT_ARCHIVER),
    &ServerView(relid::PG_STAT_BGWRITER),
    &ServerView(relid::PG_STAT_CHECKPOINTER),
    &ServerView(relid::PG_STAT_DATABASE),
    &ServerView(relid::PG_STAT_DATABASE_CONFLICTS),
    &ServerView(relid::PG_STAT_IO),
    &ServerView(relid::PG_STAT_RECOVERY_PREFETCH),
    &ServerView(relid::PG_STAT_SLRU),
    &ServerView(relid::PG_STAT_WAL),
];
