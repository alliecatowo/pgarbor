//! BRIN: one summary (smallest key, largest key, NULLs seen) per range of heap rows.
//!
//! PostgreSQL counts ranges in heap pages. Rows here have no pages, only rowids, so an index fixes when
//! it is built how many rows a page of the table would hold ([`rows_per_page`]); block `b` stands for
//! rowids `b * rows_per_page + 1 ..= (b + 1) * rows_per_page`.
//!
//! ## Layout (ON-DISK FORMAT)
//! ```text
//! [index oid u32 BE] 0x00                                   -> rows per page u32 BE, pages per range u32 BE
//! [index oid u32 BE] 0x01 [range u64 BE] 0x00               -> summary of the range
//! [index oid u32 BE] 0x01 [range u64 BE] 0x01 [rowid u64 BE] -> summary of that one row
//! ```
//! A summary has one part per key column: flags, then (when a value was seen) the smallest and largest
//! `keycodec` encoding, each with a u32 BE length. Encodings longer than [`MAX_BOUND`] are rounded
//! outwards.
//!
//! ## Rules
//! * A range without a summary matches every search (PostgreSQL: not summarized).
//! * A writer never changes a range summary: two transactions that write to one range must not wait for
//!   each other. A row its range summary does not cover gets a row summary, which belongs to exactly that
//!   row version. Rows in a range without a summary need nothing.
//! * So a range summary may only appear when no writer can still rely on its absence. [`build`] and
//!   [`summarize`] take a `Share` lock on the table (no writer is active), need the newest snapshot
//!   (all their rows are visible) and leave a new catalog version behind, which makes
//!   `ExecTxn::lock_relation(RowExclusive)` refuse a writer whose snapshot is older.
//! * Removing a range summary is always safe.
use std::ops::Bound;

use pgarbor_catalog::index_am::{int_option, KeyRule};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{KvRead, PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::{registry, Datum, TypeId};

use super::{keys_of, query_get, query_scan, rule, Bitmap, Search, SearchTest, Span};
use crate::ddl_driver::run_ddl;
use crate::error;
use crate::index_key::{self, index_prefix};
use crate::rowstore::{HeapCursor, SCAN_BATCH};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

const META: u8 = 0x00;
const RANGES: u8 = 0x01;
const OF_RANGE: u8 = 0x00;
const OF_ROW: u8 = 0x01;
/// Longest key encoding kept as is in a summary.
const MAX_BOUND: usize = 256;
/// `BRIN_DEFAULT_PAGES_PER_RANGE`.
const DEFAULT_PAGES_PER_RANGE: i64 = 128;

// --------------------------------------------------------------------------------------- summary

#[derive(Clone, Debug, Default, PartialEq)]
struct ColumnSummary {
    nulls: bool,
    /// Smallest and largest encoded value; `None` when only NULLs were seen.
    bounds: Option<(Vec<u8>, Vec<u8>)>,
}

#[derive(Clone, Debug, PartialEq)]
struct Summary(Vec<ColumnSummary>);

fn encoded(env: &dyn TypeEnv, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    keycodec::encode_value(env, &KeyColumn::asc(ty), v, &mut out)?;
    Ok(out)
}

fn round_down(v: &[u8]) -> Vec<u8> {
    v[..v.len().min(MAX_BOUND)].to_vec()
}

fn round_up(v: &[u8]) -> Vec<u8> {
    if v.len() <= MAX_BOUND {
        return v.to_vec();
    }
    prefix_upper_bound(&v[..MAX_BOUND]).unwrap_or_else(|| v.to_vec())
}

impl Summary {
    /// Summary of no rows.
    fn empty(columns: usize) -> Summary {
        Summary(vec![ColumnSummary::default(); columns])
    }

    fn of_row(env: &dyn TypeEnv, idx: &IndexDesc, keys: &[Datum]) -> Result<Summary> {
        let mut out = Summary::empty(keys.len());
        for (column, ((c, k), v)) in out.0.iter_mut().zip(&idx.key_cols).zip(keys).enumerate() {
            if v.is_null() {
                c.nulls = true;
            } else if rule(idx, column)? == KeyRule::Scan {
                c.bounds = Some((Vec::new(), Vec::new()));
            } else {
                let e = encoded(env, k.ty, v)?;
                c.bounds = Some((round_down(&e), round_up(&e)));
            }
        }
        Ok(out)
    }

    fn merge(&mut self, other: Summary) {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            a.nulls |= b.nulls;
            a.bounds = match (a.bounds.take(), b.bounds) {
                (Some((lo, hi)), Some((lo2, hi2))) => Some((lo.min(lo2), hi.max(hi2))),
                (x, y) => x.or(y),
            };
        }
    }

    fn covers(&self, other: &Summary) -> bool {
        self.0.iter().zip(&other.0).all(|(a, b)| {
            (a.nulls || !b.nulls)
                && match (&a.bounds, &b.bounds) {
                    (_, None) => true,
                    (None, Some(_)) => false,
                    (Some((lo, hi)), Some((lo2, hi2))) => lo <= lo2 && hi2 <= hi,
                }
        })
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for c in &self.0 {
            out.push(u8::from(c.nulls) | u8::from(c.bounds.is_some()) << 1);
            if let Some((lo, hi)) = &c.bounds {
                for v in [lo, hi] {
                    let len = u32::try_from(v.len()).map_err(|_| PgError::internal("index summary value is too long"))?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(v);
                }
            }
        }
        Ok(out)
    }

    fn decode(mut raw: &[u8], columns: usize) -> Result<Summary> {
        let mut out = Summary::empty(columns);
        for c in &mut out.0 {
            let flags = take(&mut raw, 1)?[0];
            if flags > 3 {
                return Err(corrupt());
            }
            c.nulls = flags & 1 != 0;
            if flags & 2 != 0 {
                let lo = take_value(&mut raw)?;
                c.bounds = Some((lo, take_value(&mut raw)?));
            }
        }
        if raw.is_empty() {
            Ok(out)
        } else {
            Err(corrupt())
        }
    }
}

fn corrupt() -> PgError {
    PgError::corruption("invalid BRIN index entry")
}

fn take<'a>(raw: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, rest) = raw.split_at_checked(n).ok_or_else(corrupt)?;
    *raw = rest;
    Ok(head)
}

fn take_u32(raw: &mut &[u8]) -> Result<u32> {
    take(raw, 4)?.try_into().map(u32::from_be_bytes).map_err(|_| corrupt())
}

fn take_u64(raw: &mut &[u8]) -> Result<u64> {
    take(raw, 8)?.try_into().map(u64::from_be_bytes).map_err(|_| corrupt())
}

fn take_value(raw: &mut &[u8]) -> Result<Vec<u8>> {
    let len = take_u32(raw)? as usize;
    take(raw, len).map(<[u8]>::to_vec)
}

/// A search condition with its values encoded like the bounds.
enum Test {
    /// Strategy (1 `<`, 2 `<=`, 3 `=`, 4 `>=`, 5 `>`) and the values, any of which may match.
    Compare(i16, Vec<Vec<u8>>),
    Null(bool),
    /// Any range holding a value may match.
    Present,
}

impl Test {
    fn new(env: &dyn TypeEnv, rule: KeyRule, ty: TypeId, test: &SearchTest) -> Result<Test> {
        Ok(match test {
            SearchTest::Op(..) | SearchTest::AnyOf(..) if rule == KeyRule::Scan => Test::Present,
            SearchTest::Null(is_null) => Test::Null(*is_null),
            SearchTest::Op(s @ 1..=5, v) => Test::Compare(*s, vec![encoded(env, ty, v)?]),
            SearchTest::AnyOf(s @ 1..=5, vs) => {
                let vs = vs.iter().filter(|v| !v.is_null()).map(|v| encoded(env, ty, v)).collect::<Result<_>>()?;
                Test::Compare(*s, vs)
            }
            _ => return Err(PgError::internal("index search with a condition its operator class does not answer")),
        })
    }

    /// Whether rows with this summary can pass.
    fn may_match(&self, c: &ColumnSummary) -> bool {
        match (self, &c.bounds) {
            (Test::Null(true), _) => c.nulls,
            (Test::Null(false) | Test::Present, b) => b.is_some(),
            (Test::Compare(..), None) => false,
            (Test::Compare(s, vs), Some((lo, hi))) => vs.iter().any(|v| match s {
                1 => lo < v,
                2 => lo <= v,
                3 => lo <= v && v <= hi,
                4 => hi >= v,
                _ => hi > v,
            }),
        }
    }
}

// ----------------------------------------------------------------------------------------- ranges

/// How rowids map to blocks and ranges.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Meta {
    rows_per_page: u32,
    pages_per_range: u32,
}

impl Meta {
    fn rows_per_range(&self) -> u64 {
        (u64::from(self.rows_per_page) * u64::from(self.pages_per_range)).max(1)
    }
    fn range_of(&self, rowid: u64) -> u64 {
        rowid.saturating_sub(1) / self.rows_per_range()
    }
    /// First and last rowid of a range.
    fn rows(&self, range: u64) -> (u64, u64) {
        let lo = range.saturating_mul(self.rows_per_range()).saturating_add(1);
        (lo, lo.saturating_add(self.rows_per_range() - 1))
    }
    fn encode(&self) -> Vec<u8> {
        [self.rows_per_page.to_be_bytes(), self.pages_per_range.to_be_bytes()].concat()
    }
    fn decode(mut raw: &[u8]) -> Result<Meta> {
        let m = Meta { rows_per_page: take_u32(&mut raw)?, pages_per_range: take_u32(&mut raw)? };
        if raw.is_empty() {
            Ok(m)
        } else {
            Err(corrupt())
        }
    }
}

fn meta_key(idx: &IndexDesc) -> Vec<u8> {
    [index_prefix(idx.oid).as_slice(), &[META]].concat()
}

fn range_prefix(idx: &IndexDesc, range: u64) -> Vec<u8> {
    [index_prefix(idx.oid).as_slice(), &[RANGES], &range.to_be_bytes()].concat()
}

fn range_key(idx: &IndexDesc, range: u64) -> Vec<u8> {
    let mut k = range_prefix(idx, range);
    k.push(OF_RANGE);
    k
}

fn row_key(idx: &IndexDesc, range: u64, rowid: u64) -> Vec<u8> {
    let mut k = range_prefix(idx, range);
    k.push(OF_ROW);
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}

/// Range and, for a row summary, rowid of a key under `[oid] 0x01`.
fn parse_key(key: &[u8]) -> Result<(u64, Option<u64>)> {
    let mut raw = key.get(5..).ok_or_else(corrupt)?;
    let range = take_u64(&mut raw)?;
    let rowid = match take(&mut raw, 1)?[0] {
        OF_RANGE => None,
        OF_ROW => Some(take_u64(&mut raw)?),
        _ => return Err(corrupt()),
    };
    if raw.is_empty() {
        Ok((range, rowid))
    } else {
        Err(corrupt())
    }
}

/// Rows a heap page of the table holds, from the rows it has now or, when it is empty, from the usual
/// width of its column types.
fn rows_per_page(ex: &mut Executor, td: &TableDesc) -> Result<u32> {
    const PAGE: usize = 8192;
    const PAGE_HEADER: usize = 24;
    const LINE_POINTER: usize = 4;
    const TUPLE_HEADER: usize = 24;
    /// Wider rows are moved out of line until they fit this (`TOAST_TUPLE_TARGET`).
    const MAX_TUPLE: usize = 2032;
    const SAMPLE: usize = 256;

    let types: Vec<TypeId> = td.col_types();
    let mut cursor = HeapCursor::new(td.oid);
    let (mut total, mut n) = (0usize, 0usize);
    while n < SAMPLE {
        let Some((_, row)) = cursor.next(ex, td, None)? else { break };
        total += index_key::tuple_data_size(&ex.cx.se.env, &types, &row)?;
        n += 1;
    }
    let env = &ex.cx.se.env;
    let data = if n > 0 {
        total.div_ceil(n)
    } else {
        td.live_cols()
            .map(|c| env.type_info(c.ty.oid).and_then(|i| usize::try_from(i.len).ok()).unwrap_or(32))
            .sum()
    };
    let tuple = ((TUPLE_HEADER + data).next_multiple_of(8)).min(MAX_TUPLE) + LINE_POINTER;
    let options = env.snapshot().relation(td.oid).map(|r| r.options.as_slice()).unwrap_or_default();
    let fillfactor = usize::try_from(int_option(options, "fillfactor", 100)).unwrap_or(100).clamp(10, 100);
    let usable = (PAGE - PAGE_HEADER).saturating_sub(PAGE * (100 - fillfactor) / 100);
    Ok(u32::try_from(usable / tuple).unwrap_or(1).max(1))
}

// ------------------------------------------------------------------------------------ row changes

/// The entry a row needs because the summary of its range does not cover it.
pub(super) fn row_entry(ex: &mut Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum]) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let Some(meta) = KvRead::get(&*ex.cx.txn, &meta_key(idx))? else { return Ok(None) };
    let range = Meta::decode(&meta)?.range_of(rowid);
    let row = Summary::of_row(&ex.cx.se.env, idx, keys)?;
    let covered = match KvRead::get(&*ex.cx.txn, &range_key(idx, range))? {
        Some(raw) => Summary::decode(&raw, idx.key_cols.len())?.covers(&row),
        None => true,
    };
    if covered {
        return Ok(None);
    }
    Ok(Some((row_key(idx, range, rowid), row.encode()?)))
}

/// The key a row's entry has if it needs one.
pub(super) fn row_entry_key(ex: &mut Executor, idx: &IndexDesc, rowid: u64) -> Result<Option<Vec<u8>>> {
    let Some(meta) = KvRead::get(&*ex.cx.txn, &meta_key(idx))? else { return Ok(None) };
    Ok(Some(row_key(idx, Meta::decode(&meta)?.range_of(rowid), rowid)))
}

/// The row an entry is about; None for the sizes and the summaries of ranges.
pub(super) fn entry_owner(key: &[u8]) -> Result<Option<u64>> {
    if key.get(4) != Some(&RANGES) {
        return Ok(None);
    }
    parse_key(key).map(|(_, rowid)| rowid)
}

/// Keep the index right for a new or changed row (module docs, "Rules").
pub(super) fn put_row(ex: &mut Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum], fresh: bool) -> Result<()> {
    if let Some((key, value)) = row_entry(ex, idx, rowid, keys)? {
        return if fresh { ex.txn().put_fresh(&key, &value) } else { ex.txn().put(&key, &value) };
    }
    if !fresh {
        remove_row(ex, idx, rowid)?;
    }
    Ok(())
}

pub(super) fn remove_row(ex: &mut Executor, idx: &IndexDesc, rowid: u64) -> Result<()> {
    match row_entry_key(ex, idx, rowid)? {
        Some(key) => delete_existing(ex, &key),
        None => Ok(()),
    }
}

fn delete_existing(ex: &mut Executor, key: &[u8]) -> Result<()> {
    if KvRead::get(&*ex.cx.txn, key)?.is_some() {
        ex.txn().delete(key)?;
    }
    Ok(())
}

// ------------------------------------------------------------------------------------ summarizing

/// Make it safe to add range summaries (module docs, "Rules"). False when that is not possible right now
/// and the policy says not to wait.
fn exclude_writers(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, policy: WaitPolicy) -> Result<bool> {
    if !ex.txn().lock_relation(td.oid, LockMode::Share, policy)? {
        return Ok(false);
    }
    match ex.txn().ensure_rewrite_snapshot(&[td.oid]) {
        Err(e) if policy != WaitPolicy::Block && error::is_catalog_retry(&e) => return Ok(false),
        other => other?,
    }
    // DDL in this statement already made a new catalog version.
    if !ex.cx.stmt.catalog_changed {
        run_ddl(ex.cx, |d| d.update_index(idx.oid, |_| Ok(())))?;
    }
    Ok(true)
}

/// Write the summary of a range from its rows, replacing what the index has for the range.
fn summarize_range(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, meta: Meta, range: u64) -> Result<()> {
    let (lo, hi) = meta.rows(range);
    let mut summary = Summary::empty(idx.key_cols.len());
    let mut cursor = HeapCursor::by_rowid(td.oid);
    cursor.seek(lo, hi);
    while let Some((_, row)) = cursor.next(ex, td, None)? {
        if let Some(keys) = keys_of(ex, idx, &row)? {
            summary.merge(Summary::of_row(&ex.cx.se.env, idx, &keys)?);
        }
    }
    delete_row_summaries(ex, idx, range)?;
    let value = summary.encode()?;
    ex.txn().put(&range_key(idx, range), &value)
}

/// Whether the range has row summaries; at most `limit` of their keys.
fn row_summaries(ex: &Executor, idx: &IndexDesc, range: u64, limit: usize) -> Result<Vec<Vec<u8>>> {
    let (lo, hi) = (row_key(idx, range, 0), row_key(idx, range, u64::MAX));
    let found = kv_scan_vec(&*ex.cx.txn, Bound::Included(&lo), Bound::Included(&hi), limit)?;
    Ok(found.into_iter().map(|(k, _)| k).collect())
}

fn delete_row_summaries(ex: &mut Executor, idx: &IndexDesc, range: u64) -> Result<()> {
    loop {
        ex.check_interrupts()?;
        let keys = row_summaries(ex, idx, range, SCAN_BATCH)?;
        if keys.is_empty() {
            return Ok(());
        }
        for key in keys {
            ex.txn().delete(&key)?;
        }
    }
}

/// Ranges of a heap of `heap_pages` pages; an empty heap still has its first one.
pub(crate) fn range_count(idx: &IndexDesc, heap_pages: u32) -> u32 {
    let per_range = int_option(&idx.options, "pages_per_range", DEFAULT_PAGES_PER_RANGE);
    heap_pages.div_ceil(u32::try_from(per_range).unwrap_or(1).max(1)).max(1)
}

/// Create the index data: range sizes, then a summary for every range that has rows, or for the first
/// range of an empty table.
pub(super) fn build(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<u64> {
    // What writers do beside a concurrent build is seen to afterwards (`concurrent_index`).
    if idx.valid && !exclude_writers(ex, td, idx, WaitPolicy::Block)? {
        return Err(error::relation_lock_not_available(&td.name));
    }
    let pages = int_option(&idx.options, "pages_per_range", DEFAULT_PAGES_PER_RANGE);
    let meta = Meta {
        rows_per_page: rows_per_page(ex, td)?,
        pages_per_range: u32::try_from(pages).map_err(|_| PgError::internal("pages_per_range is out of range"))?,
    };
    ex.txn().put(&meta_key(idx), &meta.encode())?;
    let made = summarize_missing(ex, td, idx, meta, false)?;
    if made == 0 {
        summarize_range(ex, td, idx, meta, 0)?;
    }
    Ok(made)
}

/// First rowid of the table at or after `from`.
fn next_rowid(ex: &mut Executor, td: &TableDesc, from: u64) -> Result<Option<u64>> {
    let mut cursor = HeapCursor::by_rowid(td.oid);
    cursor.seek(from, u64::MAX);
    cursor.first_rowid(ex)
}

/// Summarize each range that has rows and no summary; with `refresh` also those with row summaries.
/// Returns how many had none.
fn summarize_missing(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, meta: Meta, refresh: bool) -> Result<u64> {
    let (mut from, mut made) = (1u64, 0u64);
    while let Some(rowid) = next_rowid(ex, td, from)? {
        let range = meta.range_of(rowid);
        let missing = KvRead::get(&*ex.cx.txn, &range_key(idx, range))?.is_none();
        if missing || (refresh && !row_summaries(ex, idx, range, 1)?.is_empty()) {
            summarize_range(ex, td, idx, meta, range)?;
        }
        made += u64::from(missing);
        match meta.rows(range).1.checked_add(1) {
            Some(next) => from = next,
            None => break,
        }
    }
    Ok(made)
}

fn read_meta(ex: &Executor, idx: &IndexDesc) -> Result<Meta> {
    let raw = KvRead::get(&*ex.cx.txn, &meta_key(idx))?;
    Meta::decode(&raw.ok_or_else(|| PgError::corruption(format!("index \"{}\" has no BRIN metadata", idx.name)))?)
}

/// What [`summarize`] works on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ranges {
    /// Every range without a summary (`brin_summarize_new_values`).
    New,
    /// The same, and ranges whose summary rows have outgrown (VACUUM). Does nothing while the table is
    /// being written.
    Stale,
    /// The range of one heap block, if it has rows and no summary (`brin_summarize_range`).
    Block(u32),
}

/// Add missing range summaries. Returns the number of ranges that had none.
pub fn summarize(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, what: Ranges) -> Result<u64> {
    let meta = read_meta(ex, idx)?;
    if !needs_work(ex, td, idx, meta, what)? {
        return Ok(0);
    }
    let policy = if what == Ranges::Stale { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
    if !exclude_writers(ex, td, idx, policy)? {
        return Ok(0);
    }
    match what {
        Ranges::New => summarize_missing(ex, td, idx, meta, false),
        Ranges::Stale => summarize_missing(ex, td, idx, meta, true),
        Ranges::Block(b) => {
            summarize_range(ex, td, idx, meta, u64::from(b / meta.pages_per_range.max(1)))?;
            Ok(1)
        }
    }
}

/// Look for work first, so that a call with nothing to do takes no table lock.
fn needs_work(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, meta: Meta, what: Ranges) -> Result<bool> {
    if let Ranges::Block(b) = what {
        let range = u64::from(b / meta.pages_per_range.max(1));
        let (lo, hi) = meta.rows(range);
        return Ok(KvRead::get(&*ex.cx.txn, &range_key(idx, range))?.is_none()
            && next_rowid(ex, td, lo)?.is_some_and(|r| r <= hi));
    }
    let mut from = 1u64;
    while let Some(rowid) = next_rowid(ex, td, from)? {
        let range = meta.range_of(rowid);
        if KvRead::get(&*ex.cx.txn, &range_key(idx, range))?.is_none()
            || (what == Ranges::Stale && !row_summaries(ex, idx, range, 1)?.is_empty())
        {
            return Ok(true);
        }
        match meta.rows(range).1.checked_add(1) {
            Some(next) => from = next,
            None => break,
        }
    }
    Ok(false)
}

/// Remove the summary of the range of heap block `block`, if it has one (`brin_desummarize_range`).
pub fn desummarize(ex: &mut Executor, idx: &IndexDesc, block: u32) -> Result<()> {
    let meta = read_meta(ex, idx)?;
    delete_existing(ex, &range_key(idx, u64::from(block / meta.pages_per_range.max(1))))
}

// ----------------------------------------------------------------------------------------- search

pub(super) fn search(ex: &mut Executor, idx: &IndexDesc, conds: &[Search]) -> Result<Bitmap> {
    let tests = conds
        .iter()
        .map(|c| {
            let ty = idx.key_cols[c.column].ty;
            let rule = rule(idx, c.column)?;
            // A value of another type than the key is compared by a cross-type operator of the family, which a summary
            // cannot evaluate: the range may hold a match, and the filter decides.
            let cross_type = matches!(&c.op, Some((_, vt)) if rule == KeyRule::MinMax && registry::base_type(&ex.cx.se.env, vt.oid) != registry::base_type(&ex.cx.se.env, ty.oid));
            let test = if cross_type && matches!(c.test, SearchTest::Op(..)) { Test::Present } else { Test::new(&ex.cx.se.env, rule, ty, &c.test)? };
            Ok((c.column, test))
        })
        .collect::<Result<Vec<_>>>()?;
    let may_match = |s: &Summary| tests.iter().all(|(c, t)| s.0.get(*c).is_some_and(|c| t.may_match(c)));

    let mut out = Bitmap::default();
    // Rows from here on are in ranges without a summary until the next summary says otherwise.
    let mut open = Some(1u64);
    if let Some(raw) = query_get(ex, &meta_key(idx))? {
        let meta = Meta::decode(&raw)?;
        let prefix = [index_prefix(idx.oid).as_slice(), &[RANGES]].concat();
        let upper = prefix_upper_bound(&prefix);
        let mut last: Option<Vec<u8>> = None;
        let mut summarized: Option<u64> = None;
        loop {
            ex.check_interrupts()?;
            let batch = query_scan(
                ex,
                last.as_deref().map_or(Bound::Included(prefix.as_slice()), Bound::Excluded),
                upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
                SCAN_BATCH,
            )?;
            for (key, value) in &batch {
                let (range, rowid) = parse_key(key)?;
                let hit = may_match(&Summary::decode(value, idx.key_cols.len())?);
                match rowid {
                    None => {
                        let (lo, hi) = meta.rows(range);
                        if let Some(from) = open.filter(|from| *from < lo) {
                            out.push(Span { lo: from, hi: lo - 1, recheck: true });
                        }
                        open = hi.checked_add(1);
                        summarized = Some(range);
                        if hit {
                            out.push(Span { lo, hi, recheck: true });
                        }
                    }
                    // Without a range summary the whole range is searched anyway.
                    Some(rowid) if hit && summarized == Some(range) => {
                        out.push(Span { lo: rowid, hi: rowid, recheck: true });
                    }
                    Some(_) => {}
                }
            }
            let n = batch.len();
            last = batch.into_iter().last().map(|(k, _)| k);
            if n < SCAN_BATCH {
                break;
            }
        }
    }
    if let Some(lo) = open {
        out.push(Span { lo, hi: u64::MAX, recheck: true });
    }
    Ok(out)
}
