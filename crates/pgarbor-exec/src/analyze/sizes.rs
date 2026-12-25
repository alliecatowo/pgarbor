//! `pg_class.relpages` / `reltuples` / `relallvisible` changes made by commands other than VACUUM and
//! ANALYZE: index builds (PG `index_update_stats`) and new storage (PG `RelationSetNewRelfilenumber`,
//! `swap_relation_files`).
//!
//! The estimates live in the catalog, so writing them needs the catalog lock. A caller that does not
//! hold it yet must take it before it writes any row: only then can the statement start again after a
//! concurrent catalog change.
use pgarbor_catalog::model::stats::{index_pages, IndexStats, RelationStats};
use pgarbor_catalog::model::{IndexMethod, RelKind};
use pgarbor_common::{Oid, Result};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::physical::value_size;
use pgarbor_types::Datum;

use super::store::{change, latest};
use super::{heap_count, index_stats, own_rows, slot, vacuum_relation, Scope, VacuumWork};
pub(crate) use super::heap_count::HeapCount;

pub(crate) fn heap_count_wanted(cx: &ExecContext, table: Oid) -> bool {
    heap_count::wanted(cx, table)
}

pub(crate) fn heap_count_raw_spec(
    cx: &ExecContext,
    table: Oid,
    td: &TableDesc,
) -> Result<Option<crate::index_build::RawHeapSpec>> {
    heap_count::raw_spec(cx, table, td)
}

pub(crate) fn heap_count_finish(
    cx: &ExecContext,
    table: Oid,
    pages: u32,
    tuples: u64,
    all_visible: u32,
) -> Result<Option<HeapCount>> {
    heap_count::finish(cx, table, pages, tuples, all_visible)
}
use crate::context::ExecContext;
use crate::heap_space;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, IndexDesc, TableDesc};
use crate::error;

/// Rows read to estimate the width of an index entry.
const WIDTH_SAMPLE: usize = 300;

/// An index that was just filled.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BuiltIndex {
    pub index: Oid,
    pub method: IndexMethod,
    pub entries: u64,
    /// Average bytes of the key and INCLUDE columns.
    pub key_size: usize,
    /// The pages of a btree that merges equal keys.
    pub dedup_pages: Option<u32>,
}

/// Whether the statement created the index or gave an existing one new storage. PG leaves a rebuilt
/// index without entries at "never counted" (0 pages, -1 rows); a new one has its first pages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Origin {
    Created,
    Rebuilt,
}

/// Sums entry widths of one index over its first rows.
#[derive(Default)]
pub(crate) struct KeyWidth {
    entries: usize,
    bytes: usize,
}

impl KeyWidth {
    pub(crate) fn full(&self) -> bool {
        self.entries >= WIDTH_SAMPLE
    }

    /// Count one entry, given the values of its key columns followed by its INCLUDE columns.
    pub(crate) fn add<'a>(&mut self, ex: &mut Executor, idx: &IndexDesc, values: impl Iterator<Item = &'a Datum>) -> Result<()> {
        self.entries += 1;
        for (key, value) in idx.keys.iter().chain(&idx.include).zip(values) {
            if !value.is_null() {
                self.bytes += value_size(&ex.se().env, key.ty.oid, value)?;
            }
        }
        Ok(())
    }

    pub(crate) fn average(&self) -> usize {
        self.bytes / self.entries.max(1)
    }
}

/// The average width of an entry of an index whose build does not hand over its key values. Index
/// expressions and predicates are not run again, as their functions may have effects: an expression
/// counts as its type's length, or PostgreSQL's 32-byte guess for a variable one.
pub(crate) fn key_size(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<usize> {
    let mut cursor = HeapCursor::new(td.oid);
    let mut width = KeyWidth::default();
    let mut expressions = 0;
    for key in idx.keys.iter().filter(|k| k.expr.is_some()) {
        let len = TypeEnv::type_info(&ex.se().env, key.ty.oid).map_or(-1, |t| t.len);
        expressions += usize::try_from(len).ok().filter(|l| *l > 0).unwrap_or(32);
    }
    while !width.full() {
        let Some((_, row)) = cursor.next(ex, td, None)? else { break };
        let values: Vec<Datum> = idx
            .keys
            .iter()
            .chain(&idx.include)
            .map(|key| match (&key.expr, key.column) {
                (None, Some(attnum)) => slot(&row, attnum),
                _ => Datum::Null,
            })
            .collect();
        width.add(ex, idx, values.iter())?;
    }
    Ok(width.average() + expressions)
}

fn put_index(stats: &mut RelationStats, index: Oid, pages: i32, tuples: f32) {
    match stats.indexes.iter_mut().find(|i| i.index == index) {
        Some(i) => (i.pages, i.tuples) = (pages, tuples),
        None => stats.indexes.push(IndexStats { index, pages, tuples, columns: Vec::new() }),
    }
}

fn put_built(stats: &mut RelationStats, b: &BuiltIndex, origin: Origin) {
    // A BRIN index always summarizes the first range.
    let entries = if b.method == IndexMethod::Brin { b.entries.max(1) } else { b.entries };
    match (entries, origin) {
        (0, Origin::Rebuilt) => put_index(stats, b.index, 0, -1.0),
        // What `pg_class` shows for an index without a record.
        (0, Origin::Created) => stats.indexes.retain(|i| i.index != b.index),
        _ => {
            let pages = b.dedup_pages
                .and_then(|p| i32::try_from(p).ok())
                .unwrap_or_else(|| index_pages(b.method, entries, b.key_size));
            put_index(stats, b.index, pages, entries as f32);
        }
    }
}

fn forget_table_size(stats: &mut RelationStats) {
    (stats.pages, stats.tuples, stats.all_visible, stats.visible_below) = (0, -1.0, 0, 0);
    stats.counted_at = None;
}

/// Indexes of `table` were built. The table's own estimates are written too, unless autovacuum leaves
/// it alone ([`super::heap_count`]).
pub(crate) fn record_builds(cx: &mut ExecContext, table: Oid, built: &[BuiltIndex], origin: Origin) -> Result<()> {
    record_builds_counted(cx, table, built, origin, None)
}

/// [`record_builds`] accepting an already-counted [`super::heap_count::HeapCount`] from the index
/// build pass (`Some(h)` avoids rescanning the heap; `None` counts it here).
pub(crate) fn record_builds_counted(
    cx: &mut ExecContext,
    table: Oid,
    built: &[BuiltIndex],
    origin: Origin,
    precomputed: Option<Option<super::heap_count::HeapCount>>,
) -> Result<()> {
    let heap = match precomputed {
        Some(h) => h,
        None => super::heap_count::count(cx, table)?,
    };
    change(cx, table, |s| {
        built.iter().for_each(|b| put_built(s, b, origin));
        super::heap_count::put(s, heap);
    })?;
    let missing = heap_space::dead_entries(cx, table)?;
    built.iter().try_for_each(|b| {
        // A btree keeps the pages of its build until it is built again.
        let pages = match b.method {
            IndexMethod::Brin => 0,
            _ if b.entries == 0 => 0,
            _ => b.dedup_pages.unwrap_or_else(|| u32::try_from(index_pages(b.method, b.entries, b.key_size)).unwrap_or(0)),
        };
        heap_space::index_built(cx, b.index, pages, missing)
    })
}

/// ALTER TABLE gave `table` new storage, whose rows were not counted, and rebuilt its indexes.
pub(crate) fn record_rewrite(cx: &mut ExecContext, table: Oid, built: &[BuiltIndex]) -> Result<()> {
    // Rebuilding the indexes counts the new storage again; without one, nothing does.
    let heap = if built.is_empty() { None } else { super::heap_count::count(cx, table)? };
    change(cx, table, |s| {
        forget_table_size(s);
        built.iter().for_each(|b| put_built(s, b, Origin::Rebuilt));
        super::heap_count::put(s, heap);
    })?;
    heap_space::forget(cx, table, false)
}

/// REFRESH MATERIALIZED VIEW replaced the storage of `relation`. `built` holds what was counted by
/// the indexes built from the finished rows; the others were filled row by row and are measured here.
pub(crate) fn record_refresh(cx: &mut ExecContext, relation: Oid, built: &[BuiltIndex]) -> Result<()> {
    let owner = cx.se.env.snapshot().relation(relation).ok_or_else(|| error::relation_vanished(relation))?.owner;
    let indexes = crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
        let mut td = tabledesc::build_table_desc(&cx.se, relation)?;
        td.indexes.retain(|i| built.iter().all(|b| b.index != i.oid));
        if td.indexes.is_empty() {
            return Ok(Vec::new());
        }
        let own = {
            let mut rt = Runtime::default();
            own_rows(&mut Executor::new(&mut rt, cx), &td, Scope::Rebuilt.want(&td), None)?
        };
        let mut indexes = index_stats(cx, &td, &own, None, Scope::Rebuilt)?.0;
        as_rebuilt(&td, own.pages, &mut indexes);
        Ok(indexes)
    })?;
    let indexed = !indexes.is_empty() || !built.is_empty();
    let heap = if indexed { super::heap_count::count(cx, relation)? } else { None };
    change(cx, relation, |s| {
        forget_table_size(s);
        indexes.iter().for_each(|i| put_index(s, i.index, i.pages, i.tuples));
        built.iter().for_each(|b| put_built(s, b, Origin::Rebuilt));
        super::heap_count::put(s, heap);
    })
}

/// Turn estimates counted from the rows into what a rebuild of the indexes records.
pub(super) fn as_rebuilt(td: &TableDesc, heap_pages: u32, indexes: &mut [IndexStats]) {
    for i in indexes {
        match td.index(i.index).map(|d| (d, d.method)) {
            Some((d, IndexMethod::Brin)) => i.tuples = crate::index_method::brin::range_count(d, heap_pages) as f32,
            _ if i.tuples == 0.0 => (i.pages, i.tuples) = (0, -1.0),
            _ => {}
        }
    }
}

/// Whether [`before_truncate`] has anything to change for `tables`.
pub(crate) fn kept_for_truncate(cx: &mut ExecContext, tables: &[Oid]) -> Result<bool> {
    let snap = cx.se.env.snapshot().clone();
    for &table in tables {
        if let Some(toast) = snap.relation(table).and_then(|r| r.toast.as_ref()) {
            if latest(cx, toast.table)?.is_some() {
                return Ok(true);
            }
        }
        let storage = snap.relation(table).is_some_and(|r| r.kind == RelKind::Table);
        if storage && (!snap.indexes_of(table).is_empty() || latest(cx, table)?.is_some()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// TRUNCATE is about to give `tables` and their indexes new storage. A table with neither recorded
/// sizes nor indexes has nothing to forget, and is left alone.
pub(crate) fn before_truncate(cx: &mut ExecContext, tables: &[Oid]) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    for &table in tables {
        if let Some(toast) = snap.relation(table).and_then(|r| r.toast.as_ref()) {
            if latest(cx, toast.table)?.is_some() {
                change(cx, toast.table, |s| {
                    forget_table_size(s);
                    put_index(s, toast.index, 0, -1.0);
                })?;
            }
        }
        let storage = snap.relation(table).is_some_and(|r| r.kind == RelKind::Table);
        if !storage || (snap.indexes_of(table).is_empty() && latest(cx, table)?.is_none()) {
            continue;
        }
        let empty: Vec<BuiltIndex> = snap
            .indexes_of(table)
            .iter()
            .map(|i| BuiltIndex { index: i.oid, method: i.method, entries: 0, key_size: 0, dedup_pages: None })
            .collect();
        change(cx, table, |s| {
            forget_table_size(s);
            empty.iter().for_each(|b| put_built(s, b, Origin::Rebuilt));
        })?;
    }
    Ok(())
}

/// CLUSTER rewrites the table and its indexes like VACUUM FULL, under the same lock, and counts the rows.
pub(crate) fn cluster(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let full = pgarbor_sql::ir::BoundVacuum {
        vacuum: true,
        analyze: false,
        full: true,
        skip_locked: false,
        only_database_stats: false,
        freeze: false,
        skip_database_stats: true,
        process_main: true,
        process_toast: true,
        truncate: None,
        index_cleanup: None,
        parallel_workers: 0,
        verbose: None,
        targets: Vec::new(),
    };
    vacuum_relation(cx, &full, &VacuumWork { relation: table, named: None, columns: Vec::new(), inherited: false, toast: None })
}
