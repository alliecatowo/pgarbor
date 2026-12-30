use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use pgarbor_catalog::model::Persistence;
use pgarbor_common::{Oid, PgError, Result, RowHeader};
use pgarbor_plan::plan::{PlanNode, SeqScan, TidSearch, TidTest};
use pgarbor_sql::ir::{BoundExpr, ExprKind as IrKind};
use pgarbor_types::{tid, Datum};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_qual};
use crate::local_buffers::TempPin;
use crate::perm;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Row, RowPosition, RowSource, Trail};
use crate::tabledesc::TableDesc;
use crate::tablesample::Sampler;

use super::{lock_scan_relation, needed_mask, require_scannable};

// ---------------------------------------------------------------------------------------------
// SeqScan
// ---------------------------------------------------------------------------------------------

struct SeqScanSource {
    /// Which rows to look up by ctid instead of reading all.
    tid: Option<Rc<TidSearch>>,
    /// The look-up is made, or the start of the range found.
    started: bool,
    /// Row ids still to return, if a look-up found them.
    found: Option<VecDeque<u64>>,
    /// Row id of the row returned last.
    last: Option<u64>,
    relid: Oid,
    table_name: String,
    td: Rc<TableDesc>,
    filter: Option<BoundExpr>,
    with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    system: Vec<i16>,
    needed: Option<Vec<bool>>,
    sample: Option<Sampler>,
    /// Of a temporary table: the page the scan is on.
    pin: Option<TempPin>,
    cursor: HeapCursor,
    locked: bool,
    done: bool,
    counter: u32,
    /// Rows rejected by `filter` (EXPLAIN ANALYZE `Rows Removed by Filter`).
    removed: u64,
    /// Cached scan flags to avoid re-scanning `needed` / `renamed_labels` per row.
    need_version: bool,
    need_tuple: bool,
    /// When `needed` selects exactly one live column and `!need_version`, enable the zero-copy
    /// single-scalar batch fast path.
    single_col: Option<usize>,
    /// True when no tid/sample/pin/rowid/system/filter/trail handling is active on this scan.
    plain_fast: bool,
    /// Where the rows read are counted for the cumulative statistics.
    reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// Batched `returned` increments flushed to `reads` on EOF, rescan, or drop.
    returned_pending: i64,
    /// Total pages (hit + read) counted during this scan pass.
    pages_counted: u64,
    /// Cold pages consumed from a prior rewrite (tablespace move / VACUUM FULL) for this scan.
    cold_pages: u64,
    /// The row ids read so far, when the scan also goes backwards.
    trail: Option<Trail<u64>>,
}

impl Drop for SeqScanSource {
    fn drop(&mut self) {
        self.flush_returned();
    }
}

impl SeqScanSource {
    #[inline]
    fn flush_returned(&mut self) {
        if self.returned_pending != 0 {
            if let Some(counter) = &self.reads {
                counter.returned.fetch_add(self.returned_pending, std::sync::atomic::Ordering::Relaxed);
            }
            self.returned_pending = 0;
        }
    }

    /// The row the scan makes of a stored one, unless its filter rejects that.
    #[inline]
    fn output_into(&mut self, ex: &mut Executor, rowid: u64, version: &RowHeader, row: &mut Row) -> Result<bool> {
        if let Some(pin) = &mut self.pin {
            pin.move_to(rowid)?;
        }
        if self.with_rowid {
            row.push(tid::from_rowid(rowid)?);
        }
        if !self.system.is_empty() {
            ex.push_system_columns(row, self.td.oid, version, &self.system)?;
            crate::toast::add_stored_forms(ex, row, &self.td, rowid, &self.system)?;
        }
        if let Some(filter) = &self.filter {
            if eval_qual(ex, filter, row)? {
                self.last = Some(rowid);
                return Ok(true);
            }
            self.removed += 1;
            return Ok(false);
        }
        self.last = Some(rowid);
        Ok(true)
    }

    /// [`Self::output_into`] of a row the scan has read before.
    fn output_again_into(&mut self, ex: &mut Executor, rowid: u64, row: &mut Row) -> Result<bool> {
        ex.tick(&mut self.counter)?;
        match rowstore::get_row_for_query_into(ex, &self.td, rowid, row)? {
            Some(version) => self.output_into(ex, rowid, &version, row),
            None => Ok(false),
        }
    }
}

impl RowSource for SeqScanSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn read_both_ways(&mut self) -> bool {
        // PG: a sample is only read forward.
        if self.sample.is_none() && self.trail.is_none() {
            self.trail = Some(Trail::new());
        }
        self.trail.is_some()
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.last = None;
        let mut row = Row::new();
        while let Some(rowid) = self.trail.as_mut().and_then(Trail::prev) {
            if self.output_again_into(ex, rowid, &mut row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let mut row = Row::new();
        if self.next_into(ex, &mut row)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn fold_plain_scalar(
        &mut self,
        ex: &mut Executor,
        col: Option<usize>,
        f: &mut dyn FnMut(u8, u64) -> Result<bool>,
    ) -> Result<Option<(u64, bool)>> {
        if !self.plain_fast || self.trail.is_some() || self.need_version {
            return Ok(None);
        }
        if let Some(c) = col {
            if self.td.cols.get(c).is_none_or(|cd| cd.dropped) {
                return Ok(None);
            }
            if self.needed.as_deref().is_some_and(|flags| flags.get(c) != Some(&true)) {
                return Ok(None);
            }
        }
        if self.done {
            self.last = None;
            return Ok(Some((0, true)));
        }
        if !self.locked {
            // Skip locking/temp-pin setup here for temp tables: let `next_into` handle TempPin.
            if ex.se().env.snapshot().relation(self.relid).is_some_and(|r| r.persistence == Persistence::Temp) {
                return Ok(None);
            }
            lock_scan_relation(ex, self.relid, &self.table_name)?;
            self.locked = true;
            self.reads = crate::stat_counts::reads(ex, self.td.oid);
            crate::stat_counts::add(&self.reads, |c| &c.scans);
            if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                let pid = ex.cx.se.services.backend_pid();
                if let Some(stats) = ex.txn().stats()
                    && let Some(cold_pages) = stats.server().take_cold(stats.scope(), self.td.oid) {
                        self.cold_pages = cold_pages;
                        stats.server().record_io(
                            pid,
                            pgarbor_common::serverstats::IoContext::NormalRelation,
                            pgarbor_common::serverstats::ContextIo {
                                reads: cold_pages,
                                read_bytes: cold_pages.saturating_mul(8192),
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    }
            }
        } else if self.pin.is_some() {
            return Ok(None);
        }
        let before_io = pgarbor_common::iocounts::current();
        let before_pages = before_io.hits + before_io.local_hits + before_io.reads + before_io.local_reads;
        let pages = crate::stat_counts::mark_pages();
        let res = self.cursor.fold_plain_scalar(ex, &self.td, col, f)?;
        pages.count(&self.reads, Some(&self.td));
        let after_io = pgarbor_common::iocounts::current();
        let after_pages = after_io.hits + after_io.local_hits + after_io.reads + after_io.local_reads;
        self.pages_counted = self.pages_counted.saturating_add(after_pages.saturating_sub(before_pages));
        let Some((consumed, last_rowid, finished)) = res else {
            return Ok(None);
        };
        self.returned_pending += consumed as i64;
        if let Some(rowid) = last_rowid {
            self.last = Some(rowid);
        }
        if finished {
            if self.tid.is_none()
                && let Some(counter) = &self.reads {
                    if self.cold_pages > self.pages_counted {
                        let cold_extra = (self.cold_pages - self.pages_counted) as i64;
                        counter.blocks_fetched.fetch_add(cold_extra, std::sync::atomic::Ordering::Relaxed);
                    }
                    if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                        let relpages = ex
                            .se()
                            .env
                            .snapshot()
                            .relation_stats(self.td.oid)
                            .map_or(0, |s| s.pages.max(0) as u64);
                        let accounted = self.pages_counted.max(self.cold_pages);
                        if relpages > accounted {
                            let extra = (relpages - accounted) as i64;
                            counter.blocks_fetched.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                            counter.blocks_hit.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            self.flush_returned();
            self.done = true;
            self.last = None;
        }
        Ok(Some((consumed, finished)))
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        while let Some(rowid) = self.trail.as_mut().and_then(Trail::next) {
            if self.output_again_into(ex, rowid, out)? {
                return Ok(true);
            }
        }
        if self.done {
            self.last = None;
            self.trail.iter_mut().for_each(Trail::end);
            return Ok(false);
        }
        if !self.locked {
            lock_scan_relation(ex, self.relid, &self.table_name)?;
            self.locked = true;
            self.reads = crate::stat_counts::reads(ex, self.td.oid);
            crate::stat_counts::add(&self.reads, |c| &c.scans);
            let temporary = ex.se().env.snapshot().relation(self.relid).is_some_and(|r| r.persistence == Persistence::Temp);
            self.pin = temporary.then(|| TempPin::new(ex.cx, self.relid));
            if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                let pid = ex.cx.se.services.backend_pid();
                if let Some(stats) = ex.txn().stats()
                    && let Some(cold_pages) = stats.server().take_cold(stats.scope(), self.td.oid) {
                        self.cold_pages = cold_pages;
                        let ctx = if temporary {
                            pgarbor_common::serverstats::IoContext::NormalTempRelation
                        } else {
                            pgarbor_common::serverstats::IoContext::NormalRelation
                        };
                        stats.server().record_io(
                            pid,
                            ctx,
                            pgarbor_common::serverstats::ContextIo {
                                reads: cold_pages,
                                read_bytes: cold_pages.saturating_mul(8192),
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    }
            }
        }
        if let Some(sample) = &mut self.sample {
            sample.start(ex)?;
        }
        self.last = None;
        let tid = self.tid.clone();
        if let Some(search) = tid.as_ref().filter(|_| !self.started) {
            self.started = true;
            if !search.is_range() {
                self.found = Some(rows_with_ctid(ex, &self.td, search)?);
            } else if let Some((lo, hi)) = ctid_range(ex, search)? {
                // Rows without a version of their own yet are stored in the order of their ctids.
                if ex.txn().rows_moved(self.td.oid)? {
                    self.found = Some(rows_by_slot(ex, &self.td, &|slot| (lo..=hi).contains(&slot))?.into_values().collect());
                } else {
                    self.cursor.seek(lo, hi);
                }
            } else {
                self.done = true;
                self.trail.iter_mut().for_each(Trail::end);
                return Ok(false);
            }
        }
        loop {
            ex.tick(&mut self.counter)?;
            if self.plain_fast && self.pin.is_none() && self.trail.is_none() {
                if self.cursor.has_raw_buffered() {
                    let rowid = self.cursor.next_buffered_fast_into(&self.td, self.needed.as_deref(), self.need_version, out)?;
                    self.returned_pending += 1;
                    self.last = Some(rowid);
                    return Ok(true);
                }
                let before_io = pgarbor_common::iocounts::current();
                let before_pages = before_io.hits + before_io.local_hits + before_io.reads + before_io.local_reads;
                let pages = crate::stat_counts::mark_pages();
                let item = self.cursor.next_row_fast_into(
                    ex,
                    &self.td,
                    rowstore::FastScanOpts {
                        needed: self.needed.as_deref(),
                        need_version: self.need_version,
                        need_tuple: self.need_tuple,
                        single_col: self.single_col,
                    },
                    out,
                )?;
                pages.count(&self.reads, Some(&self.td));
                let after_io = pgarbor_common::iocounts::current();
                let after_pages = after_io.hits + after_io.local_hits + after_io.reads + after_io.local_reads;
                self.pages_counted = self.pages_counted.saturating_add(after_pages.saturating_sub(before_pages));
                if let Some(rowid) = item {
                    self.returned_pending += 1;
                    self.last = Some(rowid);
                    return Ok(true);
                }
                if self.tid.is_none()
                    && let Some(counter) = &self.reads {
                        if self.cold_pages > self.pages_counted {
                            let cold_extra = (self.cold_pages - self.pages_counted) as i64;
                            counter.blocks_fetched.fetch_add(cold_extra, std::sync::atomic::Ordering::Relaxed);
                        }
                        if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                            let relpages = ex
                                .se()
                                .env
                                .snapshot()
                                .relation_stats(self.td.oid)
                                .map_or(0, |s| s.pages.max(0) as u64);
                            let accounted = self.pages_counted.max(self.cold_pages);
                            if relpages > accounted {
                                let extra = (relpages - accounted) as i64;
                                counter.blocks_fetched.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                                counter.blocks_hit.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                self.flush_returned();
                self.done = true;
                return Ok(false);
            }
            let item = if self.found.is_none()
                && !self.sample.as_ref().is_some_and(Sampler::uses_block_sampling)
                && self.cursor.buffered_without_io()
            {
                self.cursor.next_for_scan_into(ex, &self.td, self.needed.as_deref(), out)?
            } else {
                let before_io = pgarbor_common::iocounts::current();
                let before_pages = before_io.hits + before_io.local_hits + before_io.reads + before_io.local_reads;
                let item = if let Some(sample) = self.sample.as_mut().filter(|s| s.uses_block_sampling()) {
                    let pages = crate::stat_counts::mark_pages();
                    let next = sample.next_block_row(ex, &self.td)?.map(|(rowid, version, row)| {
                        *out = row;
                        (rowid, version)
                    });
                    pages.count(&self.reads, Some(&self.td));
                    next
                } else {
                    let pages = crate::stat_counts::mark_pages();
                    let next = match &mut self.found {
                        Some(found) => match found.pop_front() {
                            Some(rowid) => match rowstore::get_row_for_query_into(ex, &self.td, rowid, out)? {
                                Some(version) => Some((rowid, version)),
                                None => continue,
                            },
                            None => None,
                        },
                        None => self.cursor.next_for_scan_into(ex, &self.td, self.needed.as_deref(), out)?,
                    };
                    pages.count(&self.reads, Some(&self.td));
                    next
                };
                let after_io = pgarbor_common::iocounts::current();
                let after_pages = after_io.hits + after_io.local_hits + after_io.reads + after_io.local_reads;
                self.pages_counted = self.pages_counted.saturating_add(after_pages.saturating_sub(before_pages));
                item
            };
            let (rowid, version) = match item {
                Some(item) => item,
                None => {
                    if self.sample.is_none() && self.tid.is_none() && self.found.is_none() {
                        if self.pin.is_some() {
                            let limit = ex
                                .cx
                                .se
                                .guc
                                .get("temp_buffers")
                                .and_then(|v| crate::memory_model::bytes(&v.replace(' ', "")))
                                .map_or(1024u64, |b| (b / 8192) as u64);
                            if self.pages_counted > limit {
                                let evicted = self.pages_counted - limit;
                                let pid = ex.cx.se.services.backend_pid();
                                if let Some(stats) = ex.txn().stats() {
                                    stats.server().record_io(
                                        pid,
                                        pgarbor_common::serverstats::IoContext::NormalTempRelation,
                                        pgarbor_common::serverstats::ContextIo {
                                            reads: evicted,
                                            read_bytes: evicted.saturating_mul(8192),
                                            evictions: evicted,
                                            ..pgarbor_common::serverstats::ContextIo::default()
                                        },
                                    );
                                }
                            }
                        }
                        if let Some(counter) = &self.reads {
                            if self.cold_pages > self.pages_counted {
                                let cold_extra = (self.cold_pages - self.pages_counted) as i64;
                                counter.blocks_fetched.fetch_add(cold_extra, std::sync::atomic::Ordering::Relaxed);
                            }
                            if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                                let relpages = ex
                                    .se()
                                    .env
                                    .snapshot()
                                    .relation_stats(self.td.oid)
                                    .map_or(0, |s| s.pages.max(0) as u64);
                                let accounted = self.pages_counted.max(self.cold_pages);
                                if relpages > accounted {
                                    let extra = (relpages - accounted) as i64;
                                    counter.blocks_fetched.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                                    counter.blocks_hit.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                        }
                    }
                    self.flush_returned();
                    self.pin.iter_mut().for_each(TempPin::release);
                    self.done = true;
                    self.trail.iter_mut().for_each(Trail::end);
                    return Ok(false);
                }
            };
            if let Some(sample) = &mut self.sample
                && !sample.uses_block_sampling() && !sample.keep(version.slot)? {
                    continue;
                }
            self.returned_pending += 1;
            if let Some(trail) = &mut self.trail {
                trail.add(rowid);
            }
            if self.output_into(ex, rowid, &version, out)? {
                return Ok(true);
            }
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.flush_returned();
        self.cursor.reset();
        if let Some(sample) = &mut self.sample {
            sample.reset();
        }
        self.locked = false;
        self.pin = None;
        self.done = false;
        self.last = None;
        self.started = false;
        self.found = None;
        self.pages_counted = 0;
        self.cold_pages = 0;
        self.trail = self.trail.take().map(|_| Trail::new());
        Ok(())
    }
}

/// The ctids between the ends of `search`, as row ids. `None` when there are none.
fn ctid_range(ex: &mut Executor, search: &TidSearch) -> Result<Option<(u64, u64)>> {
    let (mut lo, mut hi) = (1, u64::MAX);
    for test in &search.tests {
        let TidTest::End { upper, inclusive, value } = test else {
            return Err(PgError::internal("a condition of a tid range scan is no end of a range"));
        };
        let end = eval(ex, value, &[])?;
        if end.is_null() {
            return Ok(None);
        }
        if *upper {
            hi = hi.min(tid::rows_up_to(&end, *inclusive)?);
        } else {
            lo = lo.max(tid::rows_up_to(&end, !*inclusive)? + 1);
        }
    }
    Ok((lo <= hi).then_some((lo, hi)))
}

/// Row ids of the rows with a ctid that `wanted` accepts, in the order of their ctids. Reads the whole table.
pub(crate) fn rows_by_slot(ex: &mut Executor, td: &TableDesc, wanted: &dyn Fn(u64) -> bool) -> Result<BTreeMap<u64, u64>> {
    let mut at = BTreeMap::new();
    let mut cursor = HeapCursor::for_query(td.oid);
    let none = vec![false; td.ncols()];
    let mut ticks = 0;
    while let Some((rowid, version, _)) = cursor.next_version(ex, td, Some(&none))? {
        ex.tick(&mut ticks)?;
        if wanted(version.slot) {
            at.insert(version.slot, rowid);
        }
    }
    Ok(at)
}

/// Row ids of the rows whose ctid `search` names, in the order of their ctids.
///
/// A row keeps the ctid that goes with its row id until it is updated, so most are found by that. Any other ctid
/// takes a scan of the table.
fn rows_with_ctid(ex: &mut Executor, td: &TableDesc, search: &TidSearch) -> Result<VecDeque<u64>> {
    let mut rowids = VecDeque::new();
    let mut wanted: Vec<Datum> = Vec::new();
    for (cond, test) in search.conds.iter().zip(&search.tests) {
        match (test, &cond.kind) {
            (TidTest::Equal(value), _) => wanted.push(eval(ex, value, &[])?),
            (TidTest::AnyOf(values), _) => match eval(ex, values, &[])? {
                Datum::Null => {}
                Datum::Array(a) => wanted.extend(a.items),
                _ => return Err(PgError::internal("ctid = ANY argument is not an array")),
            },
            (TidTest::Current, IrKind::CurrentOf(args)) => rowids.extend(crate::cursors::current_row(ex, args)?),
            _ => return Err(PgError::internal("a condition of a tid scan does not name single rows")),
        }
    }
    // An offset no page has names no row.
    let slots: BTreeSet<u64> = wanted.iter().filter(|v| !v.is_null()).filter_map(|v| tid::to_rowid(v).ok()).collect();
    let mut at: BTreeMap<u64, u64> = BTreeMap::new();
    for &slot in &slots {
        if rowstore::get_row_for_query(ex, td, slot)?.is_some_and(|(version, _)| version.slot == slot) {
            at.insert(slot, slot);
        }
    }
    if at.len() < slots.len() {
        at = rows_by_slot(ex, td, &|slot| slots.contains(&slot))?;
    }
    rowids.extend(at.into_values());
    Ok(rowids)
}

pub fn build_seq_scan(node: &PlanNode, n: &SeqScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    let td = b.table_desc(n.table.oid)?;
    let sample = n.sample.as_ref().map(|spec| Sampler::new(spec));
    let needed = needed_mask(&n.needed);
    let need_version = td.renamed_labels.is_some();
    let need_tuple = needed.as_deref().is_none_or(|f| f.iter().any(|&b| b)) || need_version;
    let single_col = if !need_version {
        needed.as_deref().and_then(|flags| {
            let mut found = None;
            for (i, &f) in flags.iter().enumerate() {
                if f {
                    if found.is_some() || td.cols.get(i).is_none_or(|c| c.dropped) {
                        return None;
                    }
                    found = Some(i);
                }
            }
            found
        })
    } else {
        None
    };
    let plain_fast = n.tid.is_none()
        && n.sample.is_none()
        && !n.with_rowid
        && n.system.is_empty()
        && n.filter.is_none();
    Ok(Box::new(SeqScanSource {
        relid: n.table.oid,
        table_name: n.table.name.clone(),
        td,
        tid: n.tid.as_deref().map(|t| Rc::new(t.clone())),
        started: false,
        found: None,
        last: None,
        filter: n.filter.clone(),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        needed,
        need_version,
        need_tuple,
        single_col,
        plain_fast,
        sample,
        pin: None,
        cursor: {
            let mut cursor = HeapCursor::for_query(n.table.oid);
            if let Some(share) = b.participant.as_ref().and_then(|p| p.share(node)) {
                cursor.share(share);
            }
            cursor
        },
        locked: false,
        done: false,
        counter: 0,
        removed: 0,
        reads: None,
        returned_pending: 0,
        pages_counted: 0,
        cold_pages: 0,
        trail: None,
    }))
}
