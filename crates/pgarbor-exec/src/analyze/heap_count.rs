//! What an index build records about its table (PG `index_update_stats`): `relpages`, `reltuples` and
//! `relallvisible`. As PostgreSQL does, only while autovacuum is active for the table. With it off, what
//! is recorded may have been restored from a dump and is left alone.
use pgarbor_catalog::model::stats::{RelationStats, RowsWritten};
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, Result};

use super::own_rows;
use crate::context::ExecContext;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc;

#[derive(Clone, Copy, Debug)]
pub(super) struct HeapCount {
    pages: i32,
    tuples: f32,
    all_visible: i32,
    counted_at: Option<RowsWritten>,
}

/// Count the rows of `table`; None when its estimates are to stay as they are.
pub(super) fn count(cx: &mut ExecContext, table: Oid) -> Result<Option<HeapCount>> {
    // PG `AutoVacuumingActive`, then the table's own option.
    if !cx.se.guc.get_bool("autovacuum") || !cx.se.guc.get_bool("track_counts") {
        return Ok(None);
    }
    let snap = cx.se.env.snapshot().clone();
    let Some(rel) = snap.relation(table) else { return Ok(None) };
    if !matches!(rel.kind, RelKind::Table | RelKind::MatView) {
        return Ok(None);
    }
    let enabled = rel.options.iter().find_map(|o| o.strip_prefix("autovacuum_enabled="));
    if enabled.and_then(pgarbor_catalog::index_am::parse_bool_option) == Some(false) {
        return Ok(None);
    }
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    let own = {
        let mut rt = Runtime::default();
        own_rows(&mut Executor::new(&mut rt, cx), &td, 0, None)?
    };
    // A table never counted that has no rows stays never counted.
    if own.total == 0 && super::store::latest(cx, table)?.is_none_or(|s| s.tuples < 0.0) {
        return Ok(None);
    }
    Ok(Some(HeapCount {
        pages: i32::try_from(own.pages).unwrap_or(i32::MAX),
        tuples: own.total as f32,
        all_visible: own.space.as_ref().map_or(0, |s| i32::try_from(s.visible_pages()).unwrap_or(i32::MAX)),
        counted_at: cx.txn.rows_written(table)?,
    }))
}

pub(super) fn put(stats: &mut RelationStats, heap: Option<HeapCount>) {
    if let Some(h) = heap {
        (stats.pages, stats.tuples, stats.all_visible, stats.all_frozen) = (h.pages, h.tuples, h.all_visible, 0);
        stats.counted_at = h.counted_at;
    }
}
