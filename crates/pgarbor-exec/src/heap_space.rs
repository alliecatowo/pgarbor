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
use std::collections::VecDeque;
use std::ops::Bound;

use pgarbor_catalog::model::stats::index_pages;
use pgarbor_catalog::model::{IndexMethod, Persistence};
use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{Oid, PgError, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, ExprKind, IndexCleanup};
use pgarbor_types::physical::{
    btree_dedup_pages, btree_pages, chunk_tuples, max_align, stored_row, stored_values, typical_width, HeapLayout, StoredColumn, FULL_CHUNK_TUPLE, LINE_POINTER,
    PAGE_HEADER, PAGE_SIZE,
};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::rowstore::{row_key, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, IndexDesc, TableDesc};
use crate::toast::columns_as_written;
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

/// The row was deleted; `old` is its last stored image.
pub(crate) fn deleted(ex: &mut Executor, td: &TableDesc, rowid: u64, old: &[Datum]) -> Result<()> {
    let cols = stored_columns(td);
    deleted_with_cache(ex, td, &cols, has_entries(td), true, false, rowid, old)
}

/// Fast path for bulk `DELETE`: reuses precomputed `cols`, `has_entries`, `has_toast`, and skips
/// the per-row `DeadRow` point lookup when `assume_absent` proved no `spc:` records existed for
/// `td.oid` at statement start.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deleted_with_cache(
    ex: &mut Executor,
    td: &TableDesc,
    cols: &[StoredColumn],
    entry: bool,
    has_toast: bool,
    assume_absent: bool,
    rowid: u64,
    old: &[Datum],
) -> Result<()> {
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

/// Inline column-change mask (avoids heap allocation for tables with <= 64 columns).
#[derive(Clone, Debug)]
enum ChangedCols {
    Mask { mask: u64, len: u8 },
    Vec(Vec<bool>),
}

impl ChangedCols {
    fn of(old: &[Datum], new: &[Datum]) -> Self {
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
    fn get(&self, i: usize) -> Option<bool> {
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
struct DeadRows {
    last: Vec<u8>,
    end: Bound<Vec<u8>>,
    buf: VecDeque<(u64, DeadRow)>,
    exhausted: bool,
}

impl DeadRows {
    fn new(table: Oid) -> DeadRows {
        let (start, end) = record_range(table);
        // The key of the map, which comes first, is not a row's.
        DeadRows { last: start, end, buf: VecDeque::new(), exhausted: false }
    }

    fn peek(&mut self, cx: &ExecContext) -> Result<Option<(u64, &DeadRow)>> {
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

    fn next(&mut self, cx: &ExecContext) -> Result<Option<(u64, DeadRow)>> {
        self.peek(cx)?;
        Ok(self.buf.pop_front())
    }
}

/// Assigns pages to tuples.
struct Pages {
    /// Free space an INSERT leaves on each page (`fillfactor`).
    reserve: usize,
    used: Vec<usize>,
    /// First page that may have room for a new tuple.
    cursor: usize,
}

impl Pages {
    fn page(index: usize) -> u32 {
        u32::try_from(index).unwrap_or(u32::MAX)
    }

    /// Store on `page` if it has room for it (an UPDATE may use the reserve).
    fn try_on(&mut self, page: u32, need: usize) -> bool {
        match self.used.get_mut(page as usize) {
            Some(used) if *used + need <= CAPACITY => {
                *used += need;
                true
            }
            _ => false,
        }
    }

    /// Store on the first page with room, else on a new one, which takes any tuple.
    fn insert(&mut self, need: usize) -> u32 {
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
    referenced: Vec<bool>,
    /// Rows with a lower id were on all-visible pages after the last VACUUM
    /// (`RelationStats::visible_below`), and the pages that changed since.
    visible_below: u64,
    changed: Vec<bool>,
    /// Dead rows of transactions from this id on are counted apart, as recent ones, and the pages they are on.
    /// For VACUUM they are those it has to leave, for a scan those whose index entries are not marked.
    recent_from: u64,
    recent: Vec<bool>,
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
    found: Found,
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
struct Found {
    records: u64,
    dead_rows: u64,
    dead_entries: u64,
    /// Those of [`Survey::recent`] rows.
    recent_rows: u64,
    recent_entries: u64,
    recent_chunks: u64,
    recent_toast_end: u32,
    live_chunks: u64,
    chunks: u64,
    /// Pages of the TOAST table up to the last dead chunk.
    dead_toast_end: u32,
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
            if let Some(&(_, page)) = map.runs.get(self.run).filter(|r| r.0 <= rowid) {
                if self.pages.try_on(page, need) {
                    return page;
                }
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
        let bytes = if total.versions > 0 { total.bytes / total.versions } else { total.hole };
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

fn flag(pages: &mut Vec<bool>, page: u32) {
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
fn try_incremental_visibility(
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
    compact: Option<u32>,
    live_end: u32,
    runs: Vec<(u64, u32)>,
    referenced: Vec<bool>,
    visible_below: u64,
    changed: Vec<bool>,
    recent_from: u64,
    recent: Vec<bool>,
    fresh_from: Option<u64>,
    moved: Vec<(u64, u32)>,
    /// First row id no row of the table has had.
    pub horizon: u64,
    toast: ToastSpace,
    compact_toast: ToastSpace,
    found: Found,
    map: Option<SpaceMap>,
    /// Pages up to the last slot ever handed out.
    high_water: u32,
    fillfactor: u32,
    cursor: u32,
    live_used: Vec<usize>,
    saw_nearly_empty: bool,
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
    table: Oid,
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
    main: bool,
    toast: bool,
    /// Dead line pointers and index entries stay.
    keep_entries: bool,
    /// Dead rows from this transaction on stay.
    recent_from: u64,
    moved: Vec<(u64, u32)>,
    records: bool,
    map: Option<SpaceMap>,
    vis_map: Option<VisMap>,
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

    fn vacuum_dead_row(&self, rowid: u64, row: &DeadRow) -> DeadRow {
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
        if self.main && self.keep_entries {
            if let Some(old_xid) = old_max_xid {
                if let Some(&(_, page)) = self.moved.binary_search_by_key(&rowid, |m| m.0).ok().and_then(|i| self.moved.get(i)) {
                    // A later move counts on the page of the first.
                    if left == 0 {
                        left_page = page.into();
                    }
                    left += 1;
                    left_xid = left_xid.max(old_xid);
                }
            }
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
            if ticks % 1024 == 0 {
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

fn fillfactor(options: &[String]) -> u32 { options.iter().find_map(|o| o.strip_prefix("fillfactor=")).and_then(|v| v.parse().ok()).unwrap_or(100) }
#[cfg(test)] #[test]
fn changed_cols_tracks_mismatched_lengths() {
    let cc = ChangedCols::of(&[Datum::Int4(1)], &[Datum::Int4(1), Datum::Int4(2)]);
    assert_eq!((cc.get(0), cc.get(1), cc.get(2)), (Some(false), Some(true), None));
    let wide = ChangedCols::of(&vec![Datum::Int4(0); 65], &vec![Datum::Int4(0); 66]);
    assert_eq!((wide.get(64), wide.get(65), wide.get(66)), (Some(false), Some(true), None));
}
#[cfg(test)] #[path = "heap_space_tests.rs"] mod pages_tests;
