//! Relation-level `VACUUM` and `ANALYZE` execution (PG `vacuum_rel`, `do_analyze_rel`).
use pgarbor_catalog::model::{ObjKind, RelKind};
use pgarbor_catalog::persist::keys::object_key;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::BoundVacuum;

#[path = "vacuum_collect.rs"]
mod vacuum_collect;

use self::vacuum_collect::{
    analyze_report, collect, rewrite, summarize_brin, AnalyzeReport, Collected, SpaceChange,
};
use super::foreign;
use super::freeze;
use super::store;
use super::{check_columns, info, is_permitted, lock_skipped, verb, warning, VacuumWork};
use crate::context::ExecContext;
use crate::error;
use crate::row_order;
use crate::tabledesc;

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
