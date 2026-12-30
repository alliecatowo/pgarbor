//! Space of a table that holds no visible row: dead row versions, and pages VACUUM emptied.
//!
//! PostgreSQL never moves a row version once it is on a page. A DELETE leaves the row where it is, an
//! UPDATE writes a new version next to it or at the end, and the file only shrinks when VACUUM finds the
//! last pages empty. PGArbor's rows live in a tree without such space, so what PostgreSQL's pages would
//! still hold is recorded beside the rows, in the same transaction and the same branch.
//!
//! ## Keys (space 3, amendment `exec-heap-space`)
//! `[0,0,0,3] "spc:" [relation u32 BE]` followed by
//! * nothing: for a table its [`SpaceMap`], written by VACUUM; for an index its [`IndexSpace`];
//! * `[row id u64 BE]`: the [`DeadRow`] of a row that was deleted or updated since the last VACUUM.
//!
//! Neither exists for a table that was only inserted into. New storage (TRUNCATE, VACUUM FULL, a rewriting
//! ALTER TABLE) removes them all.
//!
//! ## From records to pages
//! [`Survey`] replays the table in row id order, which is insertion order. Rows VACUUM has seen are on the
//! page the map gives them; later ones fill the space it freed and then extend the table; the current
//! version of an updated row stays on its page if there is room, else it is stored like a new row.
//!
//! VACUUM removes the dead versions no session can still see ([`removable_before`]); the buckets of the
//! others stay as they are. Dead versions of one row are grouped in per-transaction buckets so older ones
//! are reclaimed independently even while a later update is still recent. Pages with those, or with rows
//! some session does not see yet, are not marked all-visible.
//!
//! Limits: new storage (VACUUM FULL, CLUSTER) leaves out dead rows other sessions still see;
//! a transaction that rolls back leaves no dead rows here; an UPDATE or DELETE that runs at the same
//! time as a VACUUM of the table may be forgotten by it or counted once more; and page pruning is taken to
//! make room for the next update of the same row, where PostgreSQL needs the page to be nearly full first.
use std::ops::Bound;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::physical::{
    chunk_tuples, max_align, stored_values, StoredColumn, FULL_CHUNK_TUPLE, LINE_POINTER,
    PAGE_HEADER, PAGE_SIZE,
};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::txn::kv_scan_vec;

const PREFIX: &[u8; 8] = b"\0\0\0\x03spc:";
/// Separate space-3 prefix for [`VisMap`] so `has_records` / `has_any_records` over `PREFIX` stay untouched.
const VIS_PREFIX: &[u8; 8] = b"\0\0\0\x03vis:";
/// Cap on dirty/new rows replayed by [`try_incremental_visibility`] before falling back to a full survey.
const INCREMENTAL_LIMIT: usize = 1024;
/// Bytes of a page for tuples and their line pointers.
const CAPACITY: usize = PAGE_SIZE - PAGE_HEADER;
/// PG `MaxHeapTupleSize`: a page minus its header and one line pointer.
const MAX_HEAP_TUPLE: usize = PAGE_SIZE - 32;
/// PG `nearlyEmptyFreeSpace` (hio.c): a page this empty counts as empty for a large tuple, so a
/// low-fillfactor table does not extend the relation for every such tuple.
const NEARLY_EMPTY: usize = MAX_HEAP_TUPLE - (291 / 8) * 4;
/// Records read at a time.
const BATCH: usize = 256;
/// `REL_TRUNCATE_MINIMUM` and `REL_TRUNCATE_FRACTION`: the empty pages worth returning.
const TRUNCATE_MINIMUM: u32 = 1000;
const TRUNCATE_FRACTION: u32 = 16;

fn relation_key(relation: Oid) -> Vec<u8> {
    let mut key = PREFIX.to_vec();
    key.extend_from_slice(&relation.to_be_bytes());
    key
}

fn vis_key(table: Oid) -> [u8; 12] {
    let mut key = [0u8; 12];
    key[..8].copy_from_slice(VIS_PREFIX);
    key[8..12].copy_from_slice(&table.to_be_bytes());
    key
}

fn dead_key_buf(table: Oid, rowid: u64) -> [u8; 20] {
    let mut key = [0u8; 20];
    key[..8].copy_from_slice(PREFIX);
    key[8..12].copy_from_slice(&table.to_be_bytes());
    key[12..20].copy_from_slice(&rowid.to_be_bytes());
    key
}

/// Every record of `relation`: the bounds of a scan.
pub(crate) fn record_range(relation: Oid) -> (Vec<u8>, Bound<Vec<u8>>) {
    let next = relation.checked_add(1).map_or_else(|| Bound::Excluded(b"\0\0\0\x03spc;".to_vec()), |r| Bound::Excluded(relation_key(r)));
    (relation_key(relation), next)
}

// ---- records ---------------------------------------------------------------------------------------

fn put_number_buf(out: &mut [u8], pos: &mut usize, mut v: u64) {
    while v >= 0x80 {
        out[*pos] = (v & 0x7f) as u8 | 0x80;
        *pos += 1;
        v >>= 7;
    }
    out[*pos] = v as u8;
    *pos += 1;
}

fn put_number(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn encode(numbers: impl IntoIterator<Item = u64>) -> Vec<u8> {
    let mut out = Vec::new();
    numbers.into_iter().for_each(|n| put_number(&mut out, n));
    out
}

struct Numbers<'a>(&'a [u8]);

impl Numbers<'_> {
    fn next(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.0.split_first().ok_or_else(invalid_record)?;
            self.0 = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(invalid_record())
    }

    fn next_u32(&mut self) -> Result<u32> {
        u32::try_from(self.next()?).map_err(|_| invalid_record())
    }

    fn end(self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { Err(invalid_record()) }
    }
}

fn invalid_record() -> PgError {
    PgError::corruption("invalid heap space record")
}

/// Dead versions of one row ended by a single transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DeadBucket {
    /// The transaction that ended these dead versions (`Txn::request_xid`; in older files the id it had
    /// before its first write, which is lower).
    xid: u64,
    /// Dead versions that still have their storage, and its bytes with alignment.
    versions: u64,
    bytes: u64,
    /// Bytes of older versions that page pruning gave back to the page.
    hole: u64,
    /// Line pointers whose tuple is gone but which an index may still reference (`LP_DEAD`).
    stubs: u64,
    /// Index entries of dead versions, in each index of the table.
    entries: u64,
    /// TOAST chunks of dead versions, and the bytes they and their line pointers take.
    chunks: u64,
    chunk_bytes: u64,
}

impl DeadBucket {
    fn is_empty(&self) -> bool {
        DeadBucket { xid: 0, ..*self } == DeadBucket::default()
    }

    fn merge_from(&mut self, other: &DeadBucket) {
        self.xid = self.xid.max(other.xid);
        self.versions = self.versions.saturating_add(other.versions);
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.hole = self.hole.saturating_add(other.hole);
        self.stubs = self.stubs.saturating_add(other.stubs);
        self.entries = self.entries.saturating_add(other.entries);
        self.chunks = self.chunks.saturating_add(other.chunks);
        self.chunk_bytes = self.chunk_bytes.saturating_add(other.chunk_bytes);
    }

    fn has_heap(&self) -> bool {
        self.versions + self.stubs + self.hole > 0
    }
}

/// Cap on distinct transaction buckets kept for one row id.
const MAX_DEAD_BUCKETS: usize = 64;
/// Non-canonical LEB128 prefix tagging v2 bucketed [`DeadRow`] records (never emitted by `put_number`).
const V2_TAG: [u8; 2] = [0x80, 0x00];

/// What one row id leaves behind on the pages, grouped by ending transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DeadRow {
    /// Per-transaction buckets, sorted ascending by `xid` (no empty buckets).
    buckets: Vec<DeadBucket>,
    /// Index entries of versions that VACUUM left behind on a page the row has since moved off,
    /// that page, and the latest transaction of those versions. Their line pointers are all that is left there.
    left: u64,
    left_page: u64,
    left_xid: u64,
}

/// Bytes a row of a TOAST table takes on its page.
const fn chunk_space(tuple: usize) -> u64 {
    (max_align(tuple) + LINE_POINTER) as u64
}

impl DeadRow {
    fn encode_with<'a>(&self, stack: &'a mut [u8; 128], heap: &'a mut Vec<u8>) -> &'a [u8] {
        // Single-bucket (or empty) rows with no differing `left_xid` stay in the compact v1 format.
        if self.buckets.len() <= 1 && (self.left == 0 || self.buckets.is_empty() || self.left_xid == self.buckets[0].xid) {
            let b = self.buckets.first().copied().unwrap_or_default();
            let xid = if self.buckets.is_empty() { self.left_xid } else { b.xid };
            let mut pos = 0usize;
            for n in [xid, b.versions, b.bytes, b.hole, b.stubs, b.entries, b.chunks, self.left, self.left_page, b.chunk_bytes] {
                put_number_buf(stack, &mut pos, n);
            }
            return &stack[..pos];
        }
        heap.clear();
        heap.extend_from_slice(&V2_TAG);
        for n in [self.left, self.left_page, self.left_xid, self.buckets.len() as u64] {
            put_number(heap, n);
        }
        for b in &self.buckets {
            for n in [b.xid, b.versions, b.bytes, b.hole, b.stubs, b.entries, b.chunks, b.chunk_bytes] {
                put_number(heap, n);
            }
        }
        heap.as_slice()
    }

    fn decode(value: &[u8]) -> Result<DeadRow> {
        if let Some(body) = value.strip_prefix(&V2_TAG) {
            let mut n = Numbers(body);
            let left = n.next()?;
            let left_page = n.next()?;
            let left_xid = n.next()?;
            let count = usize::try_from(n.next()?).map_err(|_| invalid_record())?;
            let remaining_nums = n.0.iter().filter(|&&byte| byte & 0x80 == 0).count();
            if count == 0 || remaining_nums != count.saturating_mul(8) {
                return Err(invalid_record());
            }
            let mut row = DeadRow {
                buckets: Vec::with_capacity(count.min(MAX_DEAD_BUCKETS)),
                left,
                left_page,
                left_xid,
            };
            for _ in 0..count {
                let b = DeadBucket {
                    xid: n.next()?,
                    versions: n.next()?,
                    bytes: n.next()?,
                    hole: n.next()?,
                    stubs: n.next()?,
                    entries: n.next()?,
                    chunks: n.next()?,
                    chunk_bytes: n.next()?,
                };
                if !b.is_empty() {
                    row.bucket_mut(b.xid).merge_from(&b);
                }
            }
            n.end()?;
            return Ok(row);
        }
        let mut n = Numbers(value);
        let xid = n.next()?;
        let mut b = DeadBucket {
            xid,
            versions: n.next()?,
            bytes: n.next()?,
            hole: n.next()?,
            stubs: n.next()?,
            entries: n.next()?,
            chunks: n.next()?,
            chunk_bytes: 0,
        };
        // Records of older files end here or after one of the two later additions.
        let rest = n.0.iter().filter(|&&byte| byte & 0x80 == 0).count();
        let (mut left, mut left_page) = (0, 0);
        if rest >= 2 {
            left = n.next()?;
            left_page = n.next()?;
        }
        b.chunk_bytes = if n.0.is_empty() { b.chunks.saturating_mul(chunk_space(FULL_CHUNK_TUPLE)) } else { n.next()? };
        n.end()?;
        let left_xid = if left > 0 { xid } else { 0 };
        let buckets = if b.is_empty() { Vec::new() } else { vec![b] };
        Ok(DeadRow { buckets, left, left_page, left_xid })
    }

    fn bucket_mut(&mut self, xid: u64) -> &mut DeadBucket {
        match self.buckets.binary_search_by_key(&xid, |b| b.xid) {
            Ok(idx) => &mut self.buckets[idx],
            Err(idx) => {
                let insert_at = if self.buckets.len() >= MAX_DEAD_BUCKETS {
                    // Coalesce the two oldest buckets so recent transactions keep per-xid granularity.
                    let oldest = self.buckets.remove(0);
                    self.buckets[0].merge_from(&oldest);
                    idx.saturating_sub(1)
                } else {
                    idx
                };
                self.buckets.insert(insert_at, DeadBucket { xid, ..DeadBucket::default() });
                &mut self.buckets[insert_at]
            }
        }
    }

    /// Page pruning takes back storage of versions left by earlier transactions, reusing `credit`
    /// bytes for a new version (0 for DELETE), and keeps a line pointer for each indexed one.
    fn prune_earlier(&mut self, xid: u64, mut credit: u64) {
        for b in &mut self.buckets {
            if b.xid == xid {
                continue;
            }
            b.stubs = b.entries;
            if b.bytes > 0 {
                let take = b.bytes.min(credit);
                credit -= take;
                b.hole = b.hole.saturating_add(b.bytes - take);
                b.bytes = 0;
                b.versions = 0;
            }
        }
        if credit > 0 {
            for b in &mut self.buckets {
                if b.xid == xid {
                    continue;
                }
                let take = b.hole.min(credit);
                b.hole -= take;
                credit -= take;
                if credit == 0 {
                    break;
                }
            }
        }
        self.buckets.retain(|b| !b.is_empty());
    }

    fn totals(&self) -> DeadBucket {
        let mut total = DeadBucket::default();
        for b in &self.buckets {
            total.merge_from(b);
        }
        total
    }

    fn split_by_horizon(&self, recent_from: u64) -> (DeadBucket, DeadBucket) {
        let (mut old, mut recent) = (DeadBucket::default(), DeadBucket::default());
        for b in &self.buckets {
            if b.xid >= recent_from {
                recent.merge_from(b);
            } else {
                old.merge_from(b);
            }
        }
        (old, recent)
    }

    fn has_recent(&self, recent_from: u64) -> bool {
        self.buckets.last().is_some_and(|b| b.xid >= recent_from)
            || (self.left > 0 && self.left_xid >= recent_from)
    }

    fn is_empty(&self) -> bool {
        self.buckets.is_empty() && self.left == 0
    }
}

/// The TOAST table of a heap, in pages.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ToastSpace {
    heap: u32,
    /// Pages up to the last one with a live chunk.
    used: u32,
    index: u32,
    /// Pages up to the last one with a dead line pointer that VACUUM left for the TOAST index.
    dead: u32,
}

/// Where VACUUM left the rows of a table.
#[derive(Clone, Debug, Default, PartialEq)]
struct SpaceMap {
    pages: u32,
    /// Rows with a lower id are on those pages.
    horizon: u64,
    /// `(row id, page)`: a row is on the page of the last pair that is not after it.
    runs: Vec<(u64, u32)>,
    toast: ToastSpace,
}

impl SpaceMap {
    fn encode(&self) -> Vec<u8> {
        let t = &self.toast;
        let head = [u64::from(self.pages), self.horizon, t.heap.into(), t.used.into(), t.index.into(), t.dead.into(), self.runs.len() as u64];
        let mut before = 0;
        let runs = self.runs.iter().flat_map(|&(rowid, page)| {
            let step = rowid.wrapping_sub(before);
            before = rowid;
            [step, u64::from(page)]
        });
        encode(head.into_iter().chain(runs))
    }

    fn decode(value: &[u8]) -> Result<SpaceMap> {
        let mut n = Numbers(value);
        let (pages, horizon) = (n.next_u32()?, n.next()?);
        let toast = ToastSpace { heap: n.next_u32()?, used: n.next_u32()?, index: n.next_u32()?, dead: n.next_u32()? };
        let count = n.next()?;
        let mut runs = Vec::new();
        let mut rowid = 0u64;
        for _ in 0..count {
            rowid = rowid.checked_add(n.next()?).ok_or_else(invalid_record)?;
            let page = n.next_u32()?;
            if page >= pages {
                return Err(invalid_record());
            }
            runs.push((rowid, page));
        }
        n.end()?;
        Ok(SpaceMap { pages, horizon, runs, toast })
    }
}

/// Compact per-page state written by a clean VACUUM (every page all-visible, no dead rows left),
/// allowing [`Visibility::of`] to replay only dirty and newly inserted rows.
#[derive(Clone, Debug, PartialEq)]
struct VisMap {
    pages: u32,
    visible_below: u64,
    fillfactor: u32,
    /// `Pages::cursor` after placing all live rows `< visible_below` (`0` when a [`SpaceMap`] is kept).
    cursor: u32,
    runs: Vec<(u64, u32)>,
    used: Vec<u16>,
}

impl VisMap {
    fn encode(&self) -> Vec<u8> {
        let head = [
            u64::from(self.pages),
            self.visible_below,
            u64::from(self.fillfactor),
            u64::from(self.cursor),
            self.runs.len() as u64,
        ];
        let mut before = 0u64;
        let runs = self.runs.iter().flat_map(|&(rowid, page)| {
            let step = rowid.wrapping_sub(before);
            before = rowid;
            [step, u64::from(page)]
        });
        let used = self.used.iter().map(|&u| u64::from(u));
        encode(head.into_iter().chain(runs).chain(used))
    }

    fn decode(value: &[u8]) -> Result<VisMap> {
        let mut n = Numbers(value);
        let pages = n.next_u32()?;
        let visible_below = n.next()?;
        let fillfactor = n.next_u32()?;
        let cursor = n.next_u32()?;
        let run_count = n.next()?;
        if pages == 0 || cursor >= pages {
            return Err(invalid_record());
        }
        let mut runs = Vec::with_capacity(usize::try_from(run_count).unwrap_or(0).min(1024));
        let mut rowid = 0u64;
        for _ in 0..run_count {
            rowid = rowid.checked_add(n.next()?).ok_or_else(invalid_record)?;
            let page = n.next_u32()?;
            if page >= pages {
                return Err(invalid_record());
            }
            runs.push((rowid, page));
        }
        let mut used = Vec::with_capacity(usize::try_from(pages).unwrap_or(0).min(1024));
        for _ in 0..pages {
            let bytes = u16::try_from(n.next()?).map_err(|_| invalid_record())?;
            if usize::from(bytes) > CAPACITY {
                return Err(invalid_record());
            }
            used.push(bytes);
        }
        n.end()?;
        Ok(VisMap { pages, visible_below, fillfactor, cursor, runs, used })
    }
}

/// An index that may have more pages than its entries need.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct IndexSpace {
    pages: u32,
    /// Dead entries of the table when the index was built, which it never had.
    missing: u64,
}

impl IndexSpace {
    fn read(cx: &ExecContext, index: Oid) -> Result<IndexSpace> {
        let Some(value) = cx.txn.get(&relation_key(index))? else { return Ok(IndexSpace::default()) };
        let mut n = Numbers(&value);
        let space = IndexSpace { pages: n.next_u32()?, missing: n.next()? };
        n.end()?;
        Ok(space)
    }

    fn write(self, cx: &mut ExecContext, index: Oid) -> Result<()> {
        put_or_delete(cx, &relation_key(index), (self != IndexSpace::default()).then(|| encode([self.pages.into(), self.missing])))
    }
}

/// Store a record that only VACUUM and DDL write; `None` removes it.
fn put_or_delete(cx: &mut ExecContext, key: &[u8], value: Option<Vec<u8>>) -> Result<()> {
    match value {
        Some(v) => cx.txn.put(key, &v),
        None if cx.txn.get(key)?.is_some() => cx.txn.delete(key).map(|_| ()),
        None => Ok(()),
    }
}

// ---- changes ---------------------------------------------------------------------------------------

/// Whether `relation` currently has any `heap_space` records (map or dead rows).
pub(crate) fn has_any_records(ex: &mut Executor, relation: Oid) -> Result<bool> {
    let (start, end) = record_range(relation);
    Ok(!kv_scan_vec(&*ex.txn(), Bound::Included(start.as_slice()), end.as_ref().map(Vec::as_slice), 1)?.is_empty())
}

/// Precomputed table metadata reused across rows by [`deleted_with_cache`].
pub(crate) struct DeleteMeta<'a> {
    pub(crate) cols: &'a [StoredColumn],
    pub(crate) has_entries: bool,
    pub(crate) has_toast: bool,
    pub(crate) assume_absent: bool,
}

/// The row was deleted; `old` is its last stored image.
pub(crate) fn deleted(ex: &mut Executor, td: &TableDesc, rowid: u64, old: &[Datum]) -> Result<()> {
    let cols = stored_columns(td);
    let meta = DeleteMeta { cols: &cols, has_entries: has_entries(td), has_toast: true, assume_absent: false };
    deleted_with_cache(ex, td, meta, rowid, old)
}

/// Fast path for bulk `DELETE`: reuses precomputed `cols`, `has_entries`, `has_toast`, and skips
/// the per-row `DeadRow` point lookup when `assume_absent` proved no `spc:` records existed for
/// `td.oid` at statement start.
pub(crate) fn deleted_with_cache(
    ex: &mut Executor,
    td: &TableDesc,
    meta: DeleteMeta<'_>,
    rowid: u64,
    old: &[Datum],
) -> Result<()> {
    let DeleteMeta { cols, has_entries: entry, has_toast, assume_absent } = meta;
    let (size, values) = stored_values(&ex.se().env, cols, old)?;
    let key = dead_key_buf(td.oid, rowid);
    let xid = ex.txn().request_xid();
    let mut dead = if assume_absent {
        DeadRow::default()
    } else {
        match ex.txn().get(&key)? {
            Some(value) => DeadRow::decode(&value)?,
            None => DeadRow::default(),
        }
    };
    dead.prune_earlier(xid, 0);
    let bucket = dead.bucket_mut(xid);
    bucket.versions += 1;
    bucket.bytes = bucket.bytes.saturating_add(max_align(size) as u64);
    bucket.entries += u64::from(entry);
    if has_toast {
        let external = values.iter().filter_map(|v| v.as_ref().filter(|v| v.external.is_some()));
        for chunk in external.flat_map(|v| chunk_tuples(v.size)) {
            bucket.chunks = bucket.chunks.saturating_add(1);
            bucket.chunk_bytes = bucket.chunk_bytes.saturating_add(chunk_space(chunk));
        }
    }
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    ex.txn().put_fresh(&key, dead.encode_with(&mut stack, &mut heap))
}

/// Whether an index of the table has an entry for each row version.
pub(crate) fn has_entries(td: &TableDesc) -> bool {
    td.indexes.iter().chain(&td.unfinished).any(|i| i.method != IndexMethod::Brin)
}

#[path = "heap_space_vacuum.rs"]
mod heap_space_vacuum;
#[path = "heap_space_survey.rs"]
mod heap_space_survey;

pub(crate) use heap_space_vacuum::{
    removable_before, stored_columns, survey, updated, vacuum_removable_before, Survey, Update,
};
#[cfg(test)]
use heap_space_vacuum::ChangedCols;
use heap_space_vacuum::{DeadRows, Found, Pages};
pub(crate) use heap_space_survey::{
    dead_entries, forget, has_records, index_built, mark_dead_entries, relation_pages, Cleanup,
    HeapSpace, Vacuumed, Visibility,
};
use heap_space_survey::fillfactor;
#[cfg(test)]
use heap_space_survey::try_incremental_visibility;
#[cfg(test)]
use pgarbor_sql::ir::IndexCleanup;
#[cfg(test)]
use crate::runtime::Runtime;
#[cfg(test)]
use crate::tabledesc;

#[cfg(test)] #[test]
fn changed_cols_tracks_mismatched_lengths() {
    let cc = ChangedCols::of(&[Datum::Int4(1)], &[Datum::Int4(1), Datum::Int4(2)]);
    assert_eq!((cc.get(0), cc.get(1), cc.get(2)), (Some(false), Some(true), None));
    let wide = ChangedCols::of(&vec![Datum::Int4(0); 65], &vec![Datum::Int4(0); 66]);
    assert_eq!((wide.get(64), wide.get(65), wide.get(66)), (Some(false), Some(true), None));
}
#[cfg(test)] #[path = "heap_space_tests.rs"] mod pages_tests;
