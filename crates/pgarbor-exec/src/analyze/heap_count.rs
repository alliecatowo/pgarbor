//! What an index build records about its table (PG `index_update_stats`): `relpages`, `reltuples` and
//! `relallvisible`. As PostgreSQL does, only while autovacuum is active for the table. With it off, what
//! is recorded may have been restored from a dump and is left alone.
use pgarbor_catalog::model::stats::{RelationStats, RowsWritten};
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::vrel;
use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{Oid, Result};
use pgarbor_types::physical::PAGE_SIZE;
use pgarbor_types::TypeEnv;

use super::own_rows;
use crate::context::ExecContext;
use crate::heap_space;
use crate::index_build::{self, RawHeapSpec};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

#[derive(Clone, Copy, Debug)]
pub(crate) struct HeapCount {
    pages: i32,
    tuples: f32,
    all_visible: i32,
    counted_at: Option<RowsWritten>,
}

/// Whether `table`'s `pg_class` size estimates should be updated on an index build
/// (PG `AutoVacuumingActive`, then the table's own `autovacuum_enabled` option).
pub(crate) fn wanted(cx: &ExecContext, table: Oid) -> bool {
    if !cx.se.guc.get_bool("autovacuum") || !cx.se.guc.get_bool("track_counts") {
        return false;
    }
    let snap = cx.se.env.snapshot();
    let Some(rel) = snap.relation(table) else { return false };
    if !matches!(rel.kind, RelKind::Table | RelKind::MatView) {
        return false;
    }
    let enabled = rel.options.iter().find_map(|o| o.strip_prefix("autovacuum_enabled="));
    enabled.and_then(pgarbor_catalog::index_am::parse_bool_option) != Some(false)
}

/// Build a [`RawHeapSpec`] if `table` qualifies for zero-allocation raw `(pages, tuples)` counting
/// (no `SpaceMap`, no `DeadRows`, `visible_below == 0`, no virtual catalog rows, simple scalar
/// non-dropped columns without fast-default missing values).
pub(crate) fn raw_spec(cx: &ExecContext, table: Oid, td: &TableDesc) -> Result<Option<RawHeapSpec>> {
    if !wanted(cx, table) || vrel::lookup(table).is_some() {
        return Ok(None);
    }
    let snap = cx.se.env.snapshot().clone();
    let Some(rel) = snap.relation(table) else { return Ok(None) };
    if snap.relation_stats(table).is_some_and(|s| s.visible_below != 0) {
        return Ok(None);
    }
    if heap_space::has_records(cx, table)? {
        return Ok(None);
    }
    let mut col_types = Vec::with_capacity(td.cols.len());
    let mut col_storage = Vec::with_capacity(td.cols.len());
    for col in &td.cols {
        if col.dropped || col.missing.is_some() || !index_build::supports_raw_heap_count(col.ty.oid) {
            return Ok(None);
        }
        let default_storage = cx.se.env.type_info(col.ty.oid).map_or(b'x', |t| t.storage);
        col_types.push(col.ty.oid);
        col_storage.push(col.storage.unwrap_or(default_storage));
    }
    let fillfactor: u32 = rel
        .options
        .iter()
        .find_map(|o| o.strip_prefix("fillfactor="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let reserve = PAGE_SIZE * (100 - fillfactor.min(100) as usize) / 100;
    let high_water = cx.txn.rows_written(table)?.map_or(0, |w| {
        w.versions
            .checked_sub(1)
            .map_or(0, |index| u32::try_from(index / ROWS_PER_BLOCK + 1).unwrap_or(u32::MAX))
    });
    Ok(Some(RawHeapSpec { reserve, high_water, col_types, col_storage }))
}

/// Finalize pre-counted `(pages, tuples, all_visible)` into an optional [`HeapCount`].
pub(crate) fn finish(
    cx: &ExecContext,
    table: Oid,
    pages: u32,
    tuples: u64,
    all_visible: u32,
) -> Result<Option<HeapCount>> {
    // A table never counted that has no rows stays never counted.
    if tuples == 0 && super::store::latest(cx, table)?.is_none_or(|s| s.tuples < 0.0) {
        return Ok(None);
    }
    Ok(Some(HeapCount {
        pages: i32::try_from(pages).unwrap_or(i32::MAX),
        tuples: tuples as f32,
        all_visible: i32::try_from(all_visible).unwrap_or(i32::MAX),
        counted_at: cx.txn.rows_written(table)?,
    }))
}

/// Count the rows of `table`; None when its estimates are to stay as they are.
pub(super) fn count(cx: &mut ExecContext, table: Oid) -> Result<Option<HeapCount>> {
    if !wanted(cx, table) {
        return Ok(None);
    }
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    if let Some(spec) = raw_spec(cx, table, &td)? {
        let mut rt = Runtime::default();
        if let Some((pages, tuples)) = index_build::count_heap_raw(&mut Executor::new(&mut rt, cx), &td, spec)? {
            return finish(cx, table, pages, tuples, 0);
        }
    }
    let own = {
        let mut rt = Runtime::default();
        own_rows(&mut Executor::new(&mut rt, cx), &td, 0, None)?
    };
    let all_visible = own.space.as_ref().map_or(0, |s| s.visible_pages());
    finish(cx, table, own.pages, own.total as u64, all_visible)
}

pub(super) fn put(stats: &mut RelationStats, heap: Option<HeapCount>) {
    if let Some(h) = heap {
        (stats.pages, stats.tuples, stats.all_visible, stats.all_frozen) = (h.pages, h.tuples, h.all_visible, 0);
        stats.counted_at = h.counted_at;
    }
}
