//! The functions of the cumulative statistics system (PG `pgstatfuncs.c`) for relations and functions.
use pgarbor_common::relstats::{Consistency, FunctionStats, RelStats, TxnStats};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::Datum;

use super::CatalogCallCtx;

pub(super) const NAMES: &[&str] = &[
    "pg_stat_get_numscans",
    "pg_stat_get_lastscan",
    "pg_stat_get_blocks_fetched",
    "pg_stat_get_blocks_hit",
    "pg_stat_get_xact_blocks_fetched",
    "pg_stat_get_xact_blocks_hit",
    "pg_stat_get_tuples_returned",
    "pg_stat_get_tuples_fetched",
    "pg_stat_get_tuples_inserted",
    "pg_stat_get_tuples_updated",
    "pg_stat_get_tuples_deleted",
    "pg_stat_get_tuples_hot_updated",
    "pg_stat_get_tuples_newpage_updated",
    "pg_stat_get_live_tuples",
    "pg_stat_get_dead_tuples",
    "pg_stat_get_mod_since_analyze",
    "pg_stat_get_ins_since_vacuum",
    "pg_stat_get_last_vacuum_time",
    "pg_stat_get_last_autovacuum_time",
    "pg_stat_get_last_analyze_time",
    "pg_stat_get_last_autoanalyze_time",
    "pg_stat_get_vacuum_count",
    "pg_stat_get_autovacuum_count",
    "pg_stat_get_analyze_count",
    "pg_stat_get_autoanalyze_count",
    "pg_stat_get_total_vacuum_time",
    "pg_stat_get_total_autovacuum_time",
    "pg_stat_get_total_analyze_time",
    "pg_stat_get_total_autoanalyze_time",
    "pg_stat_get_xact_numscans",
    "pg_stat_get_xact_tuples_returned",
    "pg_stat_get_xact_tuples_fetched",
    "pg_stat_get_xact_tuples_inserted",
    "pg_stat_get_xact_tuples_updated",
    "pg_stat_get_xact_tuples_deleted",
    "pg_stat_get_xact_tuples_hot_updated",
    "pg_stat_get_xact_tuples_newpage_updated",
    "pg_stat_get_function_calls",
    "pg_stat_get_function_total_time",
    "pg_stat_get_function_self_time",
    "pg_stat_get_xact_function_calls",
    "pg_stat_get_xact_function_total_time",
    "pg_stat_get_xact_function_self_time",
    "pg_stat_force_next_flush",
    "pg_stat_clear_snapshot",
    "pg_stat_get_snapshot_timestamp",
    "pg_stat_have_stats",
    "pg_stat_reset",
    "pg_stat_reset_single_table_counters",
    "pg_stat_reset_single_function_counters",
];

/// The statistics of the database of the running transaction.
pub(crate) fn collected<'a>(ctx: &CatalogCallCtx<'a>) -> Result<&'a TxnStats> {
    ctx.session
        .statistics()
        .ok_or_else(|| PgError::unimplemented("CAT-39", "statistics without a transaction that keeps them"))
}

/// `stats_fetch_consistency`.
pub(crate) fn consistency(ctx: &CatalogCallCtx) -> Result<Consistency> {
    Ok(match ctx.session.setting("stats_fetch_consistency")?.as_deref() {
        Some("none") => Consistency::None,
        Some("snapshot") => Consistency::Snapshot,
        _ => Consistency::Cache,
    })
}

fn time(value: Option<i64>) -> Datum {
    value.map_or(Datum::Null, Datum::TimestampTz)
}

fn millis(us: i64) -> Datum {
    Datum::Float8(us as f64 / 1000.0)
}

/// The column of a relation's statistics that `name` (without `pg_stat_get_`) reads.
fn relation_value(name: &str, s: &RelStats) -> Option<Datum> {
    Some(Datum::Int8(match name {
        "numscans" => s.numscans,
        "tuples_returned" => s.tuples_returned,
        "blocks_fetched" => s.blocks_fetched,
        "blocks_hit" => s.blocks_hit,
        "tuples_fetched" => s.tuples_fetched,
        "tuples_inserted" => s.tuples_inserted,
        "tuples_updated" => s.tuples_updated,
        "tuples_deleted" => s.tuples_deleted,
        "tuples_hot_updated" => s.tuples_hot_updated,
        "tuples_newpage_updated" => s.tuples_newpage_updated,
        "live_tuples" => s.live_tuples,
        "dead_tuples" => s.dead_tuples,
        "mod_since_analyze" => s.mod_since_analyze,
        "ins_since_vacuum" => s.ins_since_vacuum,
        "vacuum_count" => s.vacuum_count,
        "analyze_count" => s.analyze_count,
        "autovacuum_count" => s.autovacuum_count,
        "autoanalyze_count" => s.autoanalyze_count,
        "lastscan" => return Some(time(s.lastscan)),
        "last_vacuum_time" => return Some(time(s.last_vacuum)),
        "last_analyze_time" => return Some(time(s.last_analyze)),
        "last_autovacuum_time" => return Some(time(s.last_autovacuum)),
        "last_autoanalyze_time" => return Some(time(s.last_autoanalyze)),
        "total_vacuum_time" => return Some(millis(s.total_vacuum_us)),
        "total_analyze_time" => return Some(millis(s.total_analyze_us)),
        "total_autovacuum_time" => return Some(millis(s.total_autovacuum_us)),
        "total_autoanalyze_time" => return Some(millis(s.total_autoanalyze_us)),
        _ => return None,
    }))
}

fn function_value(name: &str, s: Option<FunctionStats>) -> Option<Datum> {
    let of: fn(FunctionStats) -> Datum = match name {
        "function_calls" => |s| Datum::Int8(s.calls),
        "function_total_time" => |s| millis(s.total_us),
        "function_self_time" => |s| millis(s.self_us),
        _ => return None,
    };
    Some(s.map_or(Datum::Null, of))
}

fn oid_arg(args: &[Datum]) -> Result<Oid> {
    match args.first() {
        Some(Datum::Oid(oid)) => Ok(*oid),
        _ => Err(PgError::internal("a statistics function takes an OID")),
    }
}

fn have_stats(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(Datum::Text(kind)), Some(Datum::Oid(database)), Some(Datum::Int8(object))) =
        (args.first(), args.get(1), args.get(2))
    else {
        return Err(PgError::internal("pg_stat_have_stats takes a kind, a database and an object"));
    };
    let _ = collected(ctx)?;
    let here = *database == ctx.env.database() || *database == 0;
    let raw_object = *object;
    let object = Oid::try_from(raw_object).ok();
    let found = match kind.to_ascii_lowercase().as_str() {
        "archiver" | "bgwriter" | "checkpointer" | "io" | "slru" | "wal" => true,
        "database" => here && *database != 0 && object == Some(0),
        // PostgreSQL makes the entry of an object together with the object.
        "relation" => object.is_some_and(|o| {
            let snap = ctx.env.snapshot();
            here && (snap.relation(o).is_some() || snap.index(o).is_some())
        }),
        "function" => object.is_some_and(|o| here && ctx.env.snapshot().function(o).is_some()),
        "replslot" | "subscription" => false,
        // Backend stats are keyed by (InvalidOid, ProcNumber) in PG 18.7 (`pgstatfuncs.c`).
        "backend" => *database == 0 && ctx.session.activity()?.iter().any(|a| i64::from(a.number) == raw_object),
        _ => {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid statistics kind: \"{kind}\"")));
        }
    };
    Ok(Datum::Bool(found))
}

pub(super) fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let void = || Datum::text("");
    match proc.name {
        "pg_stat_have_stats" => return have_stats(ctx, args),
        // Counts are flushed at the end of every transaction.
        "pg_stat_force_next_flush" => return Ok(void()),
        _ => {}
    }
    let stats = collected(ctx)?;
    match proc.name {
        "pg_stat_clear_snapshot" => stats.clear_snapshot(),
        "pg_stat_reset" => {
            stats.reset();
            stats.server().reset_database(stats.scope(), true);
        }
        "pg_stat_reset_single_table_counters" | "pg_stat_reset_single_function_counters" => {
            let function = proc.name == "pg_stat_reset_single_function_counters";
            let oid = oid_arg(args)?;
            stats.reset_one(function, oid);
            // A shared catalog belongs to no database, which is database 0.
            let mut scope = stats.scope();
            if !function && crate::builtin::is_shared_relation(oid) {
                scope.1 = 0;
            }
            stats.server().reset_database(scope, false);
        }
        "pg_stat_get_snapshot_timestamp" => {
            let taken = stats.snapshot_time().filter(|_| matches!(consistency(ctx), Ok(Consistency::Snapshot)));
            return Ok(time(taken));
        }
        name => {
            let oid = oid_arg(args)?;
            let name = name.trim_start_matches("pg_stat_get_");
            let value = if let Some(name) = name.strip_prefix("xact_") {
                if let Some(value) = function_value(name, stats.xact_function(oid)) {
                    Some(value)
                } else {
                    let [numscans, returned, fetched, inserted, updated, deleted, hot, newpage] = stats.xact_relation(oid);
                    let [blocks_fetched, blocks_hit] = stats.xact_blocks(oid);
                    let counts = RelStats {
                        blocks_fetched,
                        blocks_hit,
                        numscans,
                        tuples_returned: returned,
                        tuples_fetched: fetched,
                        tuples_inserted: inserted,
                        tuples_updated: updated,
                        tuples_deleted: deleted,
                        tuples_hot_updated: hot,
                        tuples_newpage_updated: newpage,
                        ..RelStats::default()
                    };
                    relation_value(name, &counts)
                }
            } else if name.starts_with("function_") {
                function_value(name, stats.function(oid, consistency(ctx)?))
            } else {
                relation_value(name, &stats.relation(oid, consistency(ctx)?).unwrap_or_default())
            };
            return value.ok_or_else(|| PgError::internal(format!("no statistics for function {}", proc.name)));
        }
    }
    Ok(void())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ActivityRow, SessionInfo};
    use crate::testing;
    use pgarbor_common::relstats::StatsStore;
    use pgarbor_common::BranchId;
    use pgarbor_types::catalog_data::procs_named;
    use pgarbor_types::IoConfig;
    use std::sync::Arc;

    struct StatsTestSession {
        stats: TxnStats,
        activity: Vec<ActivityRow>,
    }

    impl SessionInfo for StatsTestSession {
        fn settings(&self) -> Result<Vec<crate::session::SettingRow>> { Ok(Vec::new()) }
        fn sequence_state(&self, _oid: Oid) -> Result<Option<crate::session::SequenceStateRow>> { Ok(None) }
        fn statistics(&self) -> Option<&TxnStats> { Some(&self.stats) }
        fn activity(&self) -> Result<Vec<ActivityRow>> { Ok(self.activity.clone()) }
    }

    #[test]
    fn have_stats_backend_matches_proc_number_with_invalid_oid() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let store = Arc::new(StatsStore::default());
        let session = StatsTestSession {
            stats: TxnStats::new(store, (BranchId([0; 16]), env.database())),
            activity: vec![ActivityRow { number: 3, pid: 4242, ..ActivityRow::default() }],
        };
        let ctx = CatalogCallCtx { env: &env, session: &session, io_config: &io };
        let p = procs_named("pg_stat_have_stats").next().expect("pg_stat_have_stats");
        let check = |db: Oid, obj: i64| call(&ctx, p, &[Datum::text("backend"), Datum::Oid(db), Datum::Int8(obj)]);
        assert!(matches!(check(0, 3)?, Datum::Bool(true)));
        assert!(matches!(check(env.database(), 3)?, Datum::Bool(false)));
        assert!(matches!(check(0, 4242)?, Datum::Bool(false)));
        assert!(matches!(check(0, -1)?, Datum::Bool(false)));
        Ok(())
    }
}
