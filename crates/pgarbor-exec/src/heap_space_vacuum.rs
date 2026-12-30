//! Update tracking, `DeadRows` streaming, page placement, and `Survey` replay for `heap_space`.
use std::collections::VecDeque;
use std::ops::Bound;

use pgarbor_catalog::model::{IndexMethod, Persistence};
use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{Oid, Result, RowHeader};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::physical::{
    btree_pages, chunk_tuples, max_align, stored_row, stored_values, HeapLayout, StoredColumn,
    FULL_CHUNK_TUPLE, LINE_POINTER, PAGE_SIZE,
};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::toast::columns_as_written;
use crate::txn::kv_scan_vec;

use super::{
    chunk_space, dead_key_buf, fillfactor, has_entries, invalid_record, record_range, relation_key,
    DeadRow, HeapSpace, SpaceMap, ToastSpace, BATCH, CAPACITY, NEARLY_EMPTY, PREFIX,
};

/// Inline column-change mask (avoids heap allocation for tables with <= 64 columns).
#[derive(Clone, Debug)]
pub(super) enum ChangedCols {
    Mask { mask: u64, len: u8 },
    Vec(Vec<bool>),
}

impl ChangedCols {
    pub(super) fn of(old: &[Datum], new: &[Datum]) -> Self {
        let len = old.len().max(new.len());
        if len <= 64 {
            let mut mask = 0u64;
            for i in 0..len { if old.get(i) != new.get(i) { mask |= 1u64 << i; } }
            ChangedCols::Mask { mask, len: len as u8 }
        } else {
            ChangedCols::Vec((0..len).map(|i| old.get(i) != new.get(i)).collect())
        }
    }

    #[inline]
    pub(super) fn get(&self, i: usize) -> Option<bool> {
        match *self {
            ChangedCols::Mask { mask, len } => (i < len as usize).then(|| (mask >> i) & 1 != 0),
            ChangedCols::Vec(ref v) => v.get(i).copied(),
        }
    }
}

/// True when any datum in `row` can be stored out-of-line in a TOAST table.
fn row_may_toast(row: &[Datum]) -> bool {
    row.iter().any(|d| {
        matches!(
            d,
            Datum::Text(_)
                | Datum::Bytea(_)
                | Datum::Json(_)
                | Datum::Jsonb(_)
                | Datum::Array(_)
                | Datum::Numeric(_)
                | Datum::Record(_)
                | Datum::Range(_)
                | Datum::Multirange(_)
                | Datum::TsVector(_)
                | Datum::TsQuery(_)
                | Datum::Bits(_)
                | Datum::Geo(_)
        )
    })
}

/// What an UPDATE makes of a row.
#[derive(Clone, Debug)]
pub(crate) struct Update {
    /// The indexes need an entry for the new version wherever it is.
    entry: bool,
    /// Bytes of the new version.
    size: usize,
    /// Bytes of the old version (cached to skip a second `stored_columns` allocation in `updated`).
    old_size: usize,
    /// Whether `old` contains any datum that could hold an external TOAST pointer.
    old_may_toast: bool,
    /// Which columns get another value.
    changed: ChangedCols,
}

impl Update {
    pub(crate) fn of(ex: &Executor, td: &TableDesc, old: &[Datum], new: &[Datum]) -> Result<Update> {
        // PG `HeapDetermineColumnsInfo`: a heap-only update leaves the columns of every index alone.
        let changed = ChangedCols::of(old, new);
        let entry = td
            .indexes
            .iter()
            .chain(&td.unfinished)
            .any(|i| i.method != IndexMethod::Brin && index_changed(i, &changed));
        let cols = stored_columns(td);
        let (size, _) = stored_row(&ex.cx.se.env, &cols, new)?;
        let old_may_toast = row_may_toast(old);
        let old_size = if old_may_toast {
            0
        } else {
            let (sz, _) = stored_row(&ex.cx.se.env, &cols, old)?;
            sz
        };
        Ok(Update { entry, size, old_size, old_may_toast, changed })
    }

    pub(crate) fn placement(&self) -> crate::rowstore::Placement {
        crate::rowstore::Placement { heap_only: !self.entry }
    }
}

/// The row was updated in place of `old`, whose version stays on its page.
pub(crate) fn updated(ex: &mut Executor, td: &TableDesc, rowid: u64, old: &[Datum], update: &Update) -> Result<()> {
    let key = dead_key_buf(td.oid, rowid);
    let xid = ex.txn().request_xid();
    let mut dead = match ex.txn().get(&key)? {
        Some(value) => DeadRow::decode(&value)?,
        None => DeadRow::default(),
    };
    let (size, toast_chunks) = if update.old_may_toast {
        let (size, values) = stored_values(&ex.se().env, &stored_columns(td), old)?;
        let (mut chunks, mut chunk_bytes) = (0u64, 0u64);
        let external = values
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_ref().filter(|v| v.external.is_some() && update.changed.get(i) != Some(false)));
        for chunk in external.flat_map(|v| chunk_tuples(v.size)) {
            chunks = chunks.saturating_add(1);
            chunk_bytes = chunk_bytes.saturating_add(chunk_space(chunk));
        }
        (size, (chunks, chunk_bytes))
    } else {
        (update.old_size, (0, 0))
    };
    dead.prune_earlier(xid, max_align(update.size) as u64);
    let bucket = dead.bucket_mut(xid);
    bucket.versions += 1;
    bucket.bytes = bucket.bytes.saturating_add(max_align(size) as u64);
    bucket.entries += u64::from(update.entry);
    bucket.chunks = bucket.chunks.saturating_add(toast_chunks.0);
    bucket.chunk_bytes = bucket.chunk_bytes.saturating_add(toast_chunks.1);
    // The row is locked, so nobody else writes this key but a VACUUM, which must not wait for us.
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    ex.txn().put_fresh(&key, dead.encode_with(&mut stack, &mut heap))
}

/// Whether the index uses one of these columns: as key, in INCLUDE, in an expression or its predicate.
fn index_changed(idx: &IndexDesc, changed: &ChangedCols) -> bool {
    let column = |i: i64| usize::try_from(i).ok().and_then(|i| changed.get(i)).unwrap_or(false);
    let expression = |e: &BoundExpr| e.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::InputRef(i) if column(i64::from(*i))));
    idx.predicate.as_ref().is_some_and(expression)
        || idx.keys.iter().chain(&idx.include).any(|k| match (&k.expr, k.column) {
            (Some(e), _) => expression(e),
            (None, Some(attnum)) => column(i64::from(attnum) - 1),
            (None, None) => false,
        })
}

pub(crate) fn stored_columns(td: &TableDesc) -> Vec<StoredColumn> {
    td.cols.iter().map(|c| StoredColumn { toast_target: td.toast_target, ..StoredColumn::from(c) }).collect()
}

// ---- reading ---------------------------------------------------------------------------------------

/// The dead rows of a table in row id order.
pub(super) struct DeadRows {
    last: Vec<u8>,
    end: Bound<Vec<u8>>,
    buf: VecDeque<(u64, DeadRow)>,
    exhausted: bool,
}

impl DeadRows {
    pub(super) fn new(table: Oid) -> DeadRows {
        let (start, end) = record_range(table);
        // The key of the map, which comes first, is not a row's.
        DeadRows { last: start, end, buf: VecDeque::new(), exhausted: false }
    }

    pub(super) fn peek(&mut self, cx: &ExecContext) -> Result<Option<(u64, &DeadRow)>> {
        if self.buf.is_empty() && !self.exhausted {
            let batch = kv_scan_vec(&*cx.txn, Bound::Excluded(&self.last), self.end.as_ref().map(Vec::as_slice), BATCH)?;
            self.exhausted = batch.len() < BATCH;
            for (key, value) in batch {
                let rowid = key.get(PREFIX.len() + 4..).and_then(|k| <[u8; 8]>::try_from(k).ok()).ok_or_else(invalid_record)?;
                self.buf.push_back((u64::from_be_bytes(rowid), DeadRow::decode(&value)?));
                self.last = key;
            }
        }
        Ok(self.buf.front().map(|(id, row)| (*id, row)))
    }

    pub(super) fn next(&mut self, cx: &ExecContext) -> Result<Option<(u64, DeadRow)>> {
        self.peek(cx)?;
        Ok(self.buf.pop_front())
    }
}

/// Assigns pages to tuples.
pub(super) struct Pages {
    /// Free space an INSERT leaves on each page (`fillfactor`).
    pub(super) reserve: usize,
    pub(super) used: Vec<usize>,
    /// First page that may have room for a new tuple.
    pub(super) cursor: usize,
}

impl Pages {
    pub(super) fn page(index: usize) -> u32 {
        u32::try_from(index).unwrap_or(u32::MAX)
    }

    /// Store on `page` if it has room for it (an UPDATE may use the reserve).
    pub(super) fn try_on(&mut self, page: u32, need: usize) -> bool {
        match self.used.get_mut(page as usize) {
            Some(used) if *used + need <= CAPACITY => {
                *used += need;
                true
            }
            _ => false,
        }
    }

    /// Store on the first page with room, else on a new one, which takes any tuple.
    pub(super) fn insert(&mut self, need: usize) -> u32 {
        while let Some(used) = self.used.get_mut(self.cursor) {
            // PG `RelationGetBufferForTuple`: the room wanted is the tuple plus the fillfactor
            // reserve, but never less than a nearly empty page once that exceeds it.
            let wanted = if need + self.reserve > NEARLY_EMPTY { need.max(NEARLY_EMPTY) } else { need + self.reserve };
            if *used == 0 || *used + wanted <= CAPACITY {
                *used += need;
                return Pages::page(self.cursor);
            }
            self.cursor += 1;
        }
        self.used.push(need);
        Pages::page(self.used.len() - 1)
    }
}

/// A tuple version written by an UPDATE: it is placed when the pages of the older rows are known.
struct Later {
    rowid: u64,
    home: u32,
    need: usize,
    /// The page it would have in new storage, if it is the current version.
    live: Option<u32>,
    /// No index entry was made for it yet: a heap-only update, if it stays on the page.
    heap_only: bool,
    /// Belongs to a row whose dead versions are [`Survey::recent`].
    recent: bool,
}

/// `(row id, page)` pairs without those that repeat the page before them.
fn push_run(runs: &mut Vec<(u64, u32)>, rowid: u64, page: u32) {
    if runs.last().is_none_or(|r| r.1 != page) {
        runs.push((rowid, page));
    }
}

/// Replays the rows and dead rows of one table (module docs). Give it every row in row id order.
pub(crate) struct Survey {
    /// The table has indexes with an entry for each row.
    indexed: bool,
    map: Option<SpaceMap>,
    run: usize,
    dead: DeadRows,
    pages: Pages,
    later: Vec<Later>,
    /// Pages with a dead tuple or line pointer an index references.
    pub(super) referenced: Vec<bool>,
    /// Rows with a lower id were on all-visible pages after the last VACUUM
    /// (`RelationStats::visible_below`), and the pages that changed since.
    visible_below: u64,
    changed: Vec<bool>,
    /// Dead rows of transactions from this id on are counted apart, as recent ones, and the pages they are on.
    /// For VACUUM they are those it has to leave, for a scan those whose index entries are not marked.
    recent_from: u64,
    pub(super) recent: Vec<bool>,
    /// The first row one of those transactions inserted: VACUUM marks no page all-visible that has it or a later one.
    fresh_from: Option<u64>,
    /// Rows whose dead version needs an index entry only because the row moved off its page, and
    /// that page, in row id order.
    moved: Vec<(u64, u32)>,
    /// Pages of the live rows ([`SpaceMap::runs`]). A run also starts after each row in `later`.
    runs: Vec<(u64, u32)>,
    after_gap: bool,
    /// The live rows alone, one after the other, and whether each is on the same page there.
    compact: HeapLayout,
    is_compact: bool,
    last_rowid: u64,
    /// The rows of the TOAST table with the dead ones, and the live ones alone.
    toast: HeapLayout,
    compact_toast: HeapLayout,
    /// Pages of the former up to the last live chunk.
    toast_used: u32,
    pub(super) found: Found,
    /// Pages up to the last slot ever handed out.
    high_water: u32,
    /// Pages up to the last row, by its slot.
    live_end: u32,
    /// Table fillfactor used when laying out this survey.
    fillfactor: u32,
    /// Bytes occupied by live rows alone on each page (feeds [`VisMap`] after a clean VACUUM).
    live_used: Vec<usize>,
    /// True if any live row triggered the `NEARLY_EMPTY` threshold in [`Pages::insert`].
    saw_nearly_empty: bool,
}

/// Counts of a [`Survey`].
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Found {
    pub(super) records: u64,
    pub(super) dead_rows: u64,
    pub(super) dead_entries: u64,
    /// Those of [`Survey::recent`] rows.
    pub(super) recent_rows: u64,
    pub(super) recent_entries: u64,
    pub(super) recent_chunks: u64,
    pub(super) recent_toast_end: u32,
    pub(super) live_chunks: u64,
    pub(super) chunks: u64,
    /// Pages of the TOAST table up to the last dead chunk.
    pub(super) dead_toast_end: u32,
}

impl Survey {
    pub(crate) fn open(cx: &ExecContext, td: &TableDesc, recent_from: u64) -> Result<Survey> {
        let table = td.oid;
        let map = match cx.txn.get(&relation_key(table))? {
            Some(value) => Some(SpaceMap::decode(&value)?),
            None => None,
        };
        let visible_below = cx.se.env.snapshot().relation_stats(table).map_or(0, |s| s.visible_below);
        let fillfactor = cx.se.env.snapshot().relation(table).map_or(100, |r| fillfactor(&r.options));
        let pages = map.as_ref().map_or(0, |m| m.pages as usize);
        Ok(Survey {
            indexed: has_entries(td),
            map,
            run: 0,
            dead: DeadRows::new(table),
            pages: Pages {
                reserve: PAGE_SIZE * (100 - fillfactor.min(100) as usize) / 100,
                used: vec![0; pages],
                cursor: 0,
            },
            later: Vec::new(),
            referenced: Vec::new(),
            visible_below,
            changed: Vec::new(),
            recent_from,
            recent: Vec::new(),
            fresh_from: None,
            moved: Vec::new(),
            runs: Vec::new(),
            after_gap: false,
            compact: HeapLayout::new(fillfactor),
            is_compact: true,
            last_rowid: 0,
            toast: HeapLayout::new(100),
            compact_toast: HeapLayout::new(100),
            toast_used: 0,
            found: Found::default(),
            // A page that a rolled back insert filled stays part of the table.
            high_water: cx.txn.rows_written(table)?.map_or(0, |w| pages_of(w.versions)),
            live_end: 0,
            fillfactor,
            live_used: Vec::new(),
            saw_nearly_empty: false,
        })
    }

    /// The next row, with its tuple size and the sizes of its values in the TOAST table.
    pub(crate) fn row(&mut self, cx: &ExecContext, rowid: u64, version: &RowHeader, size: usize, external: &[usize]) -> Result<()> {
        let xmin = version.xmin;
        self.live_end = self.live_end.max(pages_of(version.slot));
        while self.dead.peek(cx)?.is_some_and(|(id, _)| id < rowid) {
            if let Some((id, dead)) = self.dead.next(cx)? {
                self.place_deleted(id, &dead);
            }
        }
        let dead = match self.dead.peek(cx)? {
            Some((id, _)) if id == rowid => self.dead.next(cx)?.map(|(_, d)| d),
            _ => None,
        };
        let need = max_align(size) + LINE_POINTER;
        let block = self.compact.place(size).0;
        let heap_only = self.indexed && dead.as_ref().is_some_and(|d| d.totals().entries == 0);
        let recent = dead.as_ref().is_some_and(|d| d.has_recent(self.recent_from));
        match dead.as_ref().and_then(|d| self.place_dead(rowid, d)) {
            Some(home) => {
                self.later.push(Later { rowid, home, need, live: Some(block), heap_only, recent });
                self.after_gap = true;
            }
            None => {
                let page = self.place_home(rowid, need);
                add_used(&mut self.live_used, page, need);
                self.saw_nearly_empty |= need + self.pages.reserve > NEARLY_EMPTY;
                if rowid >= self.visible_below {
                    flag(&mut self.changed, page);
                }
                if self.fresh_from.is_some() || xmin >= self.recent_from {
                    self.fresh_from.get_or_insert(rowid);
                    flag(&mut self.recent, page);
                }
                self.is_compact &= page == block;
                if std::mem::take(&mut self.after_gap) {
                    self.runs.push((rowid, page));
                } else {
                    push_run(&mut self.runs, rowid, page);
                }
            }
        }
        self.last_rowid = self.last_rowid.max(rowid);
        for chunk in external.iter().copied().flat_map(chunk_tuples) {
            self.toast.place(chunk);
            self.compact_toast.place(chunk);
            self.found.live_chunks += 1;
            self.found.chunks += 1;
            self.toast_used = self.toast.pages();
        }
        Ok(())
    }

    /// The page the first version of `rowid` was stored on.
    fn place_home(&mut self, rowid: u64, need: usize) -> u32 {
        if let Some(map) = self.map.as_ref().filter(|m| rowid < m.horizon) {
            while map.runs.get(self.run + 1).is_some_and(|r| r.0 <= rowid) {
                self.run += 1;
            }
            if let Some(&(_, page)) = map.runs.get(self.run).filter(|r| r.0 <= rowid)
                && self.pages.try_on(page, need) {
                    return page;
                }
        }
        self.pages.insert(need)
    }

    /// Place a row of which only dead versions are left.
    fn place_deleted(&mut self, rowid: u64, dead: &DeadRow) {
        let page = self.place_dead(rowid, dead);
        // VACUUM leaves it where it is if any dead version is still recent.
        if let Some(page) = page.filter(|_| dead.has_recent(self.recent_from)) {
            if std::mem::take(&mut self.after_gap) {
                self.runs.push((rowid, page));
            } else {
                push_run(&mut self.runs, rowid, page);
            }
        }
    }

    fn place_chunks(&mut self, chunks: u64, mut bytes: u64) {
        // Every value ends with a chunk that is not full: the bytes tell how many are.
        let full = chunk_space(FULL_CHUNK_TUPLE);
        for later in (0..chunks).rev() {
            let space = bytes.saturating_sub(later.saturating_mul(chunk_space(1))).min(full);
            bytes = bytes.saturating_sub(space);
            self.toast.place((space as usize).saturating_sub(LINE_POINTER));
        }
    }

    /// Place what a row left behind. Returns its page, or `None` when it left nothing on a page.
    fn place_dead(&mut self, rowid: u64, dead: &DeadRow) -> Option<u32> {
        let (old_sum, recent_sum) = dead.split_by_horizon(self.recent_from);
        let mut total = old_sum;
        total.merge_from(&recent_sum);
        self.found.records += 1;
        self.found.dead_rows += total.versions + total.stubs;
        self.found.dead_entries += total.entries;
        self.found.chunks += total.chunks;
        self.found.recent_rows += recent_sum.versions + recent_sum.stubs;
        self.found.recent_entries += recent_sum.entries;
        self.found.recent_chunks += recent_sum.chunks;
        if old_sum.chunks > 0 {
            self.place_chunks(old_sum.chunks, old_sum.chunk_bytes);
            self.found.dead_toast_end = self.toast.pages();
        }
        if recent_sum.chunks > 0 {
            self.place_chunks(recent_sum.chunks, recent_sum.chunk_bytes);
            self.found.dead_toast_end = self.toast.pages();
            self.found.recent_toast_end = self.toast.pages();
        }
        self.last_rowid = self.last_rowid.max(rowid);
        if dead.left > 0 {
            let left_recent = dead.left_xid >= self.recent_from;
            let page = u32::try_from(dead.left_page).unwrap_or(u32::MAX);
            let pointers = usize::try_from(dead.left).unwrap_or(CAPACITY).saturating_mul(LINE_POINTER);
            // A page that VACUUM has since truncated holds nothing.
            if self.pages.try_on(page, pointers.min(CAPACITY)) {
                self.found.dead_rows += dead.left;
                self.found.dead_entries += dead.left;
                if left_recent {
                    self.found.recent_rows += dead.left;
                    self.found.recent_entries += dead.left;
                }
                flag(if left_recent { &mut self.recent } else { &mut self.referenced }, page);
                flag(&mut self.changed, page);
            }
        }
        if !total.has_heap() {
            return None;
        }
        let bytes = total.bytes.checked_div(total.versions).unwrap_or(total.hole);
        let version = usize::try_from(bytes).unwrap_or(CAPACITY).clamp(1, CAPACITY - LINE_POINTER);
        let stubs = usize::try_from(total.stubs).unwrap_or(CAPACITY).saturating_mul(LINE_POINTER).min(CAPACITY);
        let first = if total.versions > 0 { version + LINE_POINTER } else { 0 };
        let home = self.place_home(rowid, (stubs + first).min(CAPACITY));
        let older = total.versions.saturating_sub(1).saturating_add(total.hole.div_ceil(version as u64));
        let recent_older = if recent_sum.has_heap() {
            recent_sum.versions.saturating_sub(1).saturating_add(recent_sum.hole.div_ceil(version as u64)).min(older)
        } else {
            0
        };
        let old_older = older.saturating_sub(recent_older);
        for i in 0..older {
            self.later.push(Later { rowid, home, need: version + LINE_POINTER, live: None, heap_only: false, recent: i >= old_older });
        }
        if recent_sum.has_heap() {
            flag(&mut self.recent, home);
        }
        if old_sum.entries > 0 {
            flag(&mut self.referenced, home);
        }
        flag(&mut self.changed, home);
        Some(home)
    }

    pub(crate) fn finish(mut self, cx: &ExecContext) -> Result<HeapSpace> {
        while let Some((rowid, dead)) = self.dead.next(cx)? {
            self.place_deleted(rowid, &dead);
        }
        for l in std::mem::take(&mut self.later) {
            let page = if self.pages.try_on(l.home, l.need) { l.home } else { self.pages.insert(l.need) };
            flag(&mut self.changed, page);
            if l.recent || l.live.is_some() && self.fresh_from.is_some_and(|first| l.rowid >= first) {
                flag(&mut self.recent, page);
            }
            if let Some(block) = l.live {
                add_used(&mut self.live_used, page, l.need);
                self.saw_nearly_empty |= l.need + self.pages.reserve > NEARLY_EMPTY;
                self.is_compact &= page == block;
                self.runs.push((l.rowid, page));
                if l.heap_only && page != l.home {
                    // On another page the version needs index entries of its own.
                    self.found.dead_entries += 1;
                    if l.recent {
                        self.found.recent_entries += 1;
                    } else {
                        flag(&mut self.referenced, l.home);
                        self.moved.push((l.rowid, l.home));
                    }
                }
            }
        }
        self.runs.sort_unstable();
        let mut runs = Vec::new();
        self.runs.iter().for_each(|&(rowid, page)| push_run(&mut runs, rowid, page));
        let found = self.found;
        let old = self.map.as_ref().map(|m| m.toast).unwrap_or_default();
        Ok(HeapSpace {
            // Once rows were updated, deleted or vacuumed, the space they left is taken again, which the
            // records tell and the slots do not. No row is past the end, by its slot.
            pages: match &self.map {
                None if found.records == 0 => Pages::page(self.pages.used.len()).max(self.high_water),
                _ => Pages::page(self.pages.used.len()),
            }
            .max(self.live_end),
            live_end: self.live_end,
            runs,
            referenced: self.referenced,
            visible_below: self.visible_below,
            changed: self.changed,
            recent_from: self.recent_from,
            recent: self.recent,
            fresh_from: self.fresh_from,
            moved: self.moved,
            compact: self.is_compact.then(|| self.compact.pages()),
            compact_pages: self.compact.pages(),
            horizon: self.last_rowid.saturating_add(1),
            toast: ToastSpace {
                heap: old.heap.max(self.toast.pages()),
                used: if found.live_chunks == 0 { 0 } else { old.used.max(self.toast_used) },
                index: old.index.max(btree_pages(found.chunks, 8)),
                dead: old.dead,
            },
            compact_toast: ToastSpace {
                heap: self.compact_toast.pages(),
                used: self.compact_toast.pages(),
                index: btree_pages(found.live_chunks, 8),
                dead: 0,
            },
            found,
            map: self.map,
            high_water: self.high_water,
            fillfactor: self.fillfactor,
            cursor: Pages::page(self.pages.cursor),
            live_used: self.live_used,
            saw_nearly_empty: self.saw_nearly_empty,
        })
    }
}

fn add_used(used: &mut Vec<usize>, page: u32, need: usize) {
    let page = page as usize;
    if used.len() <= page {
        used.resize(page + 1, 0);
    }
    used[page] += need;
}

/// Pages of a table whose last slot is `slot` (0 = none).
fn pages_of(slot: u64) -> u32 {
    slot.checked_sub(1).map_or(0, |index| u32::try_from(index / ROWS_PER_BLOCK + 1).unwrap_or(u32::MAX))
}

pub(super) fn flag(pages: &mut Vec<bool>, page: u32) {
    let page = page as usize;
    if pages.len() <= page {
        pages.resize(page + 1, false);
    }
    pages[page] = true;
}

/// Dead rows of transactions with a lower id are gone for every session that reads `table`.
pub(crate) fn removable_before(cx: &ExecContext, table: Oid) -> u64 {
    let temporary = cx.se.env.snapshot().relation(table).is_some_and(|r| r.persistence == Persistence::Temp);
    cx.txn.removable_before(temporary)
}

/// [`removable_before`] for the VACUUM of `table`.
pub(crate) fn vacuum_removable_before(cx: &ExecContext, table: Oid) -> u64 {
    let temporary = cx.se.env.snapshot().relation(table).is_some_and(|r| r.persistence == Persistence::Temp);
    cx.txn.vacuum_removable_before(temporary)
}

/// Survey the rows of `td`, handing each with its version to `each`. Dead rows of transactions from
/// `recent_from` on are counted apart.
pub(crate) fn survey(
    ex: &mut Executor,
    td: &TableDesc,
    recent_from: u64,
    mut each: impl FnMut(&RowHeader, Vec<Datum>, usize),
) -> Result<HeapSpace> {
    let columns = stored_columns(td);
    let mut survey = Survey::open(ex.cx, td, recent_from)?;
    let mut cursor = HeapCursor::by_rowid(td.oid);
    let mut ticks = 0u32;
    while let Some((rowid, version, row)) = cursor.next_version(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let written = columns_as_written(&columns, &cursor.long_values);
        let (size, external) = stored_row(&ex.se().env, &written, &row)?;
        survey.row(ex.cx, rowid, &version, size, &external)?;
        each(&version, row, size);
    }
    survey.finish(ex.cx)
}
