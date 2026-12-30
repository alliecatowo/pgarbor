use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{Oid, Result, RowHeader};
use pgarbor_types::oids;
use pgarbor_types::physical::{max_align, LINE_POINTER, PAGE_HEADER, PAGE_SIZE, TUPLE_HEADER};
use pgarbor_types::tuple::{
    skip_bytes, skip_simple_value as skip_value, take_varint, TUPLE_FORMAT_V1 as TUPLE_V1,
    TUPLE_FORMAT_V2 as TUPLE_V2, T_BYTEA, T_CHAR, T_DATE, T_FALSE, T_FLOAT4, T_FLOAT8, T_INT2,
    T_INT4, T_INT8, T_NULL, T_OID, T_TEXT, T_TIME, T_TIMESTAMP, T_TIMESTAMPTZ, T_TIMETZ, T_TRUE,
    T_UUID,
};

use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

const HEAP_CAPACITY: usize = PAGE_SIZE - PAGE_HEADER;
const MAX_HEAP_TUPLE: usize = PAGE_SIZE - 32;
const NEARLY_EMPTY: usize = MAX_HEAP_TUPLE - (291 / 8) * 4;
const TOAST_THRESHOLD: usize = 2032;
const ROWVER_MARKER_VALUES: u8 = 0x88;
const ROWVER_FLAGS_MASK: u8 = 0x57;

/// Extract the value of column `col_idx` (0-based) directly from raw stored row bytes if the
/// tuple header and preceding columns match simple encodings. Returns `None` to fall back to the
/// general decoder.
fn seek_raw_column(stored: &[u8], rowid: u64, col_idx: usize) -> Option<&[u8]> {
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

pub(super) fn extract_raw_int4_from_tuple(tuple: &[u8], col_idx: usize) -> Option<Option<i32>> {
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

pub(super) fn extract_raw_int8_from_tuple(tuple: &[u8], col_idx: usize) -> Option<Option<i64>> {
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

pub(super) fn extract_raw_oid_from_tuple(tuple: &[u8], col_idx: usize) -> Option<Option<u32>> {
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
pub(super) fn extract_raw_int4(stored: &[u8], rowid: u64, col_idx: usize) -> Option<Option<i32>> {
    let (_, _, tuple) = split_raw_row(stored, rowid)?;
    extract_raw_int4_from_tuple(tuple, col_idx)
}

#[cfg(test)]
pub(super) fn extract_raw_int8(stored: &[u8], rowid: u64, col_idx: usize) -> Option<Option<i64>> {
    let (_, _, tuple) = split_raw_row(stored, rowid)?;
    extract_raw_int8_from_tuple(tuple, col_idx)
}

#[cfg(test)]
pub(super) fn extract_raw_oid(stored: &[u8], rowid: u64, col_idx: usize) -> Option<Option<u32>> {
    let (_, _, tuple) = split_raw_row(stored, rowid)?;
    extract_raw_oid_from_tuple(tuple, col_idx)
}

/// Split a raw stored row into `(slot, has_long_values, tuple_bytes)`.
pub(super) fn split_raw_row(stored: &[u8], rowid: u64) -> Option<(u64, bool, &[u8])> {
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
pub(super) fn raw_tuple_phys_size(tuple: &[u8], col_types: &[Oid], col_storage: &[u8]) -> Option<usize> {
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

pub(super) struct RawHeapAccum {
    spec: RawHeapSpec,
    blocks: u32,
    cur_used: usize,
    live_end: u32,
    tuples: u64,
    ok: bool,
}

impl RawHeapAccum {
    pub(super) fn new(spec: RawHeapSpec) -> Self {
        Self { spec, blocks: 0, cur_used: 0, live_end: 0, tuples: 0, ok: true }
    }

    pub(super) fn reset(&mut self) {
        self.blocks = 0;
        self.cur_used = 0;
        self.live_end = 0;
        self.tuples = 0;
        self.ok = true;
    }

    pub(super) fn observe_tuple(&mut self, slot: u64, has_long: bool, tuple: &[u8]) {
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

    pub(super) fn finish(&self) -> Option<(u32, u64)> {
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
