use std::collections::VecDeque;
use std::ops::Bound;
use std::rc::Rc;

use pgarbor_common::{KvRead, Oid, Result};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{KeyEq, RangeEnd};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::{tid, Datum};

use crate::eval::{eval_opt_qual, eval_qual};
use crate::heap_space::{self, Visibility};
use crate::index_key::{self, entry_value, interval_for_bounds, non_null_interval, rowid_of_entry_value, KeyInterval};
use crate::index_method::compared;
use crate::rowstore::{self, SCAN_BATCH};
use crate::runtime::{Executor, Row, RowPosition, RowSource, Trail};
use crate::tabledesc::TableDesc;
use crate::txn::kv_scan_vec;

use super::node_scan_index_build::{bound_ref, cartesian, eq_column_values, range_bound};
use super::{lock_scan_relation, passes, Entry};

// ---------------------------------------------------------------------------------------------
// IndexScan
// ---------------------------------------------------------------------------------------------

pub(super) struct IndexScanSource {
    /// Where the index entries read and the rows fetched through them are counted.
    pub(super) reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// Where the pages of the table are counted, apart from those of the index.
    pub(super) table_reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// The entries read so far, when the scan also goes backwards.
    pub(super) trail: Option<Trail<Entry>>,
    /// Row id of the row returned last.
    pub(super) last: Option<u64>,
    pub(super) relid: Oid,
    pub(super) table_name: String,
    pub(super) td: Rc<TableDesc>,
    pub(super) index_oid: Oid,
    /// Key columns of the index (`IndexRef::keys`) as the key codec sees them.
    pub(super) key_cols: Vec<KeyColumn>,
    pub(super) eq: Vec<KeyEq>,
    pub(super) lower: Option<RangeEnd>,
    pub(super) upper: Option<RangeEnd>,
    /// Leave out the NULLs of key column `eq.len()` (`IndexBounds::not_null`).
    pub(super) not_null: bool,
    pub(super) index_cond: Vec<BoundExpr>,
    /// The conditions of `index_cond` the bounds do not enforce.
    pub(super) tested: Vec<BoundExpr>,
    /// Position in `td.indexes` of the index, when its entries hold every column `tested` reads.
    pub(super) test_entries: Option<usize>,
    pub(super) recheck: bool,
    pub(super) filter: Option<BoundExpr>,
    pub(super) backward: bool,
    pub(super) with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    pub(super) system: Vec<i16>,
    /// Position in `td.indexes` of the index whose entries give the rows of an index-only scan.
    pub(super) entries: Option<usize>,
    /// Counts the rows PostgreSQL would fetch from the heap (EXPLAIN ANALYZE of an index-only scan).
    pub(super) visibility: Option<Visibility>,
    /// The entries of dead rows were marked in this statement ([`IndexScanSource::note_end`]).
    pub(super) marked: bool,
    pub(super) heap_fetches: u64,

    // ---- state of one pass (reset by `rescan`) ----
    pub(super) started: bool,
    pub(super) locked: bool,
    pub(super) done: bool,
    pub(super) counter: u32,
    /// Rows rejected by `filter` (EXPLAIN ANALYZE `Rows Removed by Filter`).
    pub(super) removed: u64,
    /// Key intervals searched, over all passes (EXPLAIN ANALYZE `Index Searches`).
    pub(super) searches: u64,
    /// In a participant of a parallel plan: which entries are its own.
    pub(super) claim: Option<crate::node_gather::Claim>,
    /// Rows rejected by the recheck.
    pub(super) rechecked: u64,
    /// Equality value combinations in visit order (reversed for `Backward`).
    pub(super) order: Vec<Vec<Datum>>,
    /// Typed, non-NULL range bounds on key column `eq.len()`.
    pub(super) range_lo: Option<(Datum, bool)>,
    pub(super) range_hi: Option<(Datum, bool)>,
    /// Index into `order` of the next combination to set up.
    pub(super) pos: usize,
    /// Byte interval being scanned.
    pub(super) cur: Option<KeyInterval>,
    /// Last batch was short, or the whole interval has been collected (backward read-view fallback).
    pub(super) cur_done: bool,
    /// Last key read from `cur` (forward `lower` or backward `upper` exclusive re-seek point).
    pub(super) after: Option<Vec<u8>>,
    /// Optional row cap passed down via [`RowSource::set_tuple_bound`] (when no filter/recheck/claim).
    pub(super) tuple_bound: Option<u64>,
    /// Live rows emitted so far in this pass (used to size bounded batches).
    pub(super) emitted: u64,
    /// Stale index entries skipped in this pass (ramps batch size back up to `SCAN_BATCH`).
    pub(super) stale_seen: u32,
    /// Entries read but not yet consumed, always in emission order (front).
    pub(super) buf: VecDeque<Entry>,
}

impl IndexScanSource {
    /// Entry batch size for the next forward or backward fetch. When a `LIMIT` bound is active
    /// without post-index filtering, fetch only the remaining needed rows (clamped to `1..=SCAN_BATCH`)
    /// so `ORDER BY ... DESC LIMIT 1` and `max(id)` probe 1 entry instead of 256.
    fn batch_cap(&self) -> usize {
        if self.stale_seen > 0
            || self.filter.is_some()
            || !self.tested.is_empty()
            || self.recheck
            || self.claim.is_some()
            || self.trail.is_some()
        {
            return SCAN_BATCH;
        }
        match self.tuple_bound {
            Some(bound) => usize::try_from(bound.saturating_sub(self.emitted).max(1))
                .unwrap_or(SCAN_BATCH)
                .min(SCAN_BATCH),
            None => SCAN_BATCH,
        }
    }
    /// Evaluate the bounds (module docs) and reset the per-pass cursor.
    pub(super) fn start(&mut self, ex: &mut Executor) -> Result<()> {
        self.reads = crate::stat_counts::reads(ex, self.index_oid);
        self.table_reads = crate::stat_counts::reads(ex, self.td.oid);
        crate::stat_counts::add(&self.reads, |c| &c.scans);
        self.buf.clear();
        let td = Rc::clone(&self.td);
        let compared = td.index(self.index_oid).filter(|i| i.is_compared());
        let sorted = compared.is_none();
        let mut lists: Vec<Vec<Datum>> = Vec::with_capacity(self.eq.len());
        let mut possible = true;
        for (i, eq) in self.eq.iter().enumerate() {
            match eq_column_values(ex, eq, &self.key_cols[i], sorted)? {
                Some(vals) => lists.push(vals),
                None => {
                    possible = false;
                    break;
                }
            }
        }
        let mut lo: Option<(Datum, bool)> = None;
        let mut hi: Option<(Datum, bool)> = None;
        if possible {
            let col = self.eq.len();
            if let Some(r) = &self.lower {
                match range_bound(ex, r, &self.key_cols[col])? {
                    Some(b) => lo = Some(b),
                    None => possible = false,
                }
            }
            if possible
                && let Some(r) = &self.upper {
                    match range_bound(ex, r, &self.key_cols[col])? {
                        Some(b) => hi = Some(b),
                        None => possible = false,
                    }
                }
        }
        // Re-validate stamped composite bounds after all bounds have been evaluated, because a
        // later bound's volatile check (e.g. a domain CHECK) may have altered an earlier bound's type.
        if possible {
            let io = ex.cx.se.io_ctx();
            let check = |d: &Datum| -> Result<()> {
                if let Datum::Record(r) = d
                    && let Some(stamp) = r.stamp()
                {
                    pgarbor_types::record_version::readable(io.env, io.config.composite_mismatch, stamp.type_oid(), r)?;
                }
                Ok(())
            };
            for list in &lists {
                for v in list {
                    check(v)?;
                }
            }
            if let Some((v, _)) = &lo {
                check(v)?;
            }
            if let Some((v, _)) = &hi {
                check(v)?;
            }
        }
        if let Some(idx) = compared {
            // The order is not that of the entry bytes: `compared` finds and orders the entries.
            if possible {
                let bounds = compared::Bounds { eq: &lists, lower: lo.as_ref(), upper: hi.as_ref(), not_null: self.not_null };
                let found = compared::search(ex, idx, &bounds)?;
                if self.backward {
                    self.buf.extend(found.iter().rev().map(|e| (Vec::new(), entry_value(e.rowid).to_vec())));
                } else {
                    self.buf.extend(found.iter().map(|e| (Vec::new(), entry_value(e.rowid).to_vec())));
                }
                self.searches += 1;
            }
            lists = Vec::new();
            possible = false;
        }
        let mut order = if possible { cartesian(lists) } else { Vec::new() };
        if self.backward {
            order.reverse();
        }
        self.order = order;
        self.range_lo = lo;
        self.range_hi = hi;
        self.pos = 0;
        self.cur = None;
        self.cur_done = false;
        self.after = None;
        self.started = true;
        Ok(())
    }

    /// Byte interval of the combination at `self.pos` (`None` = matches nothing).
    fn interval_at_pos(&self, ex: &Executor) -> Result<Option<KeyInterval>> {
        let combo: &[Datum] = &self.order[self.pos];
        let lo = self.range_lo.as_ref().map(|(d, inc)| (d, *inc));
        let hi = self.range_hi.as_ref().map(|(d, inc)| (d, *inc));
        if self.not_null && lo.is_none() && hi.is_none() {
            return non_null_interval(&ex.cx.se.env, self.index_oid, &self.key_cols, combo);
        }
        interval_for_bounds(&ex.cx.se.env, self.index_oid, &self.key_cols, combo, lo, hi)
    }

    /// Next batch of entries of `cur`, starting after `after`. Holds no iterator across calls.
    fn fetch_batch(&self, ex: &mut Executor, batch_cap: usize) -> Result<Vec<Entry>> {
        ex.check_interrupts()?;
        let iv = match &self.cur {
            Some(iv) => iv,
            None => return Ok(Vec::new()),
        };
        let lower: Bound<&[u8]> = match &self.after {
            Some(k) => Bound::Excluded(k.as_slice()),
            None => bound_ref(&iv.start),
        };
        let upper = bound_ref(&iv.end);
        if let Some(view) = ex.cx.stmt.view.as_ref() {
            return ex.cx.txn.view_scan_vec(view, lower, upper, batch_cap);
        }
        let kv: &dyn KvRead = &*ex.txn();
        kv_scan_vec(kv, lower, upper, batch_cap)
    }

    /// Next descending batch of entries of `cur`, stopping before `after` (exclusive). Extends past
    /// `batch_cap` only to finish a trailing built posting-list run so it can be emitted in
    /// ascending row order without splitting across batches. Returns `(entries, short)`.
    fn fetch_batch_rev(&self, ex: &mut Executor, batch_cap: usize) -> Result<(Vec<Entry>, bool)> {
        ex.check_interrupts()?;
        let iv = match &self.cur {
            Some(iv) => iv,
            None => return Ok((Vec::new(), true)),
        };
        let lower = bound_ref(&iv.start);
        let upper: Bound<&[u8]> = match &self.after {
            Some(k) => Bound::Excluded(k.as_slice()),
            None => bound_ref(&iv.end),
        };
        let txn = &*ex.txn();
        let mut out = Vec::with_capacity(batch_cap.min(SCAN_BATCH));
        let mut tail_posting: Option<Vec<u8>> = None;
        let mut checked = 0u32;
        let mut short = true;
        for item in txn.scan_rev(lower, upper)? {
            let entry = item?;
            if out.len() >= batch_cap {
                match &tail_posting {
                    Some(prefix) if index_key::posting(&entry.0, &entry.1) == Some(prefix.as_slice()) => {
                        checked = checked.wrapping_add(1);
                        if checked.trailing_zeros() >= 10 {
                            txn.check_interrupts()?;
                        }
                    }
                    _ => {
                        short = false;
                        break;
                    }
                }
            }
            out.push(entry);
            if out.len() == batch_cap {
                tail_posting = out
                    .last()
                    .and_then(|e| index_key::posting(&e.0, &e.1).map(<[u8]>::to_vec));
                if tail_posting.is_none() {
                    short = false;
                    break;
                }
            }
        }
        Ok((out, short))
    }

    /// Next index entry in scan order, or `None` when every combination is exhausted.
    pub(super) fn next_entry(&mut self, ex: &mut Executor) -> Result<Option<Entry>> {
        loop {
            let popped = self.buf.pop_front();
            if popped.is_some() {
                crate::stat_counts::add(&self.reads, |c| &c.returned);
                return Ok(popped);
            }
            if self.cur.is_some() && self.cur_done {
                self.cur = None;
                self.cur_done = false;
            }
            if self.cur.is_none() {
                if self.pos >= self.order.len() {
                    return Ok(None);
                }
                let iv = self.interval_at_pos(ex)?;
                self.searches += u64::from(iv.is_some());
                self.pos += 1;
                self.after = None;
                self.cur = iv;
                self.cur_done = false;
                continue;
            }
            if self.backward && ex.cx.stmt.view.is_some() {
                // Collect forward once (`view_scan_rev_vec` re-scans full range per call), then reverse.
                loop {
                    ex.check_interrupts()?;
                    let pages = crate::stat_counts::mark_pages();
                    let batch = self.fetch_batch(ex, SCAN_BATCH)?;
                    pages.count(&self.reads, Some(&self.td));
                    let short = batch.len() < SCAN_BATCH;
                    if let Some(last) = batch.last() { self.after = Some(last.0.clone()); }
                    self.buf.extend(batch);
                    if short { break; }
                }
                ex.check_interrupts()?;
                self.cur_done = true;
                let entries = self.buf.make_contiguous();
                ascending_postings(entries);
                entries.reverse();
            } else if self.backward {
                let batch_cap = self.batch_cap();
                let pages = crate::stat_counts::mark_pages();
                let (mut batch, short) = self.fetch_batch_rev(ex, batch_cap)?;
                pages.count(&self.reads, Some(&self.td));
                self.cur_done = short;
                if let Some(last) = batch.last() {
                    self.after = Some(last.0.clone());
                }
                ascending_postings(&mut batch);
                self.buf.extend(batch);
            } else {
                let batch_cap = self.batch_cap();
                let pages = crate::stat_counts::mark_pages();
                let batch = self.fetch_batch(ex, batch_cap)?;
                pages.count(&self.reads, Some(&self.td));
                self.cur_done = batch.len() < batch_cap;
                if let Some(last) = batch.last() {
                    self.after = Some(last.0.clone());
                }
                self.buf.extend(batch);
            }
        }
    }
}

/// A descending run of entries sharing one built posting list is reversed back to ascending row
/// order (matching PostgreSQL 18.7 `_bt_readpage` for backward scans).
fn ascending_postings(entries: &mut [Entry]) {
    let same = |a: &Entry, b: &Entry| {
        let list = index_key::posting(&a.0, &a.1);
        list.is_some() && list == index_key::posting(&b.0, &b.1)
    };
    for run in entries.chunk_by_mut(same) {
        run.reverse();
    }
}

impl IndexScanSource {
    /// The row an index-only scan makes of the entry `(key, value)` of row `rowid`. `None` when the row has to
    /// be fetched: for any other scan, and for an entry written without its stored columns.
    ///
    /// The entries come from the same snapshot as the rows, with the transaction's own writes, so an entry is
    /// there exactly when its row is visible.
    fn row_of_entry(&self, ex: &Executor, key: &[u8], value: &[u8]) -> Result<Option<Row>> {
        let Some(idx) = self.entries.and_then(|i| self.td.indexes.get(i)) else { return Ok(None) };
        index_key::entry_row(&ex.cx.se.env, idx, key, value, self.td.ncols())
    }

    /// Whether the entry `(key, value)` passes the conditions the bounds do not enforce. `None` when that takes
    /// the row.
    pub(super) fn entry_passes(&self, ex: &mut Executor, key: &[u8], value: &[u8]) -> Result<Option<bool>> {
        if self.tested.is_empty() {
            return Ok(Some(true));
        }
        let Some(idx) = self.test_entries.and_then(|i| self.td.indexes.get(i)) else { return Ok(None) };
        let row = index_key::entry_row(&ex.cx.se.env, idx, key, value, self.td.ncols())?;
        row.map(|row| self.row_passes(ex, &row)).transpose()
    }

    pub(super) fn row_passes(&self, ex: &mut Executor, row: &[Datum]) -> Result<bool> {
        passes(ex, &self.tested, row)
    }

    /// The row an entry leads to, unless it is gone or a condition of the scan rejects it.
    fn output(&mut self, ex: &mut Executor, (key, value): &Entry) -> Result<Option<Row>> {
        ex.tick(&mut self.counter)?;
        let rowid = rowid_of_entry_value(value)?;
        let passes = self.entry_passes(ex, key, value)?;
        if passes == Some(false) {
            return Ok(None);
        }
        let made = self.row_of_entry(ex, key, value)?;
        let unread = made.is_some();
        let pages = crate::stat_counts::mark_pages();
        let found = match made {
            Some(_) => None,
            None => {
                let found = rowstore::get_row_for_query(ex, &self.td, rowid)?;
                pages.count(&self.table_reads, Some(&self.td));
                found
            }
        };
        let row = match made {
            Some(row) => row,
            None => match found {
                Some((version, mut row)) => {
                    if self.with_rowid {
                        row.push(tid::from_rowid(rowid)?);
                    }
                    ex.push_system_columns(&mut row, self.td.oid, &version, &self.system)?;
                    crate::toast::add_stored_forms(ex, &mut row, &self.td, rowid, &self.system)?;
                    crate::stat_counts::add(&self.reads, |c| &c.fetched);
                    row
                }
                None => {
                    self.stale_seen = self.stale_seen.saturating_add(1);
                    return Ok(None); // stale index entry
                }
            },
        };
        if passes.is_none() && !self.row_passes(ex, &row)? {
            return Ok(None);
        }
        self.note_entry(ex, rowid, unread)?;
        if self.recheck {
            for cond in &self.index_cond {
                if !eval_qual(ex, cond, &row)? {
                    // Index-condition rechecks are not qual removals; only the scan's own filter counts.
                    self.rechecked += 1;
                    return Ok(None);
                }
            }
        }
        if eval_opt_qual(ex, &self.filter, &row)? {
            self.last = Some(rowid);
            return Ok(Some(row));
        }
        self.removed += u64::from(self.filter.is_some());
        Ok(None)
    }

    fn visibility(&mut self, ex: &mut Executor) -> Result<&Visibility> {
        let visibility = match self.visibility.take() {
            Some(v) => v,
            None => Visibility::of(ex, &self.td, self.index_oid)?,
        };
        Ok(self.visibility.insert(visibility))
    }

    /// The scan is through. If it read the whole index, it has also met the entries of dead rows: PostgreSQL
    /// visits the heap for each one, and marks those no session sees any more for the next scan.
    fn note_end(&mut self, ex: &mut Executor) -> Result<()> {
        let whole = self.eq.is_empty() && self.lower.is_none() && self.upper.is_none() && !self.not_null;
        let counts = self.entries.is_some() && ex.cx.se.options.collect_stats;
        // Repeated scans of one statement have little new to mark.
        if !whole || self.marked && !counts {
            return Ok(());
        }
        self.marked = true;
        let td = Rc::clone(&self.td);
        let mut dead = 0;
        if let Some(idx) = self.entries.and_then(|i| td.indexes.get(i)).filter(|idx| counts && idx.predicate.is_none()) {
            let need_dead_survey = matches!(
                self.visibility,
                None | Some(Visibility::NoneVisible | Visibility::Incremental { .. })
            );
            if need_dead_survey {
                let vis = Visibility::of_for_dead(ex, &td, self.index_oid)?;
                self.visibility = Some(vis);
            }
            dead = self.visibility.as_ref().map_or(Ok(0), |v| v.dead_entries(ex, idx))?;
            self.heap_fetches += dead;
        }
        if heap_space::mark_dead_entries(ex.cx, td.oid, self.index_oid) && dead > 0 {
            self.visibility = None;
        }
        Ok(())
    }

    /// Count the visit to row `rowid` that an index-only scan makes in PostgreSQL. A row made of its entry
    /// (`unread`) counts as read, as in PostgreSQL, which locks its page for a serializable transaction.
    fn note_entry(&mut self, ex: &mut Executor, rowid: u64, unread: bool) -> Result<()> {
        if self.entries.is_some() && ex.cx.se.options.collect_stats {
            // Rows at or above visible_below are never all-visible; avoid a full table survey.
            if rowid >= Visibility::visible_below(ex, &self.td) {
                self.heap_fetches += 1;
            } else {
                self.heap_fetches += u64::from(!self.visibility(ex)?.covers(rowid));
            }
        }
        if unread {
            ex.cx.txn.note_read(&rowstore::row_key(self.td.oid, rowid))?;
        }
        Ok(())
    }
}

impl RowSource for IndexScanSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(entry) = self.trail.as_mut().and_then(Trail::next) {
            if let Some(row) = self.output(ex, &entry)? {
                return Ok(Some(row));
            }
        }
        if self.done {
            self.last = None;
            self.trail.iter_mut().for_each(Trail::end);
            return Ok(None);
        }
        if !self.started {
            if !self.locked {
                lock_scan_relation(ex, self.relid, &self.table_name)?;
                self.locked = true;
            }
            self.start(ex)?;
        }
        loop {
            let entry = match self.next_entry(ex)? {
                Some(entry) => entry,
                None => {
                    self.last = None;
                    self.done = true;
                    self.trail.iter_mut().for_each(Trail::end);
                    self.note_end(ex)?;
                    return Ok(None);
                }
            };
            if self.claim.as_mut().is_some_and(|claim| !claim.mine()) {
                continue;
            }
            if let Some(trail) = &mut self.trail {
                trail.add(entry.clone());
            }
            if let Some(row) = self.output(ex, &entry)? {
                return Ok(Some(row));
            }
        }
    }

    fn read_both_ways(&mut self) -> bool {
        self.trail.get_or_insert_with(Trail::new);
        true
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.last = None;
        while let Some(entry) = self.trail.as_mut().and_then(Trail::prev) {
            if let Some(row) = self.output(ex, &entry)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            index_searches: Some(self.searches),
            removed_by_recheck: (!self.index_cond.is_empty()).then_some(self.rechecked),
            heap_fetches: self.entries.map(|_| self.heap_fetches),
            ..ScanCounters::default()
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn set_tuple_bound(&mut self, _ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.tuple_bound = bound;
        Ok(())
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.started = false;
        self.locked = false;
        self.done = false;
        self.order.clear();
        self.range_lo = None;
        self.range_hi = None;
        self.pos = 0;
        self.cur = None;
        self.cur_done = false;
        self.after = None;
        self.emitted = 0;
        self.stale_seen = 0;
        self.buf.clear();
        self.trail = self.trail.take().map(|_| Trail::new());
        Ok(())
    }
}
