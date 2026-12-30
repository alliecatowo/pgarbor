//! Visibility queries, `HeapSpace`, `Vacuumed`, and relation-level helpers for `heap_space`.
use std::ops::Bound;

use pgarbor_catalog::model::stats::index_pages;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::IndexCleanup;
use pgarbor_types::physical::{
    btree_dedup_pages, max_align, stored_row, typical_width, HeapLayout, LINE_POINTER, PAGE_SIZE,
};

use crate::context::ExecContext;
use crate::rowstore::{row_key, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, IndexDesc, TableDesc};
use crate::toast::columns_as_written;
use crate::txn::kv_scan_vec;

use super::heap_space_vacuum::flag;
use super::{
    dead_key_buf, put_or_delete, record_range, relation_key, removable_before, stored_columns,
    survey, vis_key, DeadBucket, DeadRow, DeadRows, Found, IndexSpace, Pages, SpaceMap,
    ToastSpace, VisMap, CAPACITY, INCREMENTAL_LIMIT, TRUNCATE_FRACTION, TRUNCATE_MINIMUM,
};

/// Tells how often a scan of an index alone would visit the heap in PostgreSQL (`Heap Fetches`).
pub(crate) enum Visibility {
    /// No VACUUM has marked a page all-visible, and there is no dead row.
    Nothing,
    /// No VACUUM has marked a page all-visible; there may be dead rows (counted only on full scan).
    NoneVisible,
    /// The table has not changed since VACUUM: every row with a lower id is on an all-visible page.
    Below(u64),
    /// Replayed only dirty and newly inserted rows on top of the clean VACUUM [`VisMap`].
    Incremental { visible_below: u64, runs: Vec<(u64, u32)>, changed: Vec<bool> },
    /// What changed since is known from the pages of all rows.
    Surveyed(Box<HeapSpace>),
}

/// Replay only dirty rows (`rowid < below`) and newly inserted rows (`rowid >= below`) on top of
/// the saved [`VisMap`]. Returns `Ok(None)` to fall back to a full [`survey`].
pub(super) fn try_incremental_visibility(
    ex: &mut Executor,
    td: &TableDesc,
    below: u64,
    mut dead_rows: DeadRows,
) -> Result<Option<Visibility>> {
    let Some(raw) = ex.cx.txn.get(&vis_key(td.oid))? else { return Ok(None) };
    let map = VisMap::decode(&raw)?;
    if map.pages == 0 || map.visible_below != below || map.used.len() != map.pages as usize {
        return Ok(None);
    }
    let current_ff = ex.se().env.snapshot().relation(td.oid).map_or(100, |r| fillfactor(&r.options));
    if map.fillfactor != current_ff {
        return Ok(None);
    }
    let mut dead_list = Vec::new();
    while let Some((dead_rowid, dead)) = dead_rows.next(ex.cx)? {
        let total = dead.totals();
        if dead_list.len() >= INCREMENTAL_LIMIT
            || dead_rowid >= below
            || total.versions != 1
            || total.stubs != 0
            || total.hole != 0
            || dead.left != 0
            || total.chunks != 0
        {
            return Ok(None);
        }
        dead_list.push((dead_rowid, total));
    }
    let mut pages = Pages {
        reserve: PAGE_SIZE * (100 - current_ff.min(100) as usize) / 100,
        used: map.used.iter().map(|&u| usize::from(u)).collect(),
        cursor: map.cursor as usize,
    };
    let mut changed = Vec::new();
    let mut later = Vec::new();
    let columns = stored_columns(td);
    let mut ticks = 0u32;
    let mut lookup = HeapCursor::by_rowid(td.oid);
    for (dead_rowid, dead) in dead_list {
        ex.tick(&mut ticks)?;
        let run_idx = map.runs.partition_point(|r| r.0 <= dead_rowid).checked_sub(1);
        let Some(&(_, home)) = run_idx.and_then(|i| map.runs.get(i)) else { return Ok(None) };
        let version = usize::try_from(dead.bytes).unwrap_or(CAPACITY).clamp(1, CAPACITY - LINE_POINTER);
        let dead_need = (version + LINE_POINTER).min(CAPACITY);
        // `map.used[home]` already includes this row's pre-update/pre-delete live version size;
        // `Survey::place_dead` places `dead_need` in its stead instead of adding it a second time.
        if pages.used.get(home as usize).is_none_or(|&u| u < dead_need) {
            return Ok(None);
        }
        flag(&mut changed, home);
        lookup.seek(dead_rowid, dead_rowid);
        if let Some((_rowid, _ver, row)) = lookup.next_version(ex, td, None)? {
            let written = columns_as_written(&columns, &lookup.long_values);
            let (size, _ext) = stored_row(&ex.se().env, &written, &row)?;
            later.push((home, max_align(size) + LINE_POINTER));
        }
    }
    let mut new_cursor = HeapCursor::by_rowid(td.oid);
    new_cursor.seek(below, u64::MAX);
    let mut new_count = 0usize;
    while let Some((_rowid, _ver, row)) = new_cursor.next_version(ex, td, None)? {
        ex.tick(&mut ticks)?;
        new_count += 1;
        if new_count > INCREMENTAL_LIMIT {
            return Ok(None);
        }
        let written = columns_as_written(&columns, &new_cursor.long_values);
        let (size, _ext) = stored_row(&ex.se().env, &written, &row)?;
        let page = pages.insert(max_align(size) + LINE_POINTER);
        flag(&mut changed, page);
    }
    for (home, need) in later {
        let page = if pages.try_on(home, need) { home } else { pages.insert(need) };
        flag(&mut changed, page);
    }
    Ok(Some(Visibility::Incremental { visible_below: below, runs: map.runs, changed }))
}

impl Visibility {
    /// First row id not known to be all-visible from the last VACUUM (0 if never VACUUMed).
    pub(crate) fn visible_below(ex: &Executor, td: &TableDesc) -> u64 {
        ex.se().env.snapshot().relation_stats(td.oid).map_or(0, |s| s.visible_below)
    }

    pub(crate) fn of(ex: &mut Executor, td: &TableDesc, index: Oid) -> Result<Visibility> {
        let below = Self::visible_below(ex, td);
        // PostgreSQL takes no predicate lock on the visibility map.
        ex.untracked(|ex| {
            let mut dead_rows = DeadRows::new(td.oid);
            if dead_rows.peek(ex.cx)?.is_none() {
                if below == 0 {
                    return Ok(Visibility::Nothing);
                }
                // One probe for a row newer than the VACUUM spares reading all of them.
                let (first, last) = (row_key(td.oid, below), row_key(td.oid, u64::MAX));
                if kv_scan_vec(&*ex.cx.txn, Bound::Included(&first), Bound::Included(&last), 1)?.is_empty() {
                    return Ok(Visibility::Below(below));
                }
            } else if below == 0 {
                // No page is all-visible, so skip surveying the whole table unless dead entries are needed.
                return Ok(Visibility::NoneVisible);
            }
            if below > 0
                && let Some(vis) = try_incremental_visibility(ex, td, below, dead_rows)?
            {
                return Ok(vis);
            }
            let marked = ex.txn().dead_entries_marked_before(index);
            Ok(Visibility::Surveyed(Box::new(survey(ex, td, marked, |_, _, _| {})?)))
        })
    }

    /// Survey the table when needed to count dead index entries at the end of a full index-only scan.
    pub(crate) fn of_for_dead(ex: &mut Executor, td: &TableDesc, index: Oid) -> Result<Visibility> {
        ex.untracked(|ex| {
            if DeadRows::new(td.oid).peek(ex.cx)?.is_none() {
                return Ok(Visibility::Nothing);
            }
            let marked = ex.txn().dead_entries_marked_before(index);
            Ok(Visibility::Surveyed(Box::new(survey(ex, td, marked, |_, _, _| {})?)))
        })
    }

    /// Whether row `rowid` is on an all-visible page.
    pub(crate) fn covers(&self, rowid: u64) -> bool {
        match self {
            Visibility::Nothing | Visibility::NoneVisible => false,
            Visibility::Below(below) => rowid < *below,
            Visibility::Incremental { visible_below, runs, changed } => {
                let run = runs.partition_point(|r| r.0 <= rowid).checked_sub(1).and_then(|i| runs.get(i));
                rowid < *visible_below
                    && run.is_some_and(|&(_, page)| !changed.get(page as usize).copied().unwrap_or(false))
            }
            Visibility::Surveyed(space) => space.is_visible(rowid),
        }
    }

    /// Entries of dead row versions in `idx` that no scan has marked. Which part of the index they are in is not
    /// known, nor which rows a partial index had.
    pub(crate) fn dead_entries(&self, ex: &mut Executor, idx: &IndexDesc) -> Result<u64> {
        // Without a survey there is no dead row.
        let Visibility::Surveyed(space) = self else { return Ok(0) };
        if idx.predicate.is_some() {
            return Ok(0);
        }
        let marked = space.found.dead_entries.saturating_sub(space.found.recent_entries);
        // Those the index never had are the oldest.
        let missing = ex.untracked(|ex| IndexSpace::read(ex.cx, idx.oid))?.missing.saturating_sub(marked);
        Ok(space.found.recent_entries.saturating_sub(missing))
    }
}

/// A scan has read all of `index` and marks the entries of rows no session sees any more. Returns whether there
/// may be new ones among them.
pub(crate) fn mark_dead_entries(cx: &ExecContext, table: Oid, index: Oid) -> bool {
    cx.txn.mark_dead_entries(index, removable_before(cx, table))
}

/// The pages of a table.
pub(crate) struct HeapSpace {
    /// Pages of the main fork.
    pub pages: u32,
    /// Pages the rows would need in new storage.
    pub compact_pages: u32,
    /// `Some` when every row is where new storage would have it.
    pub(super) compact: Option<u32>,
    pub(super) live_end: u32,
    pub(super) runs: Vec<(u64, u32)>,
    pub(super) referenced: Vec<bool>,
    pub(super) visible_below: u64,
    pub(super) changed: Vec<bool>,
    pub(super) recent_from: u64,
    pub(super) recent: Vec<bool>,
    pub(super) fresh_from: Option<u64>,
    pub(super) moved: Vec<(u64, u32)>,
    /// First row id no row of the table has had.
    pub horizon: u64,
    pub(super) toast: ToastSpace,
    pub(super) compact_toast: ToastSpace,
    pub(super) found: Found,
    pub(super) map: Option<SpaceMap>,
    /// Pages up to the last slot ever handed out.
    pub(super) high_water: u32,
    pub(super) fillfactor: u32,
    pub(super) cursor: u32,
    pub(super) live_used: Vec<usize>,
    pub(super) saw_nearly_empty: bool,
}

impl HeapSpace {
    /// Whether the last VACUUM left row `rowid` on a page that has not changed since.
    fn is_visible(&self, rowid: u64) -> bool {
        let run = self.runs.partition_point(|r| r.0 <= rowid).checked_sub(1).and_then(|i| self.runs.get(i));
        rowid < self.visible_below
            && run.is_some_and(|&(_, page)| !self.changed.get(page as usize).copied().unwrap_or(false))
    }

    /// `RelationStats::visible_below` after a VACUUM.
    pub(crate) fn visible_after_vacuum(&self) -> u64 {
        self.fresh_from.unwrap_or(self.horizon)
    }

    /// Pages marked all-visible now (PG `visibilitymap_count`).
    pub(crate) fn visible_pages(&self) -> u32 {
        if self.visible_below == 0 {
            return 0;
        }
        self.pages.saturating_sub(Pages::page(self.changed.iter().filter(|c| **c).count()))
    }

    /// Pages of the TOAST table, and of its index.
    pub(crate) fn toast_pages(&self) -> (u32, u32) {
        (self.toast.heap, self.toast.index)
    }

    /// Whether this VACUUM leaves the dead line pointers of the TOAST table, and its index entries.
    fn keeps_dead_chunks(&self, cleanup: IndexCleanup) -> bool {
        let dead = self.found.chunks - self.found.live_chunks;
        match cleanup {
            IndexCleanup::On => false,
            IndexCleanup::Off => true,
            // How many pages hold the pointers an earlier VACUUM left is not recorded: they go.
            IndexCleanup::Auto => {
                self.toast.dead == 0 && (dead.div_ceil(4) as f64) < f64::from(self.toast.heap) * BYPASS_FRACTION
            }
        }
    }

    /// TOAST chunks of the live rows.
    pub(crate) fn toast_chunks(&self) -> u64 {
        self.found.live_chunks
    }

    /// Dead row versions still on the pages.
    pub(crate) fn dead_rows(&self) -> u64 {
        self.found.dead_rows
    }

    /// Pages of index `idx`, which has `entries` entries of `key_size` bytes for the live rows.
    pub(crate) fn index_pages(&self, cx: &ExecContext, idx: &IndexDesc, entries: u64, key_size: usize, groups: Option<&[u64]>) -> Result<u32> {
        let space = IndexSpace::read(cx, idx.oid)?;
        // Whether a dead row was in a partial index is not recorded.
        let dead = match (&idx.predicate, idx.method) {
            (Some(_), _) | (_, IndexMethod::Brin) => 0,
            _ => self.found.dead_entries.saturating_sub(space.missing),
        };
        let key_size = if entries == 0 && dead > 0 {
            idx.keys.iter().chain(&idx.include).map(|k| typical_width(&cx.se.env, k.ty)).sum()
        } else {
            key_size
        };
        // The keys of dead rows are not known, so an index with dead entries counts them one by one.
        let pages = match groups.filter(|_| dead == 0) {
            Some(groups) => i32::try_from(btree_dedup_pages(groups.iter().copied(), key_size)).unwrap_or(i32::MAX),
            None => index_pages(idx.method, entries.saturating_add(dead), key_size),
        };
        Ok(space.pages.max(u32::try_from(pages).unwrap_or(0)))
    }
}

/// What a VACUUM is to do with one table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cleanup {
    /// Clean the table itself, its TOAST table.
    pub main: bool,
    pub toast: bool,
    /// VACUUM FULL of the TOAST table alone: it is left as small as its live chunks need.
    pub rewrite_toast: bool,
    /// Return empty pages at the end of either.
    pub truncate: bool,
    pub truncate_toast: bool,
    pub indexes: IndexCleanup,
    pub toast_indexes: IndexCleanup,
}

/// `BYPASS_THRESHOLD_PAGES`: with dead line pointers on fewer pages than this share, their removal waits.
const BYPASS_FRACTION: f64 = 0.02;

/// `should_attempt_truncation`.
fn worth_truncating(pages: u32, used: u32) -> bool {
    let free = pages.saturating_sub(used);
    free > 0 && (free >= TRUNCATE_MINIMUM || free >= pages / TRUNCATE_FRACTION)
}

/// The outcome of a VACUUM, not yet written.
pub(crate) struct Vacuumed {
    pub(super) table: Oid,
    /// Pages of the main fork afterwards, and those without anything dead.
    pub pages: u32,
    pub all_visible: u32,
    /// Dead line pointers left.
    pub dead_rows: u64,
    /// Pages of the TOAST table afterwards.
    pub toast_pages: u32,
    /// Entries of dead chunks were removed from the TOAST index.
    pub removed_chunks: bool,
    /// Entries were removed from the indexes; those without any were looked at.
    pub removed_entries: bool,
    pub scanned_indexes: bool,
    pub(super) main: bool,
    pub(super) toast: bool,
    /// Dead line pointers and index entries stay.
    pub(super) keep_entries: bool,
    /// Dead rows from this transaction on stay.
    pub(super) recent_from: u64,
    pub(super) moved: Vec<(u64, u32)>,
    pub(super) records: bool,
    pub(super) map: Option<SpaceMap>,
    pub(super) vis_map: Option<VisMap>,
}

impl HeapSpace {
    /// Decide what VACUUM removes. Truncation needs an exclusive lock and is left out when another session
    /// uses the table.
    pub(crate) fn vacuum(&self, cx: &mut ExecContext, table: Oid, what: &Cleanup) -> Result<Vacuumed> {
        let referenced = self.referenced.iter().filter(|r| **r).count();
        let keep_entries = referenced > 0
            && match what.indexes {
                IndexCleanup::On => false,
                IndexCleanup::Off => true,
                IndexCleanup::Auto => (referenced as f64) < f64::from(self.pages) * BYPASS_FRACTION,
            };
        let mut pages = self.pages;
        if what.main && what.truncate {
            let kept = if keep_entries { self.referenced.iter().rposition(|r| *r).map(Pages::page) } else { None };
            let recent = self.recent.iter().rposition(|r| *r).map(Pages::page);
            let ends = kept.max(recent).map_or(0, |p| p.saturating_add(1));
            let used = self.live_end.max(ends.min(pages));
            if worth_truncating(pages, used) && cx.txn.lock_relation(table, LockMode::AccessExclusive, WaitPolicy::SkipLocked)? {
                pages = used;
            }
        }
        let old = self.map.clone().unwrap_or_default();
        let mut toast_pages = self.toast.heap;
        let dead_chunks = self.found.chunks > self.found.live_chunks + self.found.recent_chunks || self.toast.dead > 0;
        // A rewrite drops the dead chunks whatever INDEX_CLEANUP says.
        let rewrite = what.toast && what.rewrite_toast;
        let keep_chunks = dead_chunks && what.toast && !rewrite && self.keeps_dead_chunks(what.toast_indexes);
        let toast = if rewrite {
            toast_pages = self.compact_toast.heap;
            ToastSpace::default()
        } else if what.toast {
            let dead = if keep_chunks { self.toast.dead.max(self.found.dead_toast_end) } else { 0 };
            // A page with a dead line pointer is not empty.
            let used = self.toast.used.max(dead).max(self.found.recent_toast_end);
            let heap = if what.truncate_toast && worth_truncating(self.toast.heap, used) {
                used
            } else {
                self.toast.heap
            };
            toast_pages = heap;
            let after = ToastSpace { heap, dead, ..self.toast };
            // The default stands for what the live chunks need.
            if after == self.compact_toast { ToastSpace::default() } else { after }
        } else {
            old.toast
        };
        let map = if !what.main {
            SpaceMap { toast, ..old }
        } else if self.compact == Some(pages) && !keep_entries {
            SpaceMap { toast, ..SpaceMap::default() }
        } else {
            let runs = self.runs.iter().filter(|_| pages > 0).map(|&(rowid, page)| (rowid, page.min(pages - 1))).collect();
            SpaceMap { pages, horizon: self.horizon, runs, toast }
        };
        // A map says that VACUUM has seen the table: the slots alone no longer tell its pages.
        let map = if map == SpaceMap::default() && self.high_water > pages {
            SpaceMap { pages, horizon: self.horizon, ..map }
        } else {
            map
        };
        let is_flagged = |pages: &[bool], page: usize| pages.get(page).copied().unwrap_or(false);
        let not_visible = |page: &usize| is_flagged(&self.recent, *page) || keep_entries && is_flagged(&self.referenced, *page);
        let dead_pages = (0..pages as usize).filter(not_visible).count();
        let all_visible = pages.saturating_sub(Pages::page(dead_pages));
        let has_space_map = map != SpaceMap::default();
        let vis_map = if what.main
            && pages > 0
            && all_visible == pages
            && self.found.recent_rows == 0
            && self.fresh_from.is_none()
            && !keep_entries
            && self.live_used.len() <= pages as usize
            && (has_space_map || self.map.is_none() || !self.saw_nearly_empty)
        {
            let mut used = Vec::with_capacity(pages as usize);
            let mut ok = true;
            for &u in &self.live_used {
                match u16::try_from(u) {
                    Ok(v) if usize::from(v) <= CAPACITY => used.push(v),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            used.resize(pages as usize, 0);
            let cursor = if has_space_map {
                0
            } else if self.map.is_none() {
                self.cursor.min(pages - 1)
            } else {
                self.compact_pages.saturating_sub(1).min(pages - 1)
            };
            ok.then(|| VisMap {
                pages,
                visible_below: self.visible_after_vacuum(),
                fillfactor: self.fillfactor,
                cursor,
                runs: self.runs.iter().map(|&(rowid, page)| (rowid, page.min(pages - 1))).collect(),
                used,
            })
        } else {
            None
        };
        let removable = self.found.dead_entries.saturating_sub(self.found.recent_entries);
        Ok(Vacuumed {
            table,
            pages,
            all_visible,
            dead_rows: self.found.recent_rows + if keep_entries { removable } else { 0 },
            toast_pages,
            removed_chunks: dead_chunks && what.toast && !keep_chunks,
            removed_entries: referenced > 0 && !keep_entries,
            scanned_indexes: what.indexes != IndexCleanup::Off,
            main: what.main,
            toast: what.toast,
            keep_entries,
            recent_from: self.recent_from,
            moved: self.moved.clone(),
            records: self.found.records > 0,
            map: has_space_map.then_some(map),
            vis_map,
        })
    }
}

impl Vacuumed {
    /// Line pointers of dead rows stay.
    pub(crate) fn keeps_dead(&self) -> bool {
        self.keep_entries
    }

    /// Dead rows of transactions from this one on stay: some snapshot may still see them.
    pub(crate) fn recent_from(&self) -> u64 {
        self.recent_from
    }

    /// Write the outcome. `indexes`: the OID of each index, its pages, and those its live entries need.
    pub(crate) fn apply(self, cx: &mut ExecContext, indexes: &[(Oid, u32, u32)]) -> Result<()> {
        if self.records {
            self.remove_dead(cx)?;
        }
        put_or_delete(cx, &relation_key(self.table), self.map.as_ref().map(SpaceMap::encode))?;
        if self.main {
            put_or_delete(cx, &vis_key(self.table), self.vis_map.as_ref().map(VisMap::encode))?;
            for &(index, pages, needed) in indexes {
                // VACUUM merges a GIN index's pending list.
                cx.txn.pending_list(index, &mut |list| *list = Default::default());
                let missing = if self.keep_entries { IndexSpace::read(cx, index)?.missing } else { 0 };
                IndexSpace { pages: if pages > needed { pages } else { 0 }, missing }.write(cx, index)?;
            }
        }
        Ok(())
    }

    pub(super) fn vacuum_dead_row(&self, rowid: u64, row: &DeadRow) -> DeadRow {
        let (mut left, mut left_page, mut left_xid) =
            if row.left > 0 && (row.left_xid >= self.recent_from || !self.main || self.keep_entries) {
                (row.left, row.left_page, row.left_xid)
            } else {
                (0, 0, 0)
            };
        let mut buckets = Vec::with_capacity(row.buckets.len());
        let mut old_max_xid: Option<u64> = None;
        for &b in &row.buckets {
            if b.xid >= self.recent_from {
                buckets.push(b);
                continue;
            }
            old_max_xid = Some(old_max_xid.map_or(b.xid, |prev| prev.max(b.xid)));
            let (chunks, chunk_bytes) = if self.toast { (0, 0) } else { (b.chunks, b.chunk_bytes) };
            let kept = match (self.main, self.keep_entries) {
                (false, _) => DeadBucket { chunks, chunk_bytes, ..b },
                (true, true) => DeadBucket { xid: b.xid, stubs: b.entries, entries: b.entries, chunks, chunk_bytes, ..DeadBucket::default() },
                (true, false) => DeadBucket { xid: b.xid, chunks, chunk_bytes, ..DeadBucket::default() },
            };
            if !kept.is_empty() {
                buckets.push(kept);
            }
        }
        if self.main && self.keep_entries
            && let Some(old_xid) = old_max_xid
                && let Some(&(_, page)) = self.moved.binary_search_by_key(&rowid, |m| m.0).ok().and_then(|i| self.moved.get(i)) {
                    // A later move counts on the page of the first.
                    if left == 0 {
                        left_page = page.into();
                    }
                    left += 1;
                    left_xid = left_xid.max(old_xid);
                }
        DeadRow { buckets, left, left_page, left_xid }
    }

    fn remove_dead(&self, cx: &mut ExecContext) -> Result<()> {
        let mut dead = DeadRows::new(self.table);
        let mut stack = [0u8; 128];
        let mut heap = Vec::new();
        let mut ticks = 0u32;
        while let Some((rowid, row)) = dead.next(cx)? {
            ticks = ticks.wrapping_add(1);
            if ticks.is_multiple_of(1024) {
                cx.txn.check_interrupts()?;
            }
            let left = self.vacuum_dead_row(rowid, &row);
            let key = dead_key_buf(self.table, rowid);
            if left.is_empty() {
                cx.txn.delete(&key)?;
            } else if left != row {
                cx.txn.put(&key, left.encode_with(&mut stack, &mut heap))?;
            }
        }
        Ok(())
    }
}

/// `relation` (a table or an index) is getting new storage.
pub(crate) fn forget(cx: &mut ExecContext, relation: Oid, latest: bool) -> Result<()> {
    cx.txn.note_new_storage(relation, false);
    let vk = vis_key(relation);
    if cx.txn.get(&vk)?.is_some() {
        if latest {
            cx.txn.delete_fresh(&vk)?;
        } else {
            cx.txn.delete(&vk)?;
        }
    }
    let (start, end) = record_range(relation);
    crate::row_order::delete_range(cx, Bound::Included(start), end, latest)
}

/// Whether rows of `table` were removed or VACUUM has mapped it since its storage was new.
pub(crate) fn has_records(cx: &ExecContext, table: Oid) -> Result<bool> {
    let (start, end) = record_range(table);
    let mut records = cx.txn.scan(Bound::Included(&start), end.as_ref().map(Vec::as_slice))?;
    Ok(records.next().transpose()?.is_some())
}

/// The dead entries the size of an index of `table` counts now: those of rows that are dead for every
/// session. An index built now has none of them, and has entries for the rows somebody can still see.
pub(crate) fn dead_entries(cx: &mut ExecContext, table: Oid) -> Result<u64> {
    if DeadRows::new(table).peek(cx)?.is_none() {
        return Ok(0);
    }
    // Which rows left an entry depends on where the rows are: replay the table, as a measurement does.
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    let recent_from = removable_before(cx, table);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let found = survey(&mut ex, &td, recent_from, |_, _, _| {})?.found;
    Ok(found.dead_entries.saturating_sub(found.recent_entries))
}

/// `index` was just built from the live rows, in `pages` pages, when the table had `missing` dead entries.
pub(crate) fn index_built(cx: &mut ExecContext, index: Oid, pages: u32, missing: u64) -> Result<()> {
    IndexSpace { pages, missing }.write(cx, index)
}

/// Physical heap page count for `table`, using recorded `relation_stats` when available or laying
/// out its live rows with `HeapLayout` otherwise (0 for an empty table).
pub(crate) fn relation_pages(cx: &mut ExecContext, table: Oid) -> Result<u64> {
    let snap = cx.se.env.snapshot().clone();
    if let Some(pages) = snap.relation_stats(table).map(|s| s.pages).filter(|&p| p > 0) {
        return Ok(pages as u64);
    }
    let Some(rel) = snap.relation(table) else { return Ok(0) };
    let ff = fillfactor(&rel.options);
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    let cols = stored_columns(&td);
    let mut layout = HeapLayout::new(ff);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let mut cursor = HeapCursor::new(table);
    while let Some((_rowid, _version, row)) = cursor.next_version(&mut ex, &td, None)? {
        let (size, _) = stored_row(&ex.se().env, &cols, &row)?;
        layout.place(size);
    }
    Ok(u64::from(layout.pages()))
}

pub(super) fn fillfactor(options: &[String]) -> u32 { options.iter().find_map(|o| o.strip_prefix("fillfactor=")).and_then(|v| v.parse().ok()).unwrap_or(100) }
