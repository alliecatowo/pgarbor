//! Sorted bulk B+tree index construction (`ADD PRIMARY KEY` / `CREATE INDEX` fast path).
//!
//! Instead of maintaining a 200k-entry `HashMap<Vec<u8>, u64>` for duplicate checking and
//! inserting index entries into the transaction overlay in random heap order, this builder:
//! 1. Collects `(key, value, rowid, probe_len)` entries in one sequential heap pass.
//! 2. Sorts entries once in ascending bytewise key order (matching the B+tree layout).
//! 3. Detects unique duplicates in one linear scan over the sorted slice, reporting the earliest
//!    physical `rowid` in the duplicate group to match PostgreSQL 18.7 error detail wording.
//! 4. Emits entries strictly in ascending order so `WriteTxn::apply` hits the bottom-up
//!    `build_from_sorted` / right-edge subtree-splice fast path instead of row-by-row CoW inserts.

use std::ops::Bound;

use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{Oid, Result, RowHeader};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::physical::{max_align, LINE_POINTER, PAGE_HEADER, PAGE_SIZE, TUPLE_HEADER};
use pgarbor_types::{oids, Datum};

use crate::analyze::sizes;
use crate::index_key;
use crate::index_maint;
use crate::row_order;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

const TUPLE_V1: u8 = 0x01;
const TUPLE_V2: u8 = 0x02;
const HEAP_CAPACITY: usize = PAGE_SIZE - PAGE_HEADER;
const MAX_HEAP_TUPLE: usize = PAGE_SIZE - 32;
const NEARLY_EMPTY: usize = MAX_HEAP_TUPLE - (291 / 8) * 4;
const TOAST_THRESHOLD: usize = 2032;
const ROWVER_MARKER_VALUES: u8 = 0x88;
const ROWVER_FLAGS_MASK: u8 = 0x57;
const T_NULL: u8 = 0x00;
const T_FALSE: u8 = 0x01;
const T_TRUE: u8 = 0x02;
const T_INT2: u8 = 0x03;
const T_INT4: u8 = 0x04;
const T_INT8: u8 = 0x05;
const T_FLOAT4: u8 = 0x06;
const T_FLOAT8: u8 = 0x07;
const T_NUMERIC: u8 = 0x08;
const T_TEXT: u8 = 0x09;
const T_BYTEA: u8 = 0x0A;
const T_UUID: u8 = 0x0B;
const T_DATE: u8 = 0x0C;
const T_TIME: u8 = 0x0D;
const T_TIMETZ: u8 = 0x0E;
const T_TIMESTAMP: u8 = 0x0F;
const T_TIMESTAMPTZ: u8 = 0x10;
const T_INTERVAL: u8 = 0x11;
const T_JSON: u8 = 0x12;
const T_OID: u8 = 0x15;
const T_CHAR: u8 = 0x16;

fn take_varint(buf: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = buf.split_first()?;
        *buf = rest;
        let bits = u64::from(b & 0x7f);
        if shift == 63 && bits > 1 {
            return None;
        }
        v |= bits << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

fn skip_bytes(buf: &mut &[u8], n: usize) -> Option<()> {
    if buf.len() < n {
        return None;
    }
    *buf = &buf[n..];
    Some(())
}

fn skip_value(buf: &mut &[u8]) -> Option<()> {
    let (&tag, rest) = buf.split_first()?;
    *buf = rest;
    match tag {
        T_NULL | T_FALSE | T_TRUE => Some(()),
        T_CHAR => skip_bytes(buf, 1),
        T_INT2 => skip_bytes(buf, 2),
        T_INT4 | T_FLOAT4 | T_DATE | T_OID => skip_bytes(buf, 4),
        T_INT8 | T_FLOAT8 | T_TIME | T_TIMESTAMP | T_TIMESTAMPTZ => skip_bytes(buf, 8),
        T_TIMETZ => skip_bytes(buf, 12),
        T_UUID | T_INTERVAL => skip_bytes(buf, 16),
        T_TEXT | T_BYTEA | T_JSON => {
            let len = usize::try_from(take_varint(buf)?).ok()?;
            skip_bytes(buf, len)
        }
        T_NUMERIC => {
            let (&kind, rest) = buf.split_first()?;
            *buf = rest;
            match kind {
                0 => {
                    let _scale = take_varint(buf)?;
                    let len = usize::try_from(take_varint(buf)?).ok()?;
                    skip_bytes(buf, len)
                }
                1..=3 => Some(()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Extract the value of column `col_idx` (0-based) directly from raw stored row bytes if the
/// tuple header and preceding columns match simple encodings. Returns `None` to fall back to the
/// general decoder.
fn seek_raw_column<'a>(stored: &'a [u8], rowid: u64, col_idx: usize) -> Option<&'a [u8]> {
    let (_, mut rest) = RowHeader::split(rowid, stored).ok()?;
    let (&ver, after_ver) = rest.split_first()?;
    if ver != TUPLE_V1 && ver != TUPLE_V2 {
        return None;
    }
    rest = after_ver;
    let ncols = usize::try_from(take_varint(&mut rest)?).ok()?;
    if col_idx >= ncols {
        return None;
    }
    for _ in 0..col_idx {
        skip_value(&mut rest)?;
    }
    Some(rest)
}

fn extract_raw_int4_from_tuple(tuple: &[u8], col_idx: usize) -> Option<Option<i32>> {
    let (&ver, mut rest) = tuple.split_first()?;
    if ver != TUPLE_V1 && ver != TUPLE_V2 {
        return None;
    }
    let ncols = usize::try_from(take_varint(&mut rest)?).ok()?;
    if col_idx >= ncols {
        return None;
    }
    for _ in 0..col_idx {
        skip_value(&mut rest)?;
    }
    let (&tag, after) = rest.split_first()?;
    match tag {
        T_NULL => Some(None),
        T_INT4 => {
            let bytes = after.get(..4)?;
            Some(Some(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])))
        }
        _ => None,
    }
}

fn extract_raw_int8_from_tuple(tuple: &[u8], col_idx: usize) -> Option<Option<i64>> {
    let (&ver, mut rest) = tuple.split_first()?;
    if ver != TUPLE_V1 && ver != TUPLE_V2 {
        return None;
    }
    let ncols = usize::try_from(take_varint(&mut rest)?).ok()?;
    if col_idx >= ncols {
        return None;
    }
    for _ in 0..col_idx {
        skip_value(&mut rest)?;
    }
    let (&tag, after) = rest.split_first()?;
    match tag {
        T_NULL => Some(None),
        T_INT8 => {
            let bytes = after.get(..8)?;
            Some(Some(i64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])))
        }
        _ => None,
    }
}

fn extract_raw_oid_from_tuple(tuple: &[u8], col_idx: usize) -> Option<Option<u32>> {
    let (&ver, mut rest) = tuple.split_first()?;
    if ver != TUPLE_V1 && ver != TUPLE_V2 {
        return None;
    }
    let ncols = usize::try_from(take_varint(&mut rest)?).ok()?;
    if col_idx >= ncols {
        return None;
    }
    for _ in 0..col_idx {
        skip_value(&mut rest)?;
    }
    let (&tag, after) = rest.split_first()?;
    match tag {
        T_NULL => Some(None),
        T_OID => {
            let bytes = after.get(..4)?;
            Some(Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])))
        }
        _ => None,
    }
}

#[cfg(test)]
fn extract_raw_int4(stored: &[u8], rowid: u64, col_idx: usize) -> Option<Option<i32>> {
    let (_, _, tuple) = split_raw_row(stored, rowid)?;
    extract_raw_int4_from_tuple(tuple, col_idx)
}

#[cfg(test)]
fn extract_raw_int8(stored: &[u8], rowid: u64, col_idx: usize) -> Option<Option<i64>> {
    let (_, _, tuple) = split_raw_row(stored, rowid)?;
    extract_raw_int8_from_tuple(tuple, col_idx)
}

#[cfg(test)]
fn extract_raw_oid(stored: &[u8], rowid: u64, col_idx: usize) -> Option<Option<u32>> {
    let (_, _, tuple) = split_raw_row(stored, rowid)?;
    extract_raw_oid_from_tuple(tuple, col_idx)
}

/// Split a raw stored row into `(slot, has_long_values, tuple_bytes)`.
fn split_raw_row(stored: &[u8], rowid: u64) -> Option<(u64, bool, &[u8])> {
    let has_long = stored.first().is_some_and(|&b| b & !ROWVER_FLAGS_MASK == ROWVER_MARKER_VALUES);
    let (header, tuple) = RowHeader::split(rowid, stored).ok()?;
    Some((header.slot, has_long, tuple))
}

/// Whether `oid` has a known fixed/varlena size rule in [`raw_tuple_phys_size`].
pub(crate) fn supports_raw_heap_count(oid: Oid) -> bool {
    matches!(
        oid,
        oids::BOOL
            | oids::CHAR
            | oids::INT2
            | oids::INT4
            | oids::OID
            | oids::FLOAT4
            | oids::DATE
            | oids::INT8
            | oids::FLOAT8
            | oids::TIME
            | oids::TIMETZ
            | oids::TIMESTAMP
            | oids::TIMESTAMPTZ
            | oids::UUID
            | oids::TEXT
            | oids::VARCHAR
            | oids::BPCHAR
            | oids::BYTEA
    )
}

/// Compute PostgreSQL's physical heap tuple size directly from raw v1 tuple bytes (matching
/// `pgarbor_types::physical::stored_row` byte-for-byte for tuples <= `TOAST_THRESHOLD`).
/// Returns `None` if the tuple uses v2 encoding, an unexpected column count/type, or exceeds
/// `TOAST_THRESHOLD`.
fn raw_tuple_phys_size(tuple: &[u8], col_types: &[Oid], col_storage: &[u8]) -> Option<usize> {
    let (&ver, mut rest) = tuple.split_first()?;
    if ver != TUPLE_V1 {
        return None;
    }
    let ncols = usize::try_from(take_varint(&mut rest)?).ok()?;
    if ncols != col_types.len() {
        return None;
    }
    let mut has_null = false;
    let mut data = 0usize;
    for (&ty, &storage) in col_types.iter().zip(col_storage.iter()) {
        let (&tag, after) = rest.split_first()?;
        rest = after;
        match tag {
            T_NULL => has_null = true,
            T_FALSE | T_TRUE if ty == oids::BOOL => data += 1,
            T_CHAR if ty == oids::CHAR => {
                skip_bytes(&mut rest, 1)?;
                data += 1;
            }
            T_INT2 if ty == oids::INT2 => {
                skip_bytes(&mut rest, 2)?;
                data = data.next_multiple_of(2) + 2;
            }
            T_INT4 if ty == oids::INT4 => {
                skip_bytes(&mut rest, 4)?;
                data = data.next_multiple_of(4) + 4;
            }
            T_OID if ty == oids::OID => {
                skip_bytes(&mut rest, 4)?;
                data = data.next_multiple_of(4) + 4;
            }
            T_FLOAT4 if ty == oids::FLOAT4 => {
                skip_bytes(&mut rest, 4)?;
                data = data.next_multiple_of(4) + 4;
            }
            T_DATE if ty == oids::DATE => {
                skip_bytes(&mut rest, 4)?;
                data = data.next_multiple_of(4) + 4;
            }
            T_INT8 if ty == oids::INT8 => {
                skip_bytes(&mut rest, 8)?;
                data = data.next_multiple_of(8) + 8;
            }
            T_FLOAT8 if ty == oids::FLOAT8 => {
                skip_bytes(&mut rest, 8)?;
                data = data.next_multiple_of(8) + 8;
            }
            T_TIME if ty == oids::TIME => {
                skip_bytes(&mut rest, 8)?;
                data = data.next_multiple_of(8) + 8;
            }
            T_TIMETZ if ty == oids::TIMETZ => {
                skip_bytes(&mut rest, 12)?;
                data = data.next_multiple_of(8) + 12;
            }
            T_TIMESTAMP if ty == oids::TIMESTAMP => {
                skip_bytes(&mut rest, 8)?;
                data = data.next_multiple_of(8) + 8;
            }
            T_TIMESTAMPTZ if ty == oids::TIMESTAMPTZ => {
                skip_bytes(&mut rest, 8)?;
                data = data.next_multiple_of(8) + 8;
            }
            T_UUID if ty == oids::UUID => {
                skip_bytes(&mut rest, 16)?;
                data += 16;
            }
            T_TEXT if matches!(ty, oids::TEXT | oids::VARCHAR | oids::BPCHAR) => {
                let len = usize::try_from(take_varint(&mut rest)?).ok()?;
                skip_bytes(&mut rest, len)?;
                if len <= 126 && storage != b'p' {
                    data += 1 + len;
                } else {
                    data = data.next_multiple_of(4) + 4 + len;
                }
            }
            T_BYTEA if ty == oids::BYTEA => {
                let len = usize::try_from(take_varint(&mut rest)?).ok()?;
                skip_bytes(&mut rest, len)?;
                if len <= 126 && storage != b'p' {
                    data += 1 + len;
                } else {
                    data = data.next_multiple_of(4) + 4 + len;
                }
            }
            _ => return None,
        }
        if data > TOAST_THRESHOLD {
            return None;
        }
    }
    if !rest.is_empty() {
        return None;
    }
    let bitmap = if has_null { ncols.div_ceil(8) } else { 0 };
    let size = max_align(TUPLE_HEADER + bitmap) + data;
    (size <= TOAST_THRESHOLD).then_some(size)
}

/// Parameters for zero-allocation raw `(pages, tuples)` heap counting matching
/// `heap_space::Survey` when the table has no `SpaceMap`, no `DeadRows`, and `visible_below == 0`.
#[derive(Clone, Debug)]
pub(crate) struct RawHeapSpec {
    pub reserve: usize,
    pub high_water: u32,
    pub col_types: Vec<Oid>,
    pub col_storage: Vec<u8>,
}

struct RawHeapAccum {
    spec: RawHeapSpec,
    blocks: u32,
    cur_used: usize,
    live_end: u32,
    tuples: u64,
    ok: bool,
}

impl RawHeapAccum {
    fn new(spec: RawHeapSpec) -> Self {
        Self { spec, blocks: 0, cur_used: 0, live_end: 0, tuples: 0, ok: true }
    }

    fn reset(&mut self) {
        self.blocks = 0;
        self.cur_used = 0;
        self.live_end = 0;
        self.tuples = 0;
        self.ok = true;
    }

    fn observe_tuple(&mut self, slot: u64, has_long: bool, tuple: &[u8]) {
        if !self.ok {
            return;
        }
        if has_long {
            self.ok = false;
            return;
        }
        let Some(size) = raw_tuple_phys_size(tuple, &self.spec.col_types, &self.spec.col_storage) else {
            self.ok = false;
            return;
        };
        let slot_pages = slot
            .checked_sub(1)
            .map_or(0, |index| u32::try_from(index / ROWS_PER_BLOCK + 1).unwrap_or(u32::MAX));
        self.live_end = self.live_end.max(slot_pages);
        let need = max_align(size) + LINE_POINTER;
        let wanted = if need + self.spec.reserve > NEARLY_EMPTY {
            need.max(NEARLY_EMPTY)
        } else {
            need + self.spec.reserve
        };
        if self.blocks > 0 && (self.cur_used == 0 || self.cur_used + wanted <= HEAP_CAPACITY) {
            self.cur_used += need;
        } else {
            self.blocks = self.blocks.saturating_add(1);
            self.cur_used = need;
        }
        self.tuples += 1;
    }

    fn observe(&mut self, stored: &[u8], rowid: u64) {
        if !self.ok {
            return;
        }
        let Some((slot, has_long, tuple)) = split_raw_row(stored, rowid) else {
            self.ok = false;
            return;
        };
        self.observe_tuple(slot, has_long, tuple);
    }

    fn finish(&self) -> Option<(u32, u64)> {
        self.ok.then_some((self.blocks.max(self.spec.high_water).max(self.live_end), self.tuples))
    }
}

/// Fast zero-allocation raw `(pages, tuples)` heap count using `visit_prefix_raw`.
/// Returns `Ok(None)` when the overlay, row format, or column types require falling back to
/// `heap_space::survey`.
pub(crate) fn count_heap_raw(ex: &mut Executor, td: &TableDesc, spec: RawHeapSpec) -> Result<Option<(u32, u64)>> {
    let prefix = td.oid.to_be_bytes();
    let Some(end) = td.oid.checked_add(1).map(u32::to_be_bytes) else {
        return Ok(None);
    };
    let mut accum = RawHeapAccum::new(spec);
    let visited = ex.cx.txn.visit_prefix_raw(&prefix[..], &end[..], &mut |k, v| {
        let rowid = rowstore::rowid_of_key(k)?;
        accum.observe(v, rowid);
        Ok(accum.ok)
    })?;
    if !visited {
        return Ok(None);
    }
    Ok(accum.finish())
}

/// Scan column `attnum` directly from raw heap bytes to check for NULLs without decoding full rows.
/// Returns `Ok(Some(saw_null))`, or `Ok(None)` if the caller should fall back to `HeapCursor`.
pub(crate) fn validate_not_null_raw(ex: &mut Executor, td: &TableDesc, attnum: i16) -> Result<Option<bool>> {
    let Ok(col_idx) = usize::try_from(attnum - 1) else {
        return Ok(None);
    };
    let Some(col) = td.cols.get(col_idx) else {
        return Ok(None);
    };
    if col.dropped || col.missing.is_some() || col.generated == Some(pgarbor_catalog::model::GeneratedKind::Virtual) {
        return Ok(None);
    }
    let prefix = td.oid.to_be_bytes();
    let Some(end) = td.oid.checked_add(1).map(u32::to_be_bytes) else {
        return Ok(None);
    };
    let mut saw_null = false;
    let mut failed = false;
    let visited = ex.cx.txn.visit_prefix_raw(&prefix[..], &end[..], &mut |k, v| {
        let rowid = rowstore::rowid_of_key(k)?;
        let Some(mut rest) = seek_raw_column(v, rowid, col_idx) else {
            failed = true;
            return Ok(false);
        };
        let Some((&tag, _)) = rest.split_first() else {
            failed = true;
            return Ok(false);
        };
        if tag == T_NULL {
            saw_null = true;
            return Ok(false);
        }
        let _ = &mut rest;
        Ok(true)
    })?;
    if failed {
        return Ok(None);
    }
    if saw_null {
        return Ok(Some(true));
    }
    if visited {
        return Ok(Some(false));
    }
    Ok(None)
}

fn mark_expr_cols(expr: &BoundExpr, needed: &mut [bool]) {
    let _ = expr.any(&mut |node| {
        if let ExprKind::InputRef(i) = node.kind
            && let Some(slot) = needed.get_mut(i as usize)
        {
            *slot = true;
        }
        false
    });
}

/// Build a column-projection mask for `HeapCursor::next` containing only columns referenced by
/// `idx.keys`, `idx.include`, and `idx.predicate`.
fn needed_columns(td: &TableDesc, idx: &IndexDesc) -> Vec<bool> {
    let mut needed = vec![false; td.ncols()];
    for k in idx.keys.iter().chain(&idx.include) {
        if let Some(expr) = &k.expr {
            mark_expr_cols(expr, &mut needed);
        } else if let Some(attnum) = k.column {
            if let Ok(slot) = usize::try_from(attnum - 1)
                && let Some(flag) = needed.get_mut(slot)
            {
                *flag = true;
            }
        } else {
            needed.fill(true);
            return needed;
        }
    }
    if let Some(pred) = &idx.predicate {
        mark_expr_cols(pred, &mut needed);
    }
    needed
}

/// Find the duplicate group with the earliest *second* physical rowid in a sorted `(key, rowid)`
/// slice (plus optional NULL rowids when `nulls_not_distinct` is true).
fn check_sorted_scalar_dups<K: Copy + Ord>(
    entries: &[(K, u64)],
    nulls: &[u64],
    nulls_not_distinct: bool,
) -> std::result::Result<(), (Option<K>, u64)> {
    let mut best: Option<(Option<K>, u64)> = None;
    if nulls_not_distinct && nulls.len() >= 2 {
        best = Some((None, nulls[1]));
    }
    let mut i = 0;
    while i < entries.len() {
        let key = entries[i].0;
        let mut j = i + 1;
        while j < entries.len() && entries[j].0 == key {
            j += 1;
        }
        if j - i > 1 {
            let mut min_rowid = entries[i].1;
            let mut second_rowid = entries[i + 1].1;
            if second_rowid < min_rowid {
                std::mem::swap(&mut min_rowid, &mut second_rowid);
            }
            for &(_, r) in &entries[i + 2..j] {
                if r < min_rowid {
                    second_rowid = min_rowid;
                    min_rowid = r;
                } else if r < second_rowid {
                    second_rowid = r;
                }
            }
            if best.is_none_or(|(_, best_second)| second_rowid < best_second) {
                best = Some((Some(key), second_rowid));
            }
        }
        i = j;
    }
    match best {
        Some(dup) => Err(dup),
        None => Ok(()),
    }
}

fn emit_scalar_entries<K: Copy + Ord>(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    entries: Vec<(K, u64)>,
    nulls: Vec<u64>,
    already_sorted_strict: bool,
    check: bool,
    key_body_len: usize,
    encode_body: impl Fn(K, bool, &mut [u8]),
    to_datum: impl Fn(K) -> Datum,
) -> Result<Option<BulkBuildStats>> {
    let kc = idx.key_cols[0];
    let desc = kc.desc;
    let null_tag = if kc.nulls_first { 0x00u8 } else { 0xFFu8 };
    let deduplicates = index_key::deduplicates(&ex.cx.se.env, idx);
    let oid_bytes = index_key::index_prefix(idx.oid);
    let mut width = sizes::KeyWidth::default();
    let sample_count = entries.len().min(1024);
    for &(k, _) in &entries[..sample_count] {
        if width.full() {
            break;
        }
        let d = to_datum(k);
        width.add(ex, idx, std::iter::once(&d))?;
    }
    let avg_key_width = width.average();
    if idx.unique && (!already_sorted_strict || (idx.nulls_not_distinct && nulls.len() >= 2)) {
        match check_sorted_scalar_dups(&entries, &nulls, idx.nulls_not_distinct) {
            Ok(()) => {}
            Err((dup_key, _)) => {
                if !check {
                    return Ok(None);
                }
                let datum = dup_key.map_or(Datum::Null, &to_datum);
                return Err(index_maint::duplicate_key(ex, td, idx, &[datum])?);
            }
        }
    }
    let written = (entries.len() + nulls.len()) as u64;
    if nulls.is_empty() {
        let key_len = 4 + 1 + key_body_len + if idx.unique { 0 } else { 8 };
        let stride = key_len + 8;
        let mut buf = Vec::with_capacity(entries.len() * stride);
        let mut scratch = [0u8; 29];
        scratch[..4].copy_from_slice(&oid_bytes);
        scratch[4] = 0x80;
        let body_end = 5 + key_body_len;
        if idx.unique {
            for (k, rowid) in entries {
                encode_body(k, desc, &mut scratch[5..body_end]);
                let mut val = rowid.to_be_bytes();
                if deduplicates {
                    index_key::mark_built(&mut val);
                }
                scratch[body_end..body_end + 8].copy_from_slice(&val);
                buf.extend_from_slice(&scratch[..stride]);
            }
        } else {
            for (k, rowid) in entries {
                encode_body(k, desc, &mut scratch[5..body_end]);
                let rbytes = rowid.to_be_bytes();
                scratch[body_end..body_end + 8].copy_from_slice(&rbytes);
                let mut val = rbytes;
                if deduplicates {
                    index_key::mark_built(&mut val);
                }
                scratch[body_end + 8..body_end + 16].copy_from_slice(&val);
                buf.extend_from_slice(&scratch[..stride]);
            }
        }
        ex.txn().put_sorted_fixed(key_len, 8, buf)?;
        return Ok(Some(BulkBuildStats { entries: written, avg_key_width }));
    }
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(entries.len() + nulls.len());
    let push_nulls = |pairs: &mut Vec<(Vec<u8>, Vec<u8>)>| {
        for &rowid in &nulls {
            let own_key = idx.unique && idx.nulls_not_distinct;
            let mut key = Vec::with_capacity(4 + 1 + if own_key { 0 } else { 8 });
            key.extend_from_slice(&oid_bytes);
            key.push(null_tag);
            let rbytes = rowid.to_be_bytes();
            if !own_key {
                key.extend_from_slice(&rbytes);
            }
            let mut val = rbytes.to_vec();
            if deduplicates {
                index_key::mark_built(&mut val);
            }
            pairs.push((key, val));
        }
    };
    if kc.nulls_first {
        push_nulls(&mut pairs);
    }
    let body_end = 5 + key_body_len;
    let mut scratch = [0u8; 13];
    scratch[..4].copy_from_slice(&oid_bytes);
    scratch[4] = 0x80;
    for (k, rowid) in entries {
        let key_len = 4 + 1 + key_body_len + if idx.unique { 0 } else { 8 };
        let mut key = Vec::with_capacity(key_len);
        encode_body(k, desc, &mut scratch[5..body_end]);
        key.extend_from_slice(&scratch[..body_end]);
        let rbytes = rowid.to_be_bytes();
        if !idx.unique {
            key.extend_from_slice(&rbytes);
        }
        let mut val = rbytes.to_vec();
        if deduplicates {
            index_key::mark_built(&mut val);
        }
        pairs.push((key, val));
    }
    if !kc.nulls_first {
        push_nulls(&mut pairs);
    }
    ex.txn().put_sorted_fresh(pairs)?;
    Ok(Some(BulkBuildStats { entries: written, avg_key_width }))
}

/// Stable LSD radix sort over `(order_key, rowid)` pairs for 32-bit order-preserving keys.
/// Skips any 11/11/10-bit pass where all keys share the same bucket.
fn radix_sort_u32_pairs(entries: &mut Vec<(u32, u64)>) {
    if entries.len() < 128 {
        entries.sort_unstable();
        return;
    }
    let mut scratch = vec![(0u32, 0u64); entries.len()];
    let mut src_is_entries = true;
    for (shift, mask, buckets) in [(0u32, 0x7FFu32, 2048usize), (11, 0x7FF, 2048), (22, 0x3FF, 1024)] {
        let src: &[(u32, u64)] = if src_is_entries { entries.as_slice() } else { scratch.as_slice() };
        let first_b = ((src[0].0 >> shift) & mask) as usize;
        let mut counts = [0u32; 2048];
        let mut all_same = true;
        for &(k, _) in src {
            let b = ((k >> shift) & mask) as usize;
            counts[b] += 1;
            if b != first_b {
                all_same = false;
            }
        }
        if all_same {
            continue;
        }
        let mut sum = 0u32;
        for c in &mut counts[..buckets] {
            let n = *c;
            *c = sum;
            sum += n;
        }
        let (src, dst) = if src_is_entries {
            (entries.as_slice(), scratch.as_mut_slice())
        } else {
            (scratch.as_slice(), entries.as_mut_slice())
        };
        for &pair in src {
            let b = ((pair.0 >> shift) & mask) as usize;
            let pos = counts[b] as usize;
            counts[b] = (pos + 1) as u32;
            dst[pos] = pair;
        }
        src_is_entries = !src_is_entries;
    }
    if !src_is_entries {
        entries.copy_from_slice(&scratch);
    }
}

/// Stable LSD radix sort over `(order_key, rowid)` pairs for 64-bit order-preserving keys.
/// Skips any 11-bit pass where all keys share the same bucket.
fn radix_sort_u64_pairs(entries: &mut Vec<(u64, u64)>) {
    if entries.len() < 128 {
        entries.sort_unstable();
        return;
    }
    let mut scratch = vec![(0u64, 0u64); entries.len()];
    let mut src_is_entries = true;
    for (shift, mask, buckets) in [
        (0u32, 0x7FFu64, 2048usize),
        (11, 0x7FF, 2048),
        (22, 0x7FF, 2048),
        (33, 0x7FF, 2048),
        (44, 0x7FF, 2048),
        (55, 0x1FF, 512),
    ] {
        let src: &[(u64, u64)] = if src_is_entries { entries.as_slice() } else { scratch.as_slice() };
        let first_b = ((src[0].0 >> shift) & mask) as usize;
        let mut counts = [0u32; 2048];
        let mut all_same = true;
        for &(k, _) in src {
            let b = ((k >> shift) & mask) as usize;
            counts[b] += 1;
            if b != first_b {
                all_same = false;
            }
        }
        if all_same {
            continue;
        }
        let mut sum = 0u32;
        for c in &mut counts[..buckets] {
            let n = *c;
            *c = sum;
            sum += n;
        }
        let (src, dst) = if src_is_entries {
            (entries.as_slice(), scratch.as_mut_slice())
        } else {
            (scratch.as_slice(), entries.as_mut_slice())
        };
        for &pair in src {
            let b = ((pair.0 >> shift) & mask) as usize;
            let pos = counts[b] as usize;
            counts[b] = (pos + 1) as u32;
            dst[pos] = pair;
        }
        src_is_entries = !src_is_entries;
    }
    if !src_is_entries {
        entries.copy_from_slice(&scratch);
    }
}

fn try_build_scalar_int_index(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    check: bool,
    heap_spec: Option<&RawHeapSpec>,
) -> Result<Option<(BulkBuildStats, bool, Option<(u32, u64)>)>> {
    if idx.keys.len() != 1
        || !idx.include.is_empty()
        || idx.predicate.is_some()
        || idx.keys[0].expr.is_some()
        || idx.deferrable
        || idx.is_compared()
        || crate::index_method::handles(idx)
        || idx.key_cols.len() != 1
    {
        return Ok(None);
    }
    let Some(attnum) = idx.keys[0].column else {
        return Ok(None);
    };
    let Ok(col_idx) = usize::try_from(attnum - 1) else {
        return Ok(None);
    };
    let Some(col) = td.cols.get(col_idx) else {
        return Ok(None);
    };
    if col.dropped || col.missing.is_some() || idx.key_cols[0].ty.oid != col.ty.oid {
        return Ok(None);
    }
    let is_int4 = col.ty.oid == oids::INT4;
    let is_oid = col.ty.oid == oids::OID;
    let is_int8 = col.ty.oid == oids::INT8;
    if !is_int4 && !is_oid && !is_int8 {
        return Ok(None);
    }
    if row_order::has_moved_rows(ex, td.oid)? {
        return Ok(None);
    }
    idx.check_usable()?;
    let desc = idx.key_cols[0].desc;
    let flip32 = if desc { u32::MAX } else { 0 };
    let sign32 = if is_oid { 0u32 } else { 0x8000_0000u32 };
    let flip64 = if desc { u64::MAX } else { 0 };
    let prefix = td.oid.to_be_bytes();
    let next = td.oid.checked_add(1).map(u32::to_be_bytes);
    let upper = match &next {
        Some(b) => Bound::Excluded(&b[..]),
        None => Bound::Unbounded,
    };
    let mut hc = heap_spec.cloned().map(RawHeapAccum::new);
    let mut ticks = 0u32;
    if is_int4 || is_oid {
        let mut entries: Vec<(u32, u64)> = Vec::new();
        let mut nulls: Vec<u64> = Vec::new();
        let mut already_sorted = true;
        let mut prev_k: Option<u32> = None;
        let mut raw_extract_failed = false;
        let raw_done = if let Some(end) = &next {
            let visited = ex.cx.txn.visit_prefix_raw(&prefix[..], &end[..], &mut |k, v| {
                let rowid = rowstore::rowid_of_key(k)?;
                let Some((slot, has_long, tuple)) = split_raw_row(v, rowid) else {
                    raw_extract_failed = true;
                    return Ok(false);
                };
                let extracted = if is_oid {
                    extract_raw_oid_from_tuple(tuple, col_idx)
                } else {
                    extract_raw_int4_from_tuple(tuple, col_idx).map(|opt| opt.map(|x| x as u32))
                };
                let Some(extracted) = extracted else {
                    raw_extract_failed = true;
                    return Ok(false);
                };
                if let Some(accum) = hc.as_mut() {
                    accum.observe_tuple(slot, has_long, tuple);
                }
                match extracted {
                    None => nulls.push(rowid),
                    Some(val) => {
                        let okey = (val ^ sign32) ^ flip32;
                        if let Some(p) = prev_k
                            && p >= okey
                        {
                            already_sorted = false;
                        }
                        prev_k = Some(okey);
                        entries.push((okey, rowid));
                    }
                }
                Ok(true)
            })?;
            if raw_extract_failed {
                return Ok(None);
            }
            visited
        } else {
            false
        };
        if !raw_done {
            entries.clear();
            nulls.clear();
            already_sorted = true;
            prev_k = None;
            if let Some(accum) = hc.as_mut() {
                accum.reset();
            }
            let it = ex.cx.txn.scan(Bound::Included(&prefix[..]), upper)?;
            for item in it {
                ex.tick(&mut ticks)?;
                let (k, v) = item?;
                let rowid = rowstore::rowid_of_key(&k)?;
                let Some((slot, has_long, tuple)) = split_raw_row(&v, rowid) else {
                    return Ok(None);
                };
                let extracted = if is_oid {
                    extract_raw_oid_from_tuple(tuple, col_idx)
                } else {
                    extract_raw_int4_from_tuple(tuple, col_idx).map(|opt| opt.map(|x| x as u32))
                };
                let Some(extracted) = extracted else {
                    return Ok(None);
                };
                if let Some(accum) = hc.as_mut() {
                    accum.observe_tuple(slot, has_long, tuple);
                }
                match extracted {
                    None => nulls.push(rowid),
                    Some(val) => {
                        let okey = (val ^ sign32) ^ flip32;
                        if let Some(p) = prev_k
                            && p >= okey
                        {
                            already_sorted = false;
                        }
                        prev_k = Some(okey);
                        entries.push((okey, rowid));
                    }
                }
            }
        }
        if !already_sorted {
            radix_sort_u32_pairs(&mut entries);
        }
        let saw_null = !nulls.is_empty();
        let heap_count = hc.as_ref().and_then(RawHeapAccum::finish);
        let stats = emit_scalar_entries(
            ex,
            td,
            idx,
            entries,
            nulls,
            already_sorted,
            check,
            4,
            |v, _d, out| out.copy_from_slice(&v.to_be_bytes()),
            |k| {
                let raw = (k ^ flip32) ^ sign32;
                if is_oid { Datum::Oid(raw) } else { Datum::Int4(raw as i32) }
            },
        )?;
        return Ok(stats.map(|s| (s, saw_null, heap_count)));
    }
    let mut entries: Vec<(u64, u64)> = Vec::new();
    let mut nulls: Vec<u64> = Vec::new();
    let mut already_sorted = true;
    let mut prev_k: Option<u64> = None;
    let mut raw_extract_failed = false;
    let raw_done = if let Some(end) = &next {
        let visited = ex.cx.txn.visit_prefix_raw(&prefix[..], &end[..], &mut |k, v| {
            let rowid = rowstore::rowid_of_key(k)?;
            let Some((slot, has_long, tuple)) = split_raw_row(v, rowid) else {
                raw_extract_failed = true;
                return Ok(false);
            };
            let Some(extracted) = extract_raw_int8_from_tuple(tuple, col_idx) else {
                raw_extract_failed = true;
                return Ok(false);
            };
            if let Some(accum) = hc.as_mut() {
                accum.observe_tuple(slot, has_long, tuple);
            }
            match extracted {
                None => nulls.push(rowid),
                Some(val) => {
                    let okey = ((val as u64) ^ 0x8000_0000_0000_0000) ^ flip64;
                    if let Some(p) = prev_k
                        && p >= okey
                    {
                        already_sorted = false;
                    }
                    prev_k = Some(okey);
                    entries.push((okey, rowid));
                }
            }
            Ok(true)
        })?;
        if raw_extract_failed {
            return Ok(None);
        }
        visited
    } else {
        false
    };
    if !raw_done {
        entries.clear();
        nulls.clear();
        already_sorted = true;
        prev_k = None;
        if let Some(accum) = hc.as_mut() {
            accum.reset();
        }
        let it = ex.cx.txn.scan(Bound::Included(&prefix[..]), upper)?;
        for item in it {
            ex.tick(&mut ticks)?;
            let (k, v) = item?;
            let rowid = rowstore::rowid_of_key(&k)?;
            let Some((slot, has_long, tuple)) = split_raw_row(&v, rowid) else {
                return Ok(None);
            };
            let Some(extracted) = extract_raw_int8_from_tuple(tuple, col_idx) else {
                return Ok(None);
            };
            if let Some(accum) = hc.as_mut() {
                accum.observe_tuple(slot, has_long, tuple);
            }
            match extracted {
                None => nulls.push(rowid),
                Some(val) => {
                    let okey = ((val as u64) ^ 0x8000_0000_0000_0000) ^ flip64;
                    if let Some(p) = prev_k
                        && p >= okey
                    {
                        already_sorted = false;
                    }
                    prev_k = Some(okey);
                    entries.push((okey, rowid));
                }
            }
        }
    }
    if !already_sorted {
        radix_sort_u64_pairs(&mut entries);
    }
    let saw_null = !nulls.is_empty();
    let heap_count = hc.as_ref().and_then(RawHeapAccum::finish);
    let stats = emit_scalar_entries(
        ex,
        td,
        idx,
        entries,
        nulls,
        already_sorted,
        check,
        8,
        |v, _d, out| out.copy_from_slice(&v.to_be_bytes()),
        |k| Datum::Int8(((k ^ flip64) ^ 0x8000_0000_0000_0000) as i64),
    )?;
    Ok(stats.map(|s| (s, saw_null, heap_count)))
}

/// One prepared index entry awaiting sorting and duplicate detection.
#[derive(Clone, Debug)]
pub struct PendingEntry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub rowid: u64,
    /// Prefix length participating in uniqueness checking (`0` = non-unique or NULL key).
    pub probe_len: usize,
}

/// Summary of a sorted bulk B+tree index build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkBuildStats {
    pub entries: u64,
    pub avg_key_width: usize,
}

/// Sort `entries` strictly by `(key, rowid)` and check uniqueness in one linear pass.
///
/// When `check_unique` is `true` and duplicate non-empty `probe` prefixes exist, returns
/// `Err((first_rowid, second_rowid))` for the duplicate group whose *second* physical rowid is
/// earliest (matching PostgreSQL's physical-order duplicate error reporting).
pub fn sort_and_check_unique(
    entries: &mut [PendingEntry],
    check_unique: bool,
) -> std::result::Result<(), (u64, u64)> {
    entries.sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.rowid.cmp(&b.rowid)));
    if !check_unique || entries.len() < 2 {
        return Ok(());
    }
    let mut best_dup: Option<(u64, u64)> = None;
    let mut i = 0;
    while i < entries.len() {
        let plen = entries[i].probe_len;
        if plen == 0 || plen > entries[i].key.len() {
            i += 1;
            continue;
        }
        let probe = &entries[i].key[..plen];
        let mut j = i + 1;
        while j < entries.len()
            && entries[j].probe_len == plen
            && entries[j].key.len() >= plen
            && &entries[j].key[..plen] == probe
        {
            j += 1;
        }
        if j - i > 1 {
            // Find the earliest two physical rowids in this duplicate group.
            let mut min_rowid = entries[i].rowid;
            let mut second_rowid = entries[i + 1].rowid;
            if second_rowid < min_rowid {
                std::mem::swap(&mut min_rowid, &mut second_rowid);
            }
            for item in &entries[i + 2..j] {
                if item.rowid < min_rowid {
                    second_rowid = min_rowid;
                    min_rowid = item.rowid;
                } else if item.rowid < second_rowid {
                    second_rowid = item.rowid;
                }
            }
            if best_dup.is_none_or(|(_, best_second)| second_rowid < best_second) {
                best_dup = Some((min_rowid, second_rowid));
            }
        }
        i = j;
    }
    match best_dup {
        Some(pair) => Err(pair),
        None => Ok(()),
    }
}

/// Rewrite duplicate unique entries (only when `check_unique == false`, e.g. `CLUSTER`/`ALTER TYPE`)
/// to use rowid-suffixed keys so every row remains indexed.
pub fn disambiguate_unchecked_duplicates(entries: &mut [PendingEntry]) {
    let mut i = 0;
    while i < entries.len() {
        let plen = entries[i].probe_len;
        if plen == 0 || plen > entries[i].key.len() {
            i += 1;
            continue;
        }
        let probe = entries[i].key[..plen].to_vec();
        let mut j = i + 1;
        while j < entries.len()
            && entries[j].probe_len == plen
            && entries[j].key.len() >= plen
            && &entries[j].key[..plen] == probe.as_slice()
        {
            j += 1;
        }
        if j - i > 1 {
            // Keep the lowest physical rowid unsuffixed; suffix all later rows.
            let mut owner_pos = i;
            for k in i + 1..j {
                if entries[k].rowid < entries[owner_pos].rowid {
                    owner_pos = k;
                }
            }
            for (k, entry) in entries[i..j].iter_mut().enumerate() {
                if i + k != owner_pos {
                    entry.key = index_key::with_rowid(&probe, entry.rowid);
                }
            }
        }
        i = j;
    }
    entries.sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.rowid.cmp(&b.rowid)));
}

/// Detailed outcome of a sorted bulk B+tree index build, carrying optional fused NULL-check
/// flags (indexed by `track_null_attnums`) and optional raw heap `(pages, tuples)` count.
pub(crate) struct DetailedBuildResult {
    pub stats: BulkBuildStats,
    pub fused_nulls: Vec<(i16, bool)>,
    pub heap_count: Option<(u32, u64)>,
}

/// Collect, sort, validate uniqueness, and write all entries of B+tree index `idx` on `td`
/// in ascending key order.
pub fn build_sorted_btree_index(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    fresh: bool,
    check: bool,
) -> Result<BulkBuildStats> {
    Ok(build_sorted_btree_index_detailed(ex, td, idx, fresh, check, None, &[])?.stats)
}

/// [`build_sorted_btree_index`] with optional fused `(pages, tuples)` heap counting and
/// `ValidateNotNull` tracking for plain non-partial key columns listed in `track_null_attnums`.
pub(crate) fn build_sorted_btree_index_detailed(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    fresh: bool,
    check: bool,
    heap_spec: Option<RawHeapSpec>,
    track_null_attnums: &[i16],
) -> Result<DetailedBuildResult> {
    if fresh
        && let Some((stats, saw_null, heap_count)) =
            try_build_scalar_int_index(ex, td, idx, check, heap_spec.as_ref())?
    {
        let fused_nulls = match idx.keys.first().and_then(|k| k.column) {
            Some(attnum) if idx.predicate.is_none() && track_null_attnums.contains(&attnum) => {
                vec![(attnum, saw_null)]
            }
            _ => Vec::new(),
        };
        return Ok(DetailedBuildResult { stats, fused_nulls, heap_count });
    }

    let mut needed = needed_columns(td, idx);
    let fuse_targets: Vec<(i16, usize)> = if idx.predicate.is_none() {
        track_null_attnums
            .iter()
            .copied()
            .filter_map(|attnum| {
                let is_plain_key = idx.keys.iter().any(|k| k.expr.is_none() && k.column == Some(attnum));
                if !is_plain_key {
                    return None;
                }
                let slot = usize::try_from(attnum - 1).ok()?;
                let col = td.cols.get(slot)?;
                if col.generated == Some(pgarbor_catalog::model::GeneratedKind::Virtual) {
                    return None;
                }
                needed[slot] = true;
                Some((attnum, slot))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut saw_null_flags = vec![false; fuse_targets.len()];
    let mut cursor = HeapCursor::new(td.oid);
    let mut entries: Vec<PendingEntry> = Vec::new();
    let mut ticks: u32 = 0;
    let mut width = sizes::KeyWidth::default();
    let deduplicates = index_key::deduplicates(&ex.cx.se.env, idx);

    while let Some((rowid, row)) = cursor.next(ex, td, Some(&needed))? {
        ex.tick(&mut ticks)?;
        for (flag, &(_, slot)) in saw_null_flags.iter_mut().zip(&fuse_targets) {
            if !*flag && row.get(slot).is_none_or(Datum::is_null) {
                *flag = true;
            }
        }
        let mut e = match index_key::make_entry(ex, idx, rowid, &row)? {
            Some(e) => e,
            None => continue,
        };
        e.check_size(ex, idx, rowid, &row)?;
        if deduplicates {
            index_key::mark_built(&mut e.value);
        }
        if !width.full() {
            let includes = idx
                .include
                .iter()
                .map(|k| k.column.and_then(|a| row.get(usize::try_from(a - 1).ok()?)));
            width.add(ex, idx, e.values.iter().chain(includes.map(|v| v.unwrap_or(&Datum::Null))))?;
        }
        let probe_len = e.probe.as_ref().map_or(0, Vec::len);
        entries.push(PendingEntry {
            key: e.key,
            value: e.value,
            rowid,
            probe_len,
        });
    }

    if let Err((first_rowid, _dup_rowid)) = sort_and_check_unique(&mut entries, check && idx.unique) {
        let first_row = rowstore::get_row(ex, td, first_rowid)?;
        let values = match &first_row {
            Some(row) => index_key::make_entry(ex, idx, first_rowid, row)?
                .map(|e| e.values)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        return Err(index_maint::duplicate_key(ex, td, idx, &values)?);
    }
    if !check && idx.unique {
        disambiguate_unchecked_duplicates(&mut entries);
    }

    let written = entries.len() as u64;
    if fresh {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = entries.into_iter().map(|e| (e.key, e.value)).collect();
        ex.txn().put_sorted_fresh(pairs)?;
    } else {
        for entry in entries {
            ex.tick(&mut ticks)?;
            ex.txn().put(&entry.key, &entry.value)?;
        }
    }
    let fused_nulls = fuse_targets
        .into_iter()
        .zip(saw_null_flags)
        .map(|((attnum, _), saw_null)| (attnum, saw_null))
        .collect();
    Ok(DetailedBuildResult {
        stats: BulkBuildStats {
            entries: written,
            avg_key_width: width.average(),
        },
        fused_nulls,
        heap_count: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_and_check_unique_reports_earliest_physical_rowid() {
        let mut entries = vec![
            PendingEntry { key: b"b".to_vec(), value: vec![], rowid: 1, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![], rowid: 9, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![], rowid: 3, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![], rowid: 7, probe_len: 1 },
        ];
        assert_eq!(sort_and_check_unique(&mut entries, true), Err((3, 7)));
    }

    #[test]
    fn sort_and_check_unique_orders_entries_strictly_ascending() {
        let mut entries = vec![
            PendingEntry { key: b"c".to_vec(), value: vec![3], rowid: 3, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![1], rowid: 1, probe_len: 1 },
            PendingEntry { key: b"b".to_vec(), value: vec![2], rowid: 2, probe_len: 1 },
            PendingEntry { key: b"n1".to_vec(), value: vec![4], rowid: 4, probe_len: 0 },
            PendingEntry { key: b"n1".to_vec(), value: vec![5], rowid: 5, probe_len: 0 },
        ];
        assert_eq!(sort_and_check_unique(&mut entries, true), Ok(()));
        let keys: Vec<&[u8]> = entries.iter().map(|e| e.key.as_slice()).collect();
        assert_eq!(keys, vec![&b"a"[..], &b"b"[..], &b"c"[..], &b"n1"[..], &b"n1"[..]]);
    }

    #[test]
    fn disambiguate_keeps_lowest_rowid_unsuffixed() {
        let mut entries = vec![
            PendingEntry { key: b"dup".to_vec(), value: vec![], rowid: 5, probe_len: 3 },
            PendingEntry { key: b"dup".to_vec(), value: vec![], rowid: 2, probe_len: 3 },
        ];
        sort_and_check_unique(&mut entries, false).unwrap();
        disambiguate_unchecked_duplicates(&mut entries);
        assert_eq!(entries[0].key, b"dup".to_vec());
        assert_eq!(entries[0].rowid, 2);
        assert_eq!(entries[1].key, index_key::with_rowid(b"dup", 5));
        assert_eq!(entries[1].rowid, 5);
    }

    #[test]
    fn raw_int4_and_int8_extraction_and_scalar_dup_order() {
        let tuple = pgarbor_types::tuple::encode_row(&[
            Datum::Text("skip-me".to_string()),
            Datum::Int4(-42),
            Datum::Int8(123_456_789_012),
            Datum::Null,
        ])
        .unwrap();
        let mut stored = Vec::new();
        RowHeader::new(7, 0, 1).encode(1, &mut stored);
        stored.extend_from_slice(&tuple);

        assert_eq!(extract_raw_int4(&stored, 1, 1), Some(Some(-42)));
        assert_eq!(extract_raw_int8(&stored, 1, 2), Some(Some(123_456_789_012)));
        assert_eq!(extract_raw_int4(&stored, 1, 3), Some(None));
        assert_eq!(extract_raw_int8(&stored, 1, 3), Some(None));
        assert_eq!(extract_raw_int4(&stored, 1, 0), None);

        let pairs = [(1i32, 9u64), (1, 12), (2, 3), (2, 7)];
        assert_eq!(check_sorted_scalar_dups(&pairs, &[], false), Err((Some(2), 7)));
        assert_eq!(check_sorted_scalar_dups(&pairs, &[1, 5], true), Err((None, 5)));
        assert_eq!(check_sorted_scalar_dups(&[(1, 1), (2, 2)], &[3, 4], false), Ok(()));
    }

    #[test]
    fn raw_oid_extraction_and_phys_size_matches_physical_module() {
        let env = pgarbor_types::registry::builtin_env();
        let rows: Vec<Vec<Datum>> = vec![
            vec![Datum::Int4(1), Datum::Oid(42), Datum::Text("hello".into()), Datum::Bool(true)],
            vec![Datum::Int4(2), Datum::Null, Datum::Text("a".repeat(130)), Datum::Bool(false)],
            vec![Datum::Int4(3), Datum::Oid(u32::MAX), Datum::Text(String::new()), Datum::Null],
        ];
        let col_types = [oids::INT4, oids::OID, oids::TEXT, oids::BOOL];
        let col_storage = [b'p', b'p', b'x', b'p'];
        let stored_cols: Vec<pgarbor_types::physical::StoredColumn> = col_types
            .iter()
            .zip(col_storage.iter())
            .map(|(&ty, &storage)| pgarbor_types::physical::StoredColumn {
                ty: pgarbor_types::TypeId::of(ty),
                storage: Some(storage),
                compression: pgarbor_types::varlena::Compression::Pglz,
                compressed: false,
                pinned: false,
                toast_target: None,
            })
            .collect();
        for (i, row) in rows.iter().enumerate() {
            let tuple = pgarbor_types::tuple::encode_row(row).unwrap();
            let (expected, _) = pgarbor_types::physical::stored_row(env, &stored_cols, row).unwrap();
            assert_eq!(raw_tuple_phys_size(&tuple, &col_types, &col_storage), Some(expected), "row {i}");
            let mut stored = Vec::new();
            RowHeader::new(7, 0, i as u64 + 1).encode(i as u64 + 1, &mut stored);
            stored.extend_from_slice(&tuple);
            let expected_oid = match row[1] {
                Datum::Oid(v) => Some(v),
                Datum::Null => None,
                _ => unreachable!(),
            };
            assert_eq!(extract_raw_oid(&stored, i as u64 + 1, 1), Some(expected_oid));
        }
    }

    #[test]
    fn radix_sort_u64_pairs_sorts_mixed_values() {
        let mut entries = vec![
            (u64::MAX, 1),
            (0, 2),
            (0x8000_0000_0000_0000, 3),
            (42, 9),
            (42, 4),
            (1 << 45, 5),
        ];
        let mut expected = entries.clone();
        // Pad to trigger radix sort path (>= 128 items).
        for i in 0..200u64 {
            let pair = ((i.wrapping_mul(6364136223846793005)).rotate_left(17), i + 10);
            entries.push(pair);
            expected.push(pair);
        }
        // radix_sort_u64_pairs is a stable sort by the 64-bit key, preserving input order on ties.
        expected.sort_by_key(|&(k, _)| k);
        radix_sort_u64_pairs(&mut entries);
        assert_eq!(entries, expected);
    }
}
