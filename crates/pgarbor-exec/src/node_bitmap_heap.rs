//! Bitmap heap scan execution node (split from `node_bitmap.rs`).
use std::ops::Bound;

use pgarbor_common::RowHeader;
use pgarbor_core::overlay::ReadView;
use pgarbor_plan::plan::{BitmapHeapScan, NodeKind};
use pgarbor_sql::ir::BoundExpr;

use super::*;
use crate::eval::{eval_opt_qual, eval_qual};
use crate::node_scan::{lock_scan_relation, needed_mask, require_scannable};
use crate::perm;
use crate::row_order::has_moved_rows;
use crate::rowstore::{get_row_for_query, SCAN_BATCH};
use crate::runtime::RowPosition;
use crate::txn::kv_scan_vec;

struct BitmapHeapSource {
    /// Where the rows fetched are counted.
    reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// Row id of the row fetched last.
    last: Option<u64>,
    /// The search gives rows PostgreSQL's would not: a SERIALIZABLE transaction has read only those that pass
    /// the recheck.
    finds_extra: bool,
    td: Rc<TableDesc>,
    source: Box<dyn RowSource>,
    recheck: Vec<BoundExpr>,
    filter: Option<BoundExpr>,
    with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    system: Vec<i16>,
    needed: Option<Vec<bool>>,
    /// Rows of the current range.
    cursor: HeapCursor,
    /// Whether the rows of the current range need `recheck`; `None` = no current range.
    current: Option<bool>,
    /// Current span being scanned, and whether `cursor.next_version` yielded a visible row in it.
    cur_span: Option<Span>,
    span_visited: bool,
    /// Whether this pass has looked for rows that are not where their row id is.
    started: bool,
    /// With such rows: every row of the bitmap by the position its index entries have (PG `ctid` order),
    /// and whether it needs `recheck`.
    placed: Option<std::vec::IntoIter<(u64, bool)>>,
    locked: bool,
    done: bool,
    /// Rows the filter removed (EXPLAIN ANALYZE).
    removed: u64,
    /// Rows the recheck removed, and heap pages visited, over all passes (EXPLAIN ANALYZE).
    rechecked: u64,
    blocks: u64,
    /// The last page counted in `blocks`.
    block: Option<u64>,
    /// Rows a page of the table holds in PostgreSQL's layout, by the typical width of its columns.
    counter: u32,
    /// In a participant of a parallel plan: which bitmap rows are its own.
    claim: Option<crate::node_gather::Claim>,
}

impl BitmapHeapSource {
    /// Move to the next range of the bitmap; `None` at its end.
    fn next_range(&mut self, ex: &mut Executor) -> Result<Option<bool>> {
        let Some(row) = ex.tracked(|ex| self.source.next(ex))? else { return Ok(None) };
        let span = row_span(&row)?;
        self.cursor.seek(span.lo, span.hi);
        self.cur_span = Some(span);
        self.span_visited = false;
        Ok(Some(span.recheck))
    }

    /// The rows of the whole bitmap in the order of a PostgreSQL bitmap, which holds the `ctid` of index
    /// entries: a chain of heap-only updates stays where its first version was.
    fn place_rows(&mut self, ex: &mut Executor) -> Result<Vec<(u64, bool)>> {
        let mut rows = Vec::new();
        while let Some(recheck) = self.next_range(ex)? {
            while let Some((rowid, version)) = self.cursor.next_place(ex)? {
                ex.tick(&mut self.counter)?;
                rows.push((version.root, rowid, recheck));
            }
        }
        rows.sort_unstable();
        Ok(rows.into_iter().map(|(_, rowid, recheck)| (rowid, recheck)).collect())
    }

    /// The next row of the bitmap, and whether it needs `recheck`.
    fn next_row(&mut self, ex: &mut Executor) -> Result<Option<(u64, RowHeader, Row, bool)>> {
        if !std::mem::replace(&mut self.started, true) && has_moved_rows(ex, self.td.oid)? {
            self.placed = Some(self.place_rows(ex)?.into_iter());
        }
        loop {
            ex.tick(&mut self.counter)?;
            if let Some(placed) = &mut self.placed {
                let Some((rowid, recheck)) = placed.next() else { return Ok(None) };
                let pages = crate::stat_counts::mark_pages();
                let found = get_row_for_query(ex, &self.td, rowid)?;
                pages.count(&self.reads, Some(&self.td));
                let Some((version, row)) = found else { continue };
                crate::stat_counts::add(&self.reads, |c| &c.fetched);
                return Ok(Some((rowid, version, row, recheck)));
            }
            let recheck = match self.current {
                Some(recheck) => recheck,
                None => {
                    let Some(recheck) = self.next_range(ex)? else { return Ok(None) };
                    *self.current.insert(recheck)
                }
            };
            let pages = crate::stat_counts::mark_pages();
            let next = self.cursor.next_version(ex, &self.td, self.needed.as_deref())?;
            pages.count(&self.reads, Some(&self.td));
            match next {
                Some((rowid, version, row)) => {
                    self.span_visited = true;
                    crate::stat_counts::add(&self.reads, |c| &c.fetched);
                    return Ok(Some((rowid, version, row, recheck)));
                }
                None => {
                    if !self.span_visited
                        && let (Some(span), Some(view)) = (self.cur_span.take(), ex.cx.stmt.view.clone())
                    {
                        count_invisible_blocks(ex, &self.td, &view, span, &mut self.block, &mut self.blocks)?;
                    }
                    self.cur_span = None;
                    self.current = None;
                }
            }
        }
    }

    /// Next row of the bitmap that passes the recheck, or `None` at its end.
    fn next_match(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            let next = if self.finds_extra { ex.untracked(|ex| self.next_row(ex))? } else { self.next_row(ex)? };
            let Some((rowid, version, mut row, recheck)) = next else { return Ok(None) };
            if self.claim.as_mut().is_some_and(|c| !c.mine()) {
                continue;
            }
            self.last = Some(rowid);
            let block = Some(version.slot.saturating_sub(1) / pgarbor_common::page::ROWS_PER_BLOCK);
            if block != self.block {
                self.block = block;
                self.blocks += 1;
            }
            if self.with_rowid {
                row.push(pgarbor_types::tid::from_rowid(rowid)?);
            }
            ex.push_system_columns(&mut row, self.td.oid, &version, &self.system)?;
            crate::toast::add_stored_forms(ex, &mut row, &self.td, rowid, &self.system)?;
            if !recheck || passes(ex, &self.recheck, &row)? {
                if self.finds_extra {
                    ex.txn().note_read(&row_key(self.td.oid, rowid))?;
                }
                return Ok(Some(row));
            }
            self.rechecked += 1;
        }
    }
}

/// Count heap blocks visited for rows in `span` that were written after `view` opened and thus
/// skipped as invisible by `BitmapHeapScan`.
fn count_invisible_blocks(
    ex: &mut Executor,
    td: &TableDesc,
    view: &ReadView,
    span: Span,
    last_block: &mut Option<u64>,
    blocks: &mut u64,
) -> Result<()> {
    let end = row_key(td.oid, span.hi);
    let mut lower = Bound::Included(row_key(td.oid, span.lo).to_vec());
    loop {
        let batch = kv_scan_vec(&*ex.cx.txn, lower.as_ref().map(Vec::as_slice), Bound::Included(&end), SCAN_BATCH)?;
        let short = batch.len() < SCAN_BATCH;
        let last_key = batch.last().map(|(k, _)| k.clone());
        for (k, v) in batch {
            if !view.written(&k) || k.len() < 12 {
                continue;
            }
            let rowid_bytes: [u8; 8] = k[4..12].try_into().map_err(|_| PgError::internal("short row key"))?;
            let rowid = u64::from_be_bytes(rowid_bytes);
            let (header, _) = RowHeader::split(rowid, &v)?;
            let block = Some(header.slot.saturating_sub(1) / pgarbor_common::page::ROWS_PER_BLOCK);
            if block != *last_block {
                *last_block = block;
                *blocks += 1;
            }
        }
        if short {
            break;
        }
        match last_key {
            Some(k) => lower = Bound::Excluded(k),
            None => break,
        }
    }
    Ok(())
}

pub(crate) fn passes(ex: &mut Executor, conds: &[BoundExpr], row: &[Datum]) -> Result<bool> {
    for c in conds {
        if !eval_qual(ex, c, row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl RowSource for BitmapHeapSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        if !self.locked {
            lock_scan_relation(ex, self.td.oid, &self.td.name)?;
            self.locked = true;
            self.reads = crate::stat_counts::reads(ex, self.td.oid);
        }
        while let Some(row) = self.next_match(ex)? {
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
            self.removed += 1;
        }
        self.done = true;
        self.last = None;
        Ok(None)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            removed_by_recheck: Some(self.rechecked),
            heap_blocks: Some(self.blocks),
            ..ScanCounters::default()
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.current = None;
        self.cur_span = None;
        self.span_visited = false;
        self.started = false;
        self.placed = None;
        self.block = None;
        self.locked = false;
        self.done = false;
        self.source.rescan(ex, params)
    }
}

/// Whether an index search below `source` gives rows PostgreSQL's would not.
fn finds_extra(td: &TableDesc, source: &PlanNode) -> bool {
    match &source.kind {
        NodeKind::BitmapIndexScan(n) => {
            td.indexes.iter().any(|i| i.oid == n.index.oid && index_method::serializable::reads_every_entry(i))
        }
        _ => source.children().into_iter().any(|c| finds_extra(td, c)),
    }
}

pub fn build_bitmap_heap_scan(node: &PlanNode, n: &BitmapHeapScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    let td = b.table_desc(n.table.oid)?;
    let source = b.child(&n.source)?;
    let claim = b.participant.as_ref().and_then(|p| p.share(node)).map(crate::node_gather::Claim::new);
    Ok(Box::new(BitmapHeapSource {
        last: None,
        source,
        recheck: n.recheck.clone(),
        filter: n.filter.clone(),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        needed: needed_mask(&n.needed),
        cursor: HeapCursor::for_query(n.table.oid),
        finds_extra: finds_extra(&td, &n.source),
        td,
        current: None,
        cur_span: None,
        span_visited: false,
        started: false,
        placed: None,
        locked: false,
        done: false,
        removed: 0,
        rechecked: 0,
        reads: None,
        blocks: 0,
        block: None,
        counter: 0,
        claim,
    }))
}
