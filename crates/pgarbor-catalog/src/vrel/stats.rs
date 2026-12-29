//! The `pg_stat_*` views of tables, indexes and functions, made of the cumulative statistics
//! (`pgarbor_common::relstats`). System catalogs are not listed: what reads them is not counted.
//! The `pg_statio_*` views of tables, indexes and sequences show the pages the scans of each asked for.
//! TOAST values are stored with their rows, so their pages are those of the table. Sequence counts default
//! to 0 when uncollected.
use pgarbor_common::relstats::{RelStats, TxnStats};
use pgarbor_common::{Oid, Result};

use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;
use crate::model::{Relation, RelKind};
use crate::sysfuncs::stats::{collected, consistency};
use crate::sysfuncs::CatalogCallCtx;

/// Which schemas a view lists.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Schemas {
    All,
    User,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Tables,
    Indexes,
    XactTables,
    Functions,
    XactFunctions,
    /// `pg_statio_*_tables`, `pg_statio_*_indexes`, and `pg_statio_*_sequences`.
    IoTables,
    IoIndexes,
    IoSequences,
}

#[derive(Clone, Copy, Debug)]
struct Counted {
    oid: Oid,
    view: View,
    schemas: Schemas,
}

/// The sum and the latest scan of the indexes of a table, `None` without any.
struct IndexTotals {
    scans: i64,
    fetched: i64,
    lastscan: Option<i64>,
}

fn counts(stats: &TxnStats, ctx: &CatalogCallCtx, view: View, oid: Oid) -> Result<RelStats> {
    if view == View::XactTables {
        let [numscans, returned, fetched, inserted, updated, deleted, hot, newpage] = stats.xact_relation(oid);
        return Ok(RelStats {
            numscans,
            tuples_returned: returned,
            tuples_fetched: fetched,
            tuples_inserted: inserted,
            tuples_updated: updated,
            tuples_deleted: deleted,
            tuples_hot_updated: hot,
            tuples_newpage_updated: newpage,
            ..RelStats::default()
        });
    }
    Ok(stats.relation(oid, consistency(ctx)?).unwrap_or_default())
}

impl Counted {
    fn lists(&self, schema: &str) -> bool {
        let system = schema == "pg_catalog" || schema == "information_schema" || schema.starts_with("pg_toast");
        match self.schemas {
            Schemas::All => true,
            Schemas::User => !system,
            Schemas::System => system,
        }
    }

    fn table_rows(&self, ctx: &CatalogCallCtx, stats: &TxnStats, table: &Relation, schema: &str) -> Result<Vec<Row>> {
        let snap = ctx.env.snapshot();
        let indexes = snap.indexes_of(table.oid);
        if matches!(self.view, View::IoTables | View::IoIndexes) {
            return self.page_rows(ctx, stats, table, schema);
        }
        if self.view == View::Indexes {
            let mut rows = Vec::with_capacity(indexes.len());
            for index in indexes {
                let s = counts(stats, ctx, self.view, index.oid)?;
                let mut row = RowBuilder::new(self.schema()?);
                row.set("relid", d::oid(table.oid))
                    .set("indexrelid", d::oid(index.oid))
                    .set("schemaname", d::name(schema))
                    .set("relname", d::name(&table.name))
                    .set("indexrelname", d::name(&index.name))
                    .set("idx_scan", d::int8(s.numscans))
                    .set("last_idx_scan", d::opt_tstz(s.lastscan))
                    .set("idx_tup_read", d::int8(s.tuples_returned))
                    .set("idx_tup_fetch", d::int8(s.tuples_fetched));
                rows.push(row.finish()?);
            }
            return Ok(rows);
        }
        let own = counts(stats, ctx, self.view, table.oid)?;
        let mut totals: Option<IndexTotals> = None;
        for index in indexes {
            let s = counts(stats, ctx, self.view, index.oid)?;
            let t = totals.get_or_insert(IndexTotals { scans: 0, fetched: own.tuples_fetched, lastscan: None });
            t.scans += s.numscans;
            t.fetched += s.tuples_fetched;
            t.lastscan = t.lastscan.max(s.lastscan);
        }
        let mut row = RowBuilder::new(self.schema()?);
        row.set("relid", d::oid(table.oid))
            .set("schemaname", d::name(schema))
            .set("relname", d::name(&table.name))
            .set("seq_scan", d::int8(own.numscans))
            .set("seq_tup_read", d::int8(own.tuples_returned))
            .set("idx_scan", d::opt_int8(totals.as_ref().map(|t| t.scans)))
            .set("idx_tup_fetch", d::opt_int8(totals.as_ref().map(|t| t.fetched)))
            .set("n_tup_ins", d::int8(own.tuples_inserted))
            .set("n_tup_upd", d::int8(own.tuples_updated))
            .set("n_tup_del", d::int8(own.tuples_deleted))
            .set("n_tup_hot_upd", d::int8(own.tuples_hot_updated))
            .set("n_tup_newpage_upd", d::int8(own.tuples_newpage_updated));
        if self.view == View::Tables {
            let millis = |us: i64| pgarbor_types::Datum::Float8(us as f64 / 1000.0);
            row.set("last_seq_scan", d::opt_tstz(own.lastscan))
                .set("last_idx_scan", d::opt_tstz(totals.as_ref().and_then(|t| t.lastscan)))
                .set("n_live_tup", d::int8(own.live_tuples))
                .set("n_dead_tup", d::int8(own.dead_tuples))
                .set("n_mod_since_analyze", d::int8(own.mod_since_analyze))
                .set("n_ins_since_vacuum", d::int8(own.ins_since_vacuum))
                .set("last_vacuum", d::opt_tstz(own.last_vacuum))
                .set("last_autovacuum", d::opt_tstz(own.last_autovacuum))
                .set("last_analyze", d::opt_tstz(own.last_analyze))
                .set("last_autoanalyze", d::opt_tstz(own.last_autoanalyze))
                .set("vacuum_count", d::int8(own.vacuum_count))
                .set("autovacuum_count", d::int8(own.autovacuum_count))
                .set("analyze_count", d::int8(own.analyze_count))
                .set("autoanalyze_count", d::int8(own.autoanalyze_count))
                .set("total_vacuum_time", millis(own.total_vacuum_us))
                .set("total_autovacuum_time", millis(own.total_autovacuum_us))
                .set("total_analyze_time", millis(own.total_analyze_us))
                .set("total_autoanalyze_time", millis(own.total_autoanalyze_us));
        }
        Ok(vec![row.finish()?])
    }

    fn page_rows(&self, ctx: &CatalogCallCtx, stats: &TxnStats, table: &Relation, schema: &str) -> Result<Vec<Row>> {
        // A partitioned table has no pages.
        if table.kind == RelKind::PartitionedTable {
            return Ok(Vec::new());
        }
        let indexes = ctx.env.snapshot().indexes_of(table.oid);
        let read_and_hit = |s: &RelStats| (s.blocks_fetched - s.blocks_hit, s.blocks_hit);
        let mut rows = Vec::new();
        let mut total: Option<(i64, i64)> = None;
        for index in indexes {
            let (read, hit) = read_and_hit(&counts(stats, ctx, self.view, index.oid)?);
            let sum = total.get_or_insert((0, 0));
            *sum = (sum.0 + read, sum.1 + hit);
            if self.view == View::IoIndexes {
                let mut row = RowBuilder::new(self.schema()?);
                row.set("relid", d::oid(table.oid))
                    .set("indexrelid", d::oid(index.oid))
                    .set("schemaname", d::name(schema))
                    .set("relname", d::name(&table.name))
                    .set("indexrelname", d::name(&index.name))
                    .set("idx_blks_read", d::int8(read))
                    .set("idx_blks_hit", d::int8(hit));
                rows.push(row.finish()?);
            }
        }
        if self.view == View::IoIndexes {
            return Ok(rows);
        }
        let (read, hit) = read_and_hit(&counts(stats, ctx, self.view, table.oid)?);
        let toast = table.toast.as_ref().map(|_| 0);
        let mut row = RowBuilder::new(self.schema()?);
        row.set("relid", d::oid(table.oid))
            .set("schemaname", d::name(schema))
            .set("relname", d::name(&table.name))
            .set("heap_blks_read", d::int8(read))
            .set("heap_blks_hit", d::int8(hit))
            .set("idx_blks_read", d::opt_int8(total.map(|t| t.0)))
            .set("idx_blks_hit", d::opt_int8(total.map(|t| t.1)))
            .set("toast_blks_read", d::opt_int8(toast))
            .set("toast_blks_hit", d::opt_int8(toast))
            .set("tidx_blks_read", d::opt_int8(toast))
            .set("tidx_blks_hit", d::opt_int8(toast));
        Ok(vec![row.finish()?])
    }

    fn function_rows(&self, ctx: &CatalogCallCtx, stats: &TxnStats) -> Result<Vec<Row>> {
        let snap = ctx.env.snapshot();
        let mut rows = Vec::new();
        for function in snap.data().functions.values() {
            let counted = if self.view == View::XactFunctions {
                stats.xact_function(function.oid)
            } else {
                stats.function(function.oid, consistency(ctx)?)
            };
            let Some(counted) = counted else { continue };
            let schema = snap.namespace(function.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            let millis = |us: i64| pgarbor_types::Datum::Float8(us as f64 / 1000.0);
            let mut row = RowBuilder::new(self.schema()?);
            row.set("funcid", d::oid(function.oid))
                .set("schemaname", d::name(schema))
                .set("funcname", d::name(&function.name))
                .set("calls", d::int8(counted.calls))
                .set("total_time", millis(counted.total_us))
                .set("self_time", millis(counted.self_us));
            rows.push(row.finish()?);
        }
        Ok(rows)
    }

    fn sequence_rows(&self, ctx: &CatalogCallCtx, stats: &TxnStats) -> Result<Vec<Row>> {
        let snap = ctx.env.snapshot();
        let mut rows = Vec::new();
        for seq in snap.data().sequences.values() {
            let schema = snap.namespace(seq.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            if !self.lists(schema) {
                continue;
            }
            let s = counts(stats, ctx, self.view, seq.oid)?;
            let mut row = RowBuilder::new(self.schema()?);
            row.set("relid", d::oid(seq.oid))
                .set("schemaname", d::name(schema))
                .set("relname", d::name(&seq.name))
                .set("blks_read", d::int8(s.blocks_fetched - s.blocks_hit))
                .set("blks_hit", d::int8(s.blocks_hit));
            rows.push(row.finish()?);
        }
        Ok(rows)
    }
}

impl VirtualRelation for Counted {
    fn oid(&self) -> Oid {
        self.oid
    }

    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let ctx = CatalogCallCtx { env: ctx.env, session: ctx.session, io_config: ctx.io_config };
        let stats = collected(&ctx)?;
        if matches!(self.view, View::Functions | View::XactFunctions) {
            return self.function_rows(&ctx, stats);
        }
        if self.view == View::IoSequences {
            return self.sequence_rows(&ctx, stats);
        }
        let snap = ctx.env.snapshot();
        let mut rows = Vec::new();
        for table in snap.data().relations.values() {
            if !matches!(table.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
                continue;
            }
            let schema = snap.namespace(table.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            if self.lists(schema) {
                rows.extend(self.table_rows(&ctx, stats, table, schema)?);
            }
            // The TOAST table of a relation exists in the catalog only. Its VACUUMs are counted, not what is
            // done to its rows: those columns are NULL.
            if let Some(toast) = table.toast.as_ref().filter(|_| self.view == View::Tables && self.lists("pg_toast")) {
                let s = counts(stats, &ctx, self.view, toast.table)?;
                let mut row = RowBuilder::new(self.schema()?);
                row.set("relid", d::oid(toast.table))
                    .set("schemaname", d::name("pg_toast"))
                    .set("relname", d::name(&toast.name.clone().unwrap_or_else(|| format!("pg_toast_{}", table.oid))))
                    .set("last_vacuum", d::opt_tstz(s.last_vacuum))
                    .set("vacuum_count", d::int8(s.vacuum_count));
                rows.push(row.finish()?);
            }
        }
        // Include shared system catalogs (e.g. `pg_shdescription`) so their cumulative counters and resets are visible.
        if matches!(self.view, View::Tables | View::XactTables) && self.lists("pg_catalog") {
            for rel in crate::builtin::SYSTEM_RELS.iter().filter(|r| r.kind == b'r' && crate::builtin::is_shared_relation(r.oid)) {
                let own = counts(stats, &ctx, self.view, rel.oid)?;
                let mut row = RowBuilder::new(self.schema()?);
                row.set("relid", d::oid(rel.oid))
                    .set("schemaname", d::name("pg_catalog"))
                    .set("relname", d::name(rel.name))
                    .set("seq_scan", d::int8(own.numscans))
                    .set("seq_tup_read", d::int8(own.tuples_returned))
                    .set("idx_scan", d::opt_int8(None))
                    .set("idx_tup_fetch", d::opt_int8(None))
                    .set("n_tup_ins", d::int8(own.tuples_inserted))
                    .set("n_tup_upd", d::int8(own.tuples_updated))
                    .set("n_tup_del", d::int8(own.tuples_deleted))
                    .set("n_tup_hot_upd", d::int8(own.tuples_hot_updated))
                    .set("n_tup_newpage_upd", d::int8(own.tuples_newpage_updated));
                if self.view == View::Tables {
                    let millis = |us: i64| pgarbor_types::Datum::Float8(us as f64 / 1000.0);
                    row.set("last_seq_scan", d::opt_tstz(own.lastscan))
                        .set("last_idx_scan", d::opt_tstz(None))
                        .set("n_live_tup", d::int8(own.live_tuples))
                        .set("n_dead_tup", d::int8(own.dead_tuples))
                        .set("n_mod_since_analyze", d::int8(own.mod_since_analyze))
                        .set("n_ins_since_vacuum", d::int8(own.ins_since_vacuum))
                        .set("last_vacuum", d::opt_tstz(own.last_vacuum))
                        .set("last_autovacuum", d::opt_tstz(own.last_autovacuum))
                        .set("last_analyze", d::opt_tstz(own.last_analyze))
                        .set("last_autoanalyze", d::opt_tstz(own.last_autoanalyze))
                        .set("vacuum_count", d::int8(own.vacuum_count))
                        .set("autovacuum_count", d::int8(own.autovacuum_count))
                        .set("analyze_count", d::int8(own.analyze_count))
                        .set("autoanalyze_count", d::int8(own.autoanalyze_count))
                        .set("total_vacuum_time", millis(own.total_vacuum_us))
                        .set("total_autovacuum_time", millis(own.total_autovacuum_us))
                        .set("total_analyze_time", millis(own.total_analyze_us))
                        .set("total_autoanalyze_time", millis(own.total_autoanalyze_us));
                }
                rows.push(row.finish()?);
            }
        }
        Ok(rows)
    }
}

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &Counted { oid: relid::PG_STAT_ALL_TABLES, view: View::Tables, schemas: Schemas::All },
    &Counted { oid: relid::PG_STAT_USER_TABLES, view: View::Tables, schemas: Schemas::User },
    &Counted { oid: relid::PG_STAT_SYS_TABLES, view: View::Tables, schemas: Schemas::System },
    &Counted { oid: relid::PG_STAT_ALL_INDEXES, view: View::Indexes, schemas: Schemas::All },
    &Counted { oid: relid::PG_STAT_USER_INDEXES, view: View::Indexes, schemas: Schemas::User },
    &Counted { oid: relid::PG_STAT_SYS_INDEXES, view: View::Indexes, schemas: Schemas::System },
    &Counted { oid: relid::PG_STAT_XACT_ALL_TABLES, view: View::XactTables, schemas: Schemas::All },
    &Counted { oid: relid::PG_STAT_XACT_USER_TABLES, view: View::XactTables, schemas: Schemas::User },
    &Counted { oid: relid::PG_STAT_XACT_SYS_TABLES, view: View::XactTables, schemas: Schemas::System },
    &Counted { oid: relid::PG_STAT_USER_FUNCTIONS, view: View::Functions, schemas: Schemas::All },
    &Counted { oid: relid::PG_STAT_XACT_USER_FUNCTIONS, view: View::XactFunctions, schemas: Schemas::All },
    &Counted { oid: relid::PG_STATIO_ALL_TABLES, view: View::IoTables, schemas: Schemas::All },
    &Counted { oid: relid::PG_STATIO_USER_TABLES, view: View::IoTables, schemas: Schemas::User },
    &Counted { oid: relid::PG_STATIO_SYS_TABLES, view: View::IoTables, schemas: Schemas::System },
    &Counted { oid: relid::PG_STATIO_ALL_INDEXES, view: View::IoIndexes, schemas: Schemas::All },
    &Counted { oid: relid::PG_STATIO_USER_INDEXES, view: View::IoIndexes, schemas: Schemas::User },
    &Counted { oid: relid::PG_STATIO_SYS_INDEXES, view: View::IoIndexes, schemas: Schemas::System },
    &Counted { oid: relid::PG_STATIO_ALL_SEQUENCES, view: View::IoSequences, schemas: Schemas::All },
    &Counted { oid: relid::PG_STATIO_USER_SEQUENCES, view: View::IoSequences, schemas: Schemas::User },
    &Counted { oid: relid::PG_STATIO_SYS_SEQUENCES, view: View::IoSequences, schemas: Schemas::System },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Persistence, Sequence};
    use crate::session::{SequenceStateRow, SessionInfo, SettingRow};
    use crate::testing;
    use pgarbor_common::relstats::StatsStore;
    use pgarbor_types::{Datum, IoConfig};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    struct StatsSession(TxnStats);

    impl SessionInfo for StatsSession {
        fn statistics(&self) -> Option<&TxnStats> {
            Some(&self.0)
        }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            Ok(Vec::new())
        }
        fn sequence_state(&self, _oid: Oid) -> Result<Option<SequenceStateRow>> {
            Ok(None)
        }
    }

    fn make_seq(oid: Oid, name: &str, namespace: Oid) -> Sequence {
        Sequence {
            oid, name: name.into(), namespace, owner: 10, persistence: Persistence::Permanent,
            type_oid: 20, start: 1, increment: 1, min: 1, max: i64::MAX, cache: 1,
            cycle: false, owned_by: None, identity: false, acl: None,
            column_acls: Default::default(),
        }
    }

    #[test]
    fn statio_sequences_filters_schemas_and_defaults_counts() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut data = env.snapshot().data().clone();
        data.sequences.insert(16384, make_seq(16384, "user_seq", crate::builtin::PUBLIC_NAMESPACE));
        data.sequences.insert(16385, make_seq(16385, "sys_seq", crate::builtin::PG_CATALOG_NAMESPACE));
        let snap = crate::snapshot::CatalogSnapshot::build(env.snapshot().version(), data)?;
        let env = crate::CatalogEnv::with_default_path(snap);

        let store = Arc::new(StatsStore::default());
        let scope = (pgarbor_common::BranchId::default(), env.database());
        let writer = TxnStats::new(Arc::clone(&store), scope);
        let c = writer.reads(16384);
        c.blocks_fetched.store(7, Ordering::Relaxed);
        c.blocks_hit.store(5, Ordering::Relaxed);
        writer.finish(true);

        let session = StatsSession(TxnStats::new(store, scope));
        let io = IoConfig::default();
        let ctx = ScanContext { env: &env, session: &session, io_config: &io };
        let req = ScanRequest::default();

        let scan = |oid, schemas| Counted { oid, view: View::IoSequences, schemas }.scan(&ctx, &req);
        let all = scan(relid::PG_STATIO_ALL_SEQUENCES, Schemas::All)?;
        assert_eq!(all.len(), 2);
        let user = scan(relid::PG_STATIO_USER_SEQUENCES, Schemas::User)?;
        assert_eq!(user.len(), 1);
        assert!(matches!(user[0].as_slice(), [Datum::Oid(16384), Datum::Text(s), Datum::Text(n), Datum::Int8(2), Datum::Int8(5)] if s == "public" && n == "user_seq"));
        let sys = scan(relid::PG_STATIO_SYS_SEQUENCES, Schemas::System)?;
        assert_eq!(sys.len(), 1);
        assert!(matches!(sys[0].as_slice(), [Datum::Oid(16385), Datum::Text(s), Datum::Text(n), Datum::Int8(0), Datum::Int8(0)] if s == "pg_catalog" && n == "sys_seq"));
        Ok(())
    }
}
