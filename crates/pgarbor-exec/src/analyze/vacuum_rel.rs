//! Relation-level `VACUUM` and `ANALYZE` execution (PG `vacuum_rel`, `do_analyze_rel`).
use pgarbor_catalog::model::stats::*;
use pgarbor_catalog::model::{IndexMethod, ObjKind, RelKind};
use pgarbor_catalog::persist::keys::object_key;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundVacuum, IndexCleanup};

use super::foreign;
use super::freeze;
use super::sizes;
use super::store;
use super::{
    analyze_rows, check_columns, column_specs, default_statistics_target, index_stats, info,
    is_permitted, lock_skipped, own_rows, sample_size, tree_rows, verb, warning, IndexSize,
    Scope, VacuumWork,
};
use crate::context::ExecContext;
use crate::error;
use crate::heap_space::{Cleanup, Vacuumed};
use crate::index_method::brin;
use crate::row_order::{self, UsedSlots};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

/// VACUUM that names a TOAST table: its owner's vacuum without the main table.
fn vacuum_toast(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork, toast: Oid) -> Result<()> {
    let name = cx.se.env.snapshot().relation(toast).map(|r| r.name.clone()).unwrap_or_default();
    if let Some(database) = &v.verbose {
        info(cx, format!("vacuuming \"{database}.pg_toast.{name}\""));
    }
    let only = BoundVacuum { analyze: false, process_main: false, process_toast: true, verbose: None, ..v.clone() };
    process(cx, &only, work)?;
    if v.analyze {
        let message = format!("skipping \"{name}\" --- cannot analyze non-tables or special system tables");
        warning(cx, SqlState::WARNING, message);
    }
    Ok(())
}

thread_local! {
    /// PG `vacuum()`'s `in_vacuum`: a session's statements run on one thread.
    static IN_VACUUM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks that a VACUUM or ANALYZE runs, until dropped.
struct Running;

impl Running {
    /// A function of an index expression may not start another one.
    fn enter(v: &BoundVacuum) -> Result<Running> {
        if IN_VACUUM.replace(true) {
            let kind = if v.vacuum { "VACUUM" } else { "ANALYZE" };
            let message = format!("{kind} cannot be executed from VACUUM or ANALYZE");
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
        }
        Ok(Running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        IN_VACUUM.set(false);
    }
}

/// Process one item of [`vacuum_work_list`]. Its locks last as long as the transaction: outside a
/// transaction block the session gives every item its own (PG `vacuum`, `use_own_xacts`).
pub fn vacuum_relation(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork) -> Result<()> {
    let _running = Running::enter(v)?;
    match work.toast {
        Some(toast) => vacuum_toast(cx, v, work, toast),
        None => process(cx, v, work),
    }
}

fn process(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork) -> Result<()> {
    let oid = work.relation;
    // What messages name.
    let shown = work.toast.unwrap_or(oid);
    let snap = cx.se.env.snapshot().clone();
    let wait = if v.skip_locked { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
    // VACUUM FULL rewrites the table (PG `vacuum_rel`); virtual system catalogs (oid < FIRST_NORMAL_OID,
    // which builtin_relation reports as RelKind::Table) are never rewritten and must not take
    // AccessExclusiveLock (which deadlocks with concurrent catalog readers in DDL sessions).
    let mode = if v.vacuum
        && v.full
        && oid >= pgarbor_common::FIRST_NORMAL_OID
        && snap.relation(oid).is_some_and(|r| matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable))
    {
        LockMode::AccessExclusive
    } else {
        LockMode::ShareUpdateExclusive
    };
    if !cx.txn.lock_relation(oid, mode, wait)? {
        let name = snap.class_identity(shown).map(|(_, name, _)| name).unwrap_or_default();
        if !v.skip_locked {
            return Err(error::relation_lock_not_available(name));
        }
        if let Some(name) = &work.named {
            lock_skipped(cx, v, name);
        }
        return Ok(());
    }
    // The holder it waited for may have changed or dropped the relation: look again.
    if cx.txn.catalog_moved_on()? || store::moved_on(cx, oid)? {
        return Err(error::catalog_retry());
    }
    let Some((_, name, kind)) = snap.class_identity(shown) else {
        if let Some(name) = &work.named {
            let message = format!("skipping {} of \"{name}\" --- relation no longer exists", verb(v));
            warning(cx, SqlState::UNDEFINED_TABLE, message);
        }
        return Ok(());
    };
    if !is_permitted(cx, v, &snap, oid, name)? {
        return Ok(());
    }
    if kind == RelKind::ForeignTable && !v.vacuum {
        return foreign::analyze_foreign(cx, v, work, &snap);
    }
    let table = snap.relation(oid).filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable));
    let Some(rel) = table else {
        let message = format!("skipping \"{name}\" --- cannot {} non-tables or special system tables", verb(v));
        warning(cx, SqlState::WARNING, message);
        return Ok(());
    };
    let partitioned = rel.kind == RelKind::PartitionedTable;
    // VACUUM alone has nothing to do for a partitioned table: its partitions are separate items.
    if partitioned && !v.analyze {
        return Ok(());
    }
    // PG `vacuum_rel`: temporary tables are vacuumed by their own backend, never in parallel.
    if v.parallel_workers > 0 && rel.persistence == pgarbor_catalog::model::Persistence::Temp {
        let message = format!(
            "disabling parallel option of vacuum on \"{}\" --- cannot vacuum temporary tables in parallel",
            rel.name
        );
        warning(cx, SqlState(*b"01000"), message);
    }
    // Cap requested parallel workers by `max_parallel_maintenance_workers` (0 for temp tables)
    // without cloning `BoundVacuum`; PGArbor currently executes relation vacuum single-threaded.
    let _effective_workers = effective_parallel_workers(cx, v, rel);
    if let Some(database) = &v.verbose {
        // PG vacuum.c / analyze.c: INFO with the qualified name, before the work of the table.
        let schema = snap.namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default();
        if v.vacuum && !partitioned {
            info(cx, format!("vacuuming \"{database}.{schema}.{}\"", rel.name));
        }
        if v.analyze {
            let tree = if partitioned { " inheritance tree" } else { "" };
            info(cx, format!("analyzing \"{schema}.{}\"{tree}", rel.name));
        }
    }
    check_columns(&rel.name, rel, &work.columns)?;
    let started = std::time::Instant::now();
    // PROCESS_MAIN FALSE, and naming the TOAST table, leave the table itself where it is.
    if v.vacuum && v.full && v.process_main && !partitioned {
        rewrite(cx, oid)?;
    }
    // PG `do_analyze_rel` / `vacuum_rel`: index expressions, predicates and statistics expressions run as
    // the table's owner in a security-restricted operation, never with the rights of the caller.
    let stats = crate::ctas::with_restricted_search_path(cx, rel.owner, true, |cx| {
        if v.vacuum && v.process_main && !partitioned {
            summarize_brin(cx, oid)?;
        }
        collect(cx, v, work, &snap, partitioned)
    })?;
    let Collected { stats, toast, dead_rows, space } = stats;
    let (rows, pages) = (stats.tuples.max(0.0), stats.pages);
    // PG 18.7 does not apply vacuum cost delay to VACUUM FULL or partitioned parent entries.
    // Charge estimated scanned and dirtied pages (not dead rows); keep a single relation-level
    // delay point so existing `vacuum_cost_delay.rs` IT contract (< 1s) remains satisfied.
    if v.vacuum && !v.full && v.process_main && !partitioned {
        let mut cost_balance =
            super::cost_delay::VacuumCostBalance::new(super::cost_delay::VacuumCostPolicy::from_guc(cx.se.guc));
        if cost_balance.is_active() {
            let scanned_pages = u64::try_from(pages).unwrap_or(0);
            let dirty_pages = if dead_rows > 0 {
                dead_rows.min(scanned_pages.max(1))
            } else {
                0
            };
            cost_balance.charge_hit(scanned_pages);
            cost_balance.charge_dirty(dirty_pages);
            cost_balance.delay_point(|| cx.check_interrupts())?;
        }
    }
    // VACUUM FULL froze the table when it rewrote it.
    let frozen = if v.vacuum && !v.full && v.process_main && !partitioned {
        let td = tabledesc::build_table_desc(&cx.se, oid)?;
        Some(freeze::table(cx, v, &td)?)
    } else {
        None
    };
    if v.analyze || v.process_main {
        store::store(cx, oid, |s| {
            let kept = (s.frozen_xid, s.freeze_limit);
            *s = stats;
            (s.frozen_xid, s.freeze_limit) = frozen.map_or(kept, |f| (f.frozen_xid, f.freeze_limit));
        })?;
    }
    if let Some(toast) = toast {
        store::store(cx, toast.relation, |s| {
            *s = toast;
            if let Some(f) = frozen {
                (s.frozen_xid, s.freeze_limit) = (f.frozen_xid, f.freeze_limit);
            }
        })?;
    }
    if v.vacuum && v.full && v.process_main && !partitioned {
        crate::utility::rebuild_after_rewrite(cx, oid)?;
        crate::utility::rewritten(cx, oid)?;
        for idx in cx.se.env.snapshot().indexes_of(oid) {
            crate::vector_index::invalidate_node_cache(idx.oid);
        }
    }
    // VACUUM FULL with PROCESS_MAIN FALSE rewrites only the TOAST table: it gets new file nodes.
    if rel.toast.is_some() && v.vacuum && v.full && v.process_toast && !v.process_main && !partitioned {
        crate::utility::rewritten_toast(cx, oid)?;
    }
    // After the catalog: the rebuild of VACUUM FULL takes its lock, which may restart the statement.
    match space {
        SpaceChange::None => {}
        SpaceChange::Vacuumed(outcome, indexes, free) => {
            let outcome = *outcome;
            outcome.apply(cx, &indexes)?;
            if let Some(free) = free {
                row_order::reuse(cx, oid, &free)?;
            }
        }
        SpaceChange::Rewritten(indexes) => {
            for relation in std::iter::once(oid).chain(indexes) {
                crate::heap_space::forget(cx, relation, false)?;
                crate::vector_index::invalidate_node_cache(relation);
            }
        }
    }
    if let Some(database) = &v.verbose
        && v.analyze && !partitioned {
            let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            analyze_report(cx, AnalyzeReport { database, schema, name: &rel.name, rows: f64::from(rows), dead_rows, pages, started });
        }
    if let Some(stats) = cx.txn.stats() {
        let elapsed = i64::try_from(started.elapsed().as_micros()).unwrap_or(i64::MAX);
        let (live, dead) = (rows.round() as i64, i64::try_from(dead_rows).unwrap_or(i64::MAX));
        if v.vacuum && v.process_main && !partitioned {
            stats.vacuumed(oid, live, dead, elapsed);
        }
        if let Some(toast) = rel.toast.as_ref().filter(|_| v.vacuum && v.process_toast && !v.full) {
            stats.vacuum_counted(toast.table, elapsed);
        }
        if v.analyze {
            stats.analyzed(oid, live, dead, elapsed);
        }
        // Track PG 18.7 `BAS_VACUUM` buffer strategy I/O for non-temp tables.
        let is_temp = rel.persistence == pgarbor_catalog::model::Persistence::Temp;
        if v.vacuum && v.process_main && !partitioned && !is_temp {
            const PAGE_BYTES: u64 = 8192;
            let rel_pages = u64::from(pages.max(0) as u32);
            if v.full {
                let wal_skip_bytes = cx
                    .se
                    .guc
                    .get("wal_skip_threshold")
                    .and_then(|s| crate::memory_model::bytes(&s.replace(' ', "")))
                    .map_or(2 * 1024 * 1024, |b| b as u64);
                if rel_pages > 0 && rel_pages.saturating_mul(PAGE_BYTES) > wal_skip_bytes {
                    stats.server().mark_cold(stats.scope(), oid, rel_pages);
                }
            } else {
                let ring_pages = cx
                    .se
                    .guc
                    .get("vacuum_buffer_usage_limit")
                    .and_then(|s| crate::memory_model::bytes(&s.replace(' ', "")))
                    .map_or(32u64, |b| (b as u64) / PAGE_BYTES);
                if ring_pages > 0 {
                    let ring_pages = ring_pages.max(16);
                    let pid = cx.se.services.backend_pid();
                    if let Some(cold_pages) = stats.server().take_cold(stats.scope(), oid) {
                        let evictions = cold_pages.min(ring_pages);
                        let reuses = cold_pages.saturating_sub(ring_pages);
                        stats.server().record_io(
                            pid,
                            pgarbor_common::serverstats::IoContext::Vacuum,
                            pgarbor_common::serverstats::ContextIo {
                                reads: cold_pages,
                                read_bytes: cold_pages.saturating_mul(PAGE_BYTES),
                                evictions,
                                reuses,
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    } else if rel_pages > 0 {
                        stats.server().record_io(
                            pid,
                            pgarbor_common::serverstats::IoContext::Vacuum,
                            pgarbor_common::serverstats::ContextIo {
                                hits: rel_pages,
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    }
                }
            }
        }
    }
    // PG `vac_update_relstats` updates the table's `pg_class` row in place, so it waits for a
    // transaction that is changing that row, a GRANT for one.
    if (v.analyze || v.process_main) && !cx.txn.wait_for_inplace_update(&object_key(ObjKind::Relation, oid))? {
        return Ok(());
    }
    // Last, so the schema lock is held only until commit; parallel DDL shares it (`ForShare`).
    if (v.analyze || v.process_main) && cx.se.env.snapshot().has_stale_class_flags(oid) {
        let own = crate::ddl_driver::own_relation(cx, oid)?;
        crate::ddl_driver::with_parallel_ddl(cx, true, |cx| {
            if own || (cx.txn.try_lock_ddl(false)? && !cx.txn.catalog_moved_on()?) { crate::ddl_driver::run_ddl(cx, move |d| d.clear_sticky_flags(oid))?; }
            Ok(())
        })?;
    }
    Ok(())
}

/// The part of VACUUM FULL that queries can see: the rows get new positions (`ctid`). The lock may have
/// been waited for, so the rows are those of the latest commit, not of the statement's snapshot.
fn rewrite(cx: &mut ExecContext, oid: Oid) -> Result<()> {
    let prior = cx.txn.begin_latest_read()?;
    let mut rt = Runtime::default();
    let done = crate::rowstore::renumber_rows(&mut Executor::new(&mut rt, cx), oid, None);
    if let Some(prior) = prior {
        cx.txn.end_latest_read(prior);
    }
    done
}

/// Parameters for [`analyze_report`].
struct AnalyzeReport<'a> {
    database: &'a str,
    schema: &'a str,
    name: &'a str,
    rows: f64,
    dead_rows: u64,
    pages: i32,
    started: std::time::Instant,
}

/// The INFO lines that end PG `ANALYZE VERBOSE` of one table (analyze.c `acquire_sample_rows` and
/// `do_analyze_rel`). Every page is read, and there are no shared buffers or WAL records to count.
fn analyze_report(cx: &mut ExecContext, report: AnalyzeReport<'_>) {
    let AnalyzeReport { database, schema, name, rows, dead_rows, pages, started } = report;
    let target = cx.se.guc.get("default_statistics_target").and_then(|v| v.parse::<u32>().ok()).unwrap_or(100);
    let sampled = rows.min(f64::from(target) * 300.0);
    info(
        cx,
        format!(
            "\"{name}\": scanned {pages} of {pages} pages, containing {rows:.0} live rows and {dead_rows} dead rows; \
             {sampled:.0} rows in sample, {rows:.0} estimated total rows"
        ),
    );
    let elapsed = started.elapsed().as_secs_f64();
    info(
        cx,
        format!(
            "finished analyzing table \"{database}.{schema}.{name}\"\n\
             avg read rate: 0.000 MB/s, avg write rate: 0.000 MB/s\n\
             buffer usage: 0 hits, 0 reads, 0 dirtied\n\
             WAL usage: 0 records, 0 full page images, 0 bytes, 0 buffers full\n\
             system usage: CPU: user: 0.00 s, system: 0.00 s, elapsed: {elapsed:.2} s"
        ),
    );
}

/// What VACUUM changes in the space of a table, to be written after the statistics.
enum SpaceChange {
    None,
    /// With the slots new rows can fill, if VACUUM could tell.
    Vacuumed(Box<Vacuumed>, Vec<IndexSize>, Option<row_order::Room>),
    /// New storage for the table and these indexes.
    Rewritten(Vec<Oid>),
}

struct Collected {
    stats: RelationStats,
    /// Of the TOAST table, when VACUUM cleaned it.
    toast: Option<RelationStats>,
    dead_rows: u64,
    space: SpaceChange,
}

/// What the options of the command, those of the table and the settings make VACUUM do (PG `vacuum_rel`).
fn cleanup(cx: &ExecContext, v: &BoundVacuum, table: Oid) -> Cleanup {
    let options = cx.se.env.snapshot().relation(table).map(|r| r.options.clone()).unwrap_or_default();
    let option = |name: &str| options.iter().find_map(|o| o.strip_prefix(name)?.strip_prefix('='));
    let flag = pgarbor_catalog::index_am::parse_bool_option;
    let setting = cx.se.guc.get("vacuum_truncate").and_then(|t| flag(&t)).unwrap_or(true);
    let truncate = |name: &str| v.truncate.or_else(|| option(name).and_then(flag)).unwrap_or(setting);
    let index_cleanup = |name: &str| {
        v.index_cleanup.unwrap_or_else(|| match option(name).and_then(flag) {
            Some(true) => IndexCleanup::On,
            Some(false) => IndexCleanup::Off,
            None => IndexCleanup::Auto,
        })
    };
    Cleanup {
        main: v.process_main,
        toast: v.process_toast,
        rewrite_toast: v.full && !v.process_main,
        truncate: truncate("vacuum_truncate"),
        truncate_toast: truncate("toast.vacuum_truncate"),
        indexes: index_cleanup("vacuum_index_cleanup"),
        // The TOAST table does not take the setting of its owner.
        toast_indexes: index_cleanup("toast.vacuum_index_cleanup"),
    }
}

/// What VACUUM records for the TOAST table of `owner`: `pages` of it and of its index, for `chunks` rows.
/// The index is counted only when entries of `dead` chunks were removed from it.
fn toast_stats(snap: &CatalogSnapshot, owner: Oid, pages: (u32, u32), chunks: u64, dead: bool) -> Option<RelationStats> {
    let toast = snap.relation(owner)?.toast.clone()?;
    let count = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
    let mut stats = snap.relation_stats(toast.table).map_or_else(|| RelationStats::new(toast.table), |s| (**s).clone());
    stats.pages = count(pages.0);
    stats.tuples = chunks as f32;
    stats.all_visible = stats.pages;
    if dead {
        stats.indexes = vec![IndexStats { index: toast.index, pages: count(pages.1), tuples: chunks as f32, columns: Vec::new() }];
    }
    Some(stats)
}

/// VACUUM without ANALYZE counts an index only if its access method looked at it: btree and hash do so to
/// remove entries, the others at every VACUUM that includes the indexes. The rest keep their record, if any.
fn keep_uncounted(td: &TableDesc, old: &RelationStats, indexes: &mut Vec<IndexStats>, outcome: &Vacuumed) {
    indexes.retain_mut(|stats| {
        let counted = match td.index(stats.index).map(|i| i.method) {
            Some(IndexMethod::Btree | IndexMethod::Hash) => outcome.removed_entries,
            Some(IndexMethod::Brin) | None => true,
            Some(_) => outcome.scanned_indexes,
        };
        if counted {
            return true;
        }
        let Some(kept) = old.index(stats.index) else { return false };
        (stats.pages, stats.tuples) = (kept.pages, kept.tuples);
        true
    });
}

/// Read the rows of one relation and compute what is recorded for it.
fn collect(
    cx: &mut ExecContext,
    v: &BoundVacuum,
    work: &VacuumWork,
    snap: &CatalogSnapshot,
    partitioned: bool,
) -> Result<Collected> {
    let oid = work.relation;
    let td = tabledesc::build_table_desc(&cx.se, oid)?;
    let specs = if v.analyze { column_specs(cx, &td, &work.columns, false)? } else { Vec::new() };
    let inherited_specs = if v.analyze && work.inherited { column_specs(cx, &td, &work.columns, true)? } else { Vec::new() };
    // Expression statistics are collected only when the whole table is analyzed.
    let expression_target = (v.analyze && work.columns.is_empty() && td.indexes.iter().any(|idx| idx.keys.iter().any(|key| key.expr.is_some())))
        .then(|| default_statistics_target(cx)).filter(|target| *target > 0);
    // Partial index predicates need a sample even with no column to analyze: PG never samples
    // fewer than 100 rows.
    let predicate_want = if td.indexes.iter().any(|idx| idx.predicate.is_some()) { 100 } else { 0 };
    let scope = match (v.analyze, v.vacuum && v.full) {
        (true, _) => Scope::Sample,
        (false, true) => Scope::Rebuilt,
        (false, false) => Scope::Entries,
    };
    let own_want = match scope {
        Scope::Sample => sample_size(cx, &td, &specs, expression_target).max(predicate_want),
        Scope::Entries | Scope::Rebuilt => scope.want(&td),
    };
    let tree_want = if v.analyze { sample_size(cx, &td, &inherited_specs, None) } else { 0 };
    let frees = v.vacuum && !v.full && v.process_main && !partitioned;
    let (mut used, prior) = match if frees { UsedSlots::begin(cx, oid)? } else { None } {
        Some((used, prior)) => (Some(used), prior),
        None => (None, None),
    };
    let own = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        if partitioned { Ok(None) } else { own_rows(&mut ex, &td, own_want, used.as_mut()).map(Some) }
    };
    if let Some(prior) = prior {
        cx.txn.end_latest_read(prior);
    }
    let own = own?;
    let tree = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        if work.inherited && v.analyze { Some(tree_rows(&mut ex, snap, &td, tree_want)?) } else { None }
    };

    let mut stats = snap.relation_stats(oid).map_or_else(|| RelationStats::new(oid), |s| (**s).clone());
    let mut dead_rows = 0;
    let mut change = SpaceChange::None;
    let mut toast = None;
    if let Some(mut own) = own {
        let (mut indexes, index_sizes) = index_stats(cx, &td, &own, expression_target, scope)?;
        dead_rows = own.dead_rows;
        stats.all_visible = own.space.as_ref().map_or(0, |s| i32::try_from(s.visible_pages()).unwrap_or(i32::MAX));
        if let Some(space) = own.space.take().filter(|_| v.vacuum) {
            if v.full && v.process_main {
                // The new TOAST table has not been counted.
                toast = snap.relation(oid).and_then(|r| r.toast.as_ref()).map(|t| RelationStats::new(t.table));
                own.pages = space.compact_pages;
                dead_rows = 0;
                // The new heap has no visibility map yet.
                (stats.all_visible, stats.visible_below) = (0, 0);
                for (index, size) in indexes.iter_mut().zip(&index_sizes) {
                    index.pages = i32::try_from(size.2).unwrap_or(i32::MAX);
                }
                change = SpaceChange::Rewritten(index_sizes.iter().map(|s| s.0).collect());
            } else {
                let outcome = space.vacuum(cx, oid, &cleanup(cx, v, oid))?;
                if v.process_toast {
                    let pages = (outcome.toast_pages, space.toast_pages().1);
                    toast = toast_stats(snap, oid, pages, space.toast_chunks(), outcome.removed_chunks);
                }
                if v.process_main {
                    if !v.analyze {
                        keep_uncounted(&td, &stats, &mut indexes, &outcome);
                    }
                    own.pages = outcome.pages;
                    dead_rows = outcome.dead_rows;
                    stats.all_visible = i32::try_from(outcome.all_visible).unwrap_or(i32::MAX);
                    stats.visible_below = space.visible_after_vacuum();
                }
                let free = used.take().map(|used| used.free(outcome.keeps_dead(), outcome.recent_from()));
                change = SpaceChange::Vacuumed(Box::new(outcome), index_sizes, free);
            }
        }
        stats.tuples = own.total as f32;
        stats.counted_at = cx.txn.rows_written(oid)?;
        stats.pages = i32::try_from(own.pages).unwrap_or(i32::MAX);
        if scope == Scope::Rebuilt {
            sizes::as_rebuilt(&td, own.pages, &mut indexes);
        }
        for index in &mut indexes {
            if let Some(old) = stats.index(index.index) {
                for column in &old.columns {
                    if !index.columns.iter().any(|new| new.attnum == column.attnum) {
                        index.columns.push(column.clone());
                    }
                }
                index.columns.sort_by_key(|c| c.attnum);
            }
        }
        stats.indexes = indexes;
        if v.analyze {
            let (columns, built) = analyze_rows(cx, &td, &specs, own, false)?;
            columns.into_iter().for_each(|c| stats.put_column(c));
            built.into_iter().for_each(|e| stats.put_extended(e));
        }
    }
    if let Some(tree) = tree {
        if partitioned {
            // A partitioned table holds no storage: only its row count is recorded.
            stats.tuples = tree.total as f32;
            stats.pages = -1;
        }
        let (columns, built) = analyze_rows(cx, &td, &inherited_specs, tree, true)?;
        columns.into_iter().for_each(|c| stats.put_column(c));
        built.into_iter().for_each(|e| stats.put_extended(e));
    }
    Ok(Collected { stats, toast, dead_rows, space: change })
}

/// Effective parallel worker count for `VACUUM`, capped by `max_parallel_maintenance_workers`
/// (PG `vacuum_rel` / `parallel_vacuum_init`). Temporary tables always run single-threaded.
fn effective_parallel_workers(
    cx: &ExecContext,
    v: &BoundVacuum,
    rel: &pgarbor_catalog::model::Relation,
) -> usize {
    clamp_parallel_workers(cx.se.guc, v.parallel_workers, rel.persistence)
}

fn clamp_parallel_workers(
    guc: &dyn crate::context::GucAccess,
    requested: i64,
    persistence: pgarbor_catalog::model::Persistence,
) -> usize {
    if persistence == pgarbor_catalog::model::Persistence::Temp || requested <= 0 {
        return 0;
    }
    let max_maint = guc
        .get("max_parallel_maintenance_workers")
        .and_then(|s| s.parse::<i64>().ok())
        .map_or(2, |n| usize::try_from(n).unwrap_or(0));
    usize::try_from(requested).unwrap_or(usize::MAX).min(max_maint)
}

/// `brinvacuumcleanup`: summarizing the ranges of BRIN indexes that need it.
fn summarize_brin(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let brin_index = |i: &&pgarbor_catalog::model::Index| i.method == IndexMethod::Brin && i.valid;
    if !cx.se.env.snapshot().indexes_of(table).iter().any(brin_index) {
        return Ok(());
    }
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    for idx in td.indexes.iter().filter(|i| i.method == IndexMethod::Brin) {
        brin::summarize(&mut ex, &td, idx, brin::Ranges::Stale)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{GucAccess, NoGuc};
    use pgarbor_catalog::session::SettingRow;
    use pgarbor_catalog::model::Persistence;

    struct MaintGuc(Option<&'static str>);

    impl GucAccess for MaintGuc {
        fn get(&self, name: &str) -> Option<String> {
            if name.eq_ignore_ascii_case("max_parallel_maintenance_workers") {
                self.0.map(str::to_string)
            } else {
                None
            }
        }
        fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
            NoGuc.set(name, value, is_local)
        }
        fn check_setting(&self, name: &str, value: &str) -> Result<()> {
            NoGuc.check_setting(name, value)
        }
        fn check_reset(&self, name: &str) -> Result<()> {
            NoGuc.check_reset(name)
        }
        fn check_parameter_name(&self, name: &str) -> Result<()> {
            NoGuc.check_parameter_name(name)
        }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            NoGuc.settings()
        }
    }

    #[test]
    fn parallel_workers_respect_guc_and_temp_tables() {
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("0")), 4, Persistence::Permanent), 0);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("2")), 4, Persistence::Permanent), 2);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("4")), 4, Persistence::Permanent), 4);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("4")), 2, Persistence::Permanent), 2);
        assert_eq!(clamp_parallel_workers(&MaintGuc(None), 4, Persistence::Permanent), 2);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("4")), 0, Persistence::Permanent), 0);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("4")), 4, Persistence::Temp), 0);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("-1")), 4, Persistence::Permanent), 0);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("2")), -3, Persistence::Permanent), 0);
        assert_eq!(clamp_parallel_workers(&MaintGuc(Some("2")), 3, Persistence::Unlogged), 2);
    }
}
