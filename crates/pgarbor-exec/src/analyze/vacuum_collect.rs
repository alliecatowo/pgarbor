//! Row collection, rewrite, reporting, and BRIN summarization helpers for `vacuum_rel`.
use pgarbor_catalog::model::stats::{IndexStats, RelationStats};
use pgarbor_catalog::model::IndexMethod;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundVacuum, IndexCleanup};

use super::super::sizes;
use super::super::{
    analyze_rows, column_specs, default_statistics_target, index_stats, info, own_rows,
    sample_size, tree_rows, IndexSize, Scope, VacuumWork,
};
use crate::context::ExecContext;
use crate::heap_space::{Cleanup, Vacuumed};
use crate::index_method::brin;
use crate::row_order::{self, UsedSlots};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

/// The part of VACUUM FULL that queries can see: the rows get new positions (`ctid`). The lock may have
/// been waited for, so the rows are those of the latest commit, not of the statement's snapshot.
pub(super) fn rewrite(cx: &mut ExecContext, oid: Oid) -> Result<()> {
    let prior = cx.txn.begin_latest_read()?;
    let mut rt = Runtime::default();
    let done = crate::rowstore::renumber_rows(&mut Executor::new(&mut rt, cx), oid, None);
    if let Some(prior) = prior {
        cx.txn.end_latest_read(prior);
    }
    done
}

/// Parameters for [`analyze_report`].
pub(super) struct AnalyzeReport<'a> {
    pub(super) database: &'a str,
    pub(super) schema: &'a str,
    pub(super) name: &'a str,
    pub(super) rows: f64,
    pub(super) dead_rows: u64,
    pub(super) pages: i32,
    pub(super) started: std::time::Instant,
}

/// The INFO lines that end PG `ANALYZE VERBOSE` of one table (analyze.c `acquire_sample_rows` and
/// `do_analyze_rel`). Every page is read, and there are no shared buffers or WAL records to count.
pub(super) fn analyze_report(cx: &mut ExecContext, report: AnalyzeReport<'_>) {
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
pub(super) enum SpaceChange {
    None,
    /// With the slots new rows can fill, if VACUUM could tell.
    Vacuumed(Box<Vacuumed>, Vec<IndexSize>, Option<row_order::Room>),
    /// New storage for the table and these indexes.
    Rewritten(Vec<Oid>),
}

pub(super) struct Collected {
    pub(super) stats: RelationStats,
    /// Of the TOAST table, when VACUUM cleaned it.
    pub(super) toast: Option<RelationStats>,
    pub(super) dead_rows: u64,
    pub(super) space: SpaceChange,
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
pub(super) fn collect(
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

/// `brinvacuumcleanup`: summarizing the ranges of BRIN indexes that need it.
pub(super) fn summarize_brin(cx: &mut ExecContext, table: Oid) -> Result<()> {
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
