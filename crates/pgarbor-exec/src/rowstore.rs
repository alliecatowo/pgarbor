//! Heap row storage over the KV layer (lease EXE-02, north-star).
//!
//! ## Key and value formats (ON-DISK, frozen v1; ARCHITECTURE §4)
//! * Row key: `[relid u32 BE][rowid u64 BE]` (12 bytes; `pgarbor_core::alloc::row_key`). Row ids are
//!   allocated by `ExecTxn::alloc_rowids` (start at 1, never reused, gaps allowed).
//! * Row value: a version header (`pgarbor_common::rowver`; absent in rows written before it existed)
//!   and `pgarbor_types::tuple::encode_row(values)` with ONE value per attribute slot of the
//!   table at write time (`td.ncols()` values, dropped slots `Null`). Rows written before an
//!   `ADD COLUMN` have fewer values: decoding completes them with [`TableDesc::complete_row`]
//!   (missing-value fast default, else NULL). Rows are never rewritten by ADD/DROP COLUMN.
//! * Keys of one table never collide with its indexes' keys (different leading `relid`).
//!
//! ## Scanning without holding iterators
//! [`HeapCursor`] reads at most [`SCAN_BATCH`] rows per refill with `txn::kv_scan_vec` starting after
//! the last returned key (`Bound::Excluded(last)`), so no `KvIter` is alive between calls and the
//! transaction view can be written (UPDATE/DELETE) while scanning. Rows inserted by this
//! transaction during its own scan MAY be seen if their place is after the cursor position:
//! DML therefore drains its input first (see `modify`).
//!
//! Rows come in their physical order, which is that of the row ids but for the rows an UPDATE moved
//! ([`crate::row_order`]). [`HeapCursor::by_rowid`] keeps to the row ids.
//!
//! ## Locking
//! Plain reads take no locks. [`lock_row`] locks the row key (`ExecTxn::lock_and_read_latest`) and
//! reports what the latest committed version looks like; callers decide (module `modify`).

use pgarbor_common::{LongValue, Oid, PgError, Result, RowHeader};
use pgarbor_types::tuple;
use pgarbor_types::Datum;

use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// Rows fetched per cursor refill.
pub const SCAN_BATCH: usize = 256;

/// `[relid][rowid]` key (12 bytes).
pub fn row_key(relid: Oid, rowid: u64) -> [u8; 12] {
    pgarbor_core::alloc::row_key(relid, rowid)
}

/// Rowid of a heap key; keys that are not exactly 12 bytes are XX001 `invalid heap key`.
pub fn rowid_of_key(key: &[u8]) -> Result<u64> {
    if key.len() != 12 {
        return Err(PgError::corruption(format!("invalid heap key of length {}", key.len())));
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&key[4..12]);
    Ok(u64::from_be_bytes(b))
}

#[inline]
fn rowid_of_key_arr(key: &[u8]) -> Result<(u64, [u8; 12])> {
    let arr: [u8; 12] = key
        .try_into()
        .map_err(|_| PgError::corruption(format!("invalid heap key of length {}", key.len())))?;
    let rowid = u64::from_be_bytes([arr[4], arr[5], arr[6], arr[7], arr[8], arr[9], arr[10], arr[11]]);
    Ok((rowid, arr))
}

/// Encode the values of a complete table row (`td.ncols()` values; dropped slots must be `Null`),
/// without the version header. A row of the
/// wrong width is XX000 (executor bug), never silently padded.
pub fn encode_row(td: &TableDesc, row: &[Datum]) -> Result<Vec<u8>> {
    if row.len() != td.ncols() {
        return Err(PgError::internal(format!(
            "heap row of table {} has {} values for {} attribute slots",
            td.oid,
            row.len(),
            td.ncols()
        )));
    }
    for (i, c) in td.cols.iter().enumerate() {
        if c.dropped && !matches!(row[i], Datum::Null) {
            return Err(PgError::internal(format!(
                "dropped attribute slot {} of table {} holds a non-NULL value",
                c.attnum, td.oid
            )));
        }
    }
    tuple::encode_row(row)
}

/// [`encode_row`] of a row that is written to the file.
fn encode_for_storage(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<Vec<u8>> {
    let tuple = encode_row(td, row)?;
    if tuple::has_stamps(row, &tuple) {
        ex.txn().note_composite_versions();
    }
    Ok(tuple)
}

/// Decode a stored row and complete it to `td.ncols()` values (module docs). `needed`: when
/// `Some`, slots whose flag is false are left `Null` (may use `tuple::decode_columns`).
///
/// Surplus stored values (beyond `ncols()`) are dropped, as [`TableDesc::complete_row`] does. Stored
/// rows shorter than `ncols()` get the column `missing` value for every slot they lack (only for
/// slots that are needed, when a mask is given). Dropped slots are always `Null`.
pub fn decode_row(td: &TableDesc, bytes: &[u8], needed: Option<&[bool]>) -> Result<Vec<Datum>> {
    // The row id only fills in the header of a row stored without one.
    let (header, tuple) = RowHeader::split(0, bytes)?;
    decode_tuple(td, Some(&header), tuple, needed)
}

/// [`decode_row`] of the bytes after the version header.
#[inline]
fn decode_tuple(td: &TableDesc, header: Option<&RowHeader>, bytes: &[u8], needed: Option<&[bool]>) -> Result<Vec<Datum>> {
    let mut row = Vec::new();
    decode_tuple_into(td, header, bytes, needed, &mut row)?;
    Ok(row)
}

/// [`decode_tuple`] writing directly into `out`, reusing its `Vec<Datum>` capacity across rows.
#[inline]
fn decode_tuple_into(
    td: &TableDesc,
    header: Option<&RowHeader>,
    bytes: &[u8],
    needed: Option<&[bool]>,
    out: &mut Vec<Datum>,
) -> Result<()> {
    stored_values_into(td, bytes, needed, out)?;
    if let Some(renamed) = &td.renamed_labels {
        let xmin = header.map_or(0, |h| h.xmin);
        renamed.apply(td, xmin, out)?;
    }
    Ok(())
}

/// Fast header skip when callers only need the tuple payload bytes (never `RowHeader` fields)
/// and already know whether the row is moved. Handles the dominant unmarked-fresh case (`0xA8`
/// + 1-byte varint `xmin`) and frozen legacy rows (`< 0x88`) in a branch; falls back to
///   `RowHeader::split` for all other headers and corruption checks.
#[inline]
fn split_tuple_fast(rowid: u64, value: &[u8]) -> Result<(bool, &[u8])> {
    let Some(&b0) = value.first() else {
        return Ok((false, value));
    };
    if b0 == 0xA8 {
        if let Some(&b1) = value.get(1)
            && b1 & 0x80 == 0
        {
            return Ok((false, &value[2..]));
        }
    } else if b0 < 0x88 {
        return Ok((false, value));
    }
    let (version, tuple) = RowHeader::split(rowid, value)?;
    Ok((version.moved, tuple))
}

/// Read unsigned LEB128 varint (minimal length) from `bytes` starting at `*pos`.
#[inline]
fn take_varint_fast(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let b0 = *bytes.get(*pos)?;
    if b0 & 0x80 == 0 {
        *pos += 1;
        return Some(u64::from(b0));
    }
    let mut v = u64::from(b0 & 0x7f);
    *pos += 1;
    let mut shift = 7u32;
    for _ in 1..10u32 {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        let low = u64::from(b & 0x7f);
        if shift == 63 && low > 1 {
            return None;
        }
        v |= low << shift;
        if b & 0x80 == 0 {
            if b == 0 {
                return None;
            }
            return Some(v);
        }
        shift += 7;
    }
    None
}

/// Skip one v1 tuple datum starting at `*pos` (zero allocation, zero UTF-8 validation).
#[inline]
fn skip_v1_datum(bytes: &[u8], pos: &mut usize) -> Option<()> {
    let tag = *bytes.get(*pos)?;
    *pos += 1;
    match tag {
        0x00..=0x02 => {}
        0x03 => *pos = pos.checked_add(2)?,
        0x04 | 0x06 | 0x0C | 0x15 => *pos = pos.checked_add(4)?,
        0x05 | 0x07 | 0x0D | 0x0F | 0x10 => *pos = pos.checked_add(8)?,
        0x09 | 0x0A | 0x12 => {
            let len = usize::try_from(take_varint_fast(bytes, pos)?).ok()?;
            *pos = pos.checked_add(len)?;
        }
        0x0E => *pos = pos.checked_add(12)?,
        0x0B | 0x11 => *pos = pos.checked_add(16)?,
        0x16 => *pos = pos.checked_add(1)?,
        _ => return None,
    }
    if *pos <= bytes.len() { Some(()) } else { None }
}

/// Decode a single fixed-width scalar column from a plain v1 tuple directly into `(tag, bits)`
/// with zero allocation and zero memcpy of unprojected columns. Still verifies exact tuple end.
#[inline]
fn decode_v1_single_scalar(bytes: &[u8], ncols: usize, col: usize) -> Option<(u8, u64)> {
    if bytes.first().copied()? != 0x01 {
        return None;
    }
    let mut pos = 1usize;
    let stored_n = usize::try_from(take_varint_fast(bytes, &mut pos)?).ok()?;
    if col >= stored_n || stored_n > ncols || stored_n > bytes.len().saturating_sub(pos) {
        return None;
    }
    for _ in 0..col {
        skip_v1_datum(bytes, &mut pos)?;
    }
    let tag = *bytes.get(pos)?;
    pos += 1;
    let bits = match tag {
        0x00..=0x02 => 0u64,
        0x03 => {
            let end = pos.checked_add(2)?;
            let s = bytes.get(pos..end)?;
            pos = end;
            u64::from(u16::from_le_bytes([s[0], s[1]]))
        }
        0x04 | 0x06 | 0x0C | 0x15 => {
            let end = pos.checked_add(4)?;
            let s = bytes.get(pos..end)?;
            pos = end;
            u64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        }
        0x05 | 0x07 | 0x0D | 0x0F | 0x10 => {
            let end = pos.checked_add(8)?;
            let s = bytes.get(pos..end)?;
            pos = end;
            u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
        }
        0x16 => {
            let b = *bytes.get(pos)?;
            pos += 1;
            u64::from(b)
        }
        _ => return None,
    };
    for _ in (col + 1)..stored_n {
        skip_v1_datum(bytes, &mut pos)?;
    }
    if pos != bytes.len() {
        return None;
    }
    Some((tag, bits))
}

#[inline]
fn datum_from_scalar(tag: u8, bits: u64) -> Datum {
    match tag {
        0x01 => Datum::Bool(false),
        0x02 => Datum::Bool(true),
        0x03 => Datum::Int2(bits as u16 as i16),
        0x04 => Datum::Int4(bits as u32 as i32),
        0x05 => Datum::Int8(bits as i64),
        0x06 => Datum::Float4(f32::from_bits(bits as u32)),
        0x07 => Datum::Float8(f64::from_bits(bits)),
        0x0C => Datum::Date(bits as u32 as i32),
        0x0D => Datum::Time(bits as i64),
        0x0F => Datum::Timestamp(bits as i64),
        0x10 => Datum::TimestampTz(bits as i64),
        0x15 => Datum::Oid(bits as u32),
        0x16 => Datum::Char(bits as u8),
        _ => Datum::Null,
    }
}

/// Fast-path single-pass decoder for plain v1 tuples with optional column projection, writing
/// directly into `out` (reusing its `Vec<Datum>` capacity). Skips unwanted columns (including
/// `text`/`bytea`/`json`) with zero UTF-8 validation and zero allocation. Returns `None` on v2
/// tuples, complex tags, surplus columns, or malformed bytes so callers fall back cleanly to the
/// canonical `tuple` decoder (and its exact XX001 errors).
#[inline]
fn decode_v1_projected_into(
    td: &TableDesc,
    bytes: &[u8],
    needed: Option<&[bool]>,
    out: &mut Vec<Datum>,
) -> Option<()> {
    if bytes.first().copied()? != 0x01 {
        return None;
    }
    let mut pos = 1usize;
    let stored_n = usize::try_from(take_varint_fast(bytes, &mut pos)?).ok()?;
    let ncols = td.ncols();
    if stored_n > ncols || stored_n > bytes.len().saturating_sub(pos) {
        return None;
    }
    if let Some(flags) = needed
        && flags.len() != ncols {
            return None;
        }
    out.clear();
    if out.capacity() < ncols {
        out.reserve(ncols - out.capacity());
    }
    for i in 0..stored_n {
        let want = !td.cols[i].dropped && needed.is_none_or(|f| f[i]);
        let tag = *bytes.get(pos)?;
        pos += 1;
        if !want {
            match tag {
                0x00..=0x02 => {}
                0x03 => pos = pos.checked_add(2)?,
                0x04 | 0x06 | 0x0C | 0x15 => pos = pos.checked_add(4)?,
                0x05 | 0x07 | 0x0D | 0x0F | 0x10 => pos = pos.checked_add(8)?,
                0x09 | 0x0A | 0x12 => {
                    let len = usize::try_from(take_varint_fast(bytes, &mut pos)?).ok()?;
                    pos = pos.checked_add(len)?;
                }
                0x0E => pos = pos.checked_add(12)?,
                0x0B | 0x11 => pos = pos.checked_add(16)?,
                0x16 => pos = pos.checked_add(1)?,
                _ => return None,
            }
            if pos > bytes.len() {
                return None;
            }
            out.push(Datum::Null);
            continue;
        }
        let d = match tag {
            0x00 => Datum::Null,
            0x01 => Datum::Bool(false),
            0x02 => Datum::Bool(true),
            0x03 => {
                let end = pos.checked_add(2)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Int2(i16::from_le_bytes([s[0], s[1]]))
            }
            0x04 => {
                let end = pos.checked_add(4)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Int4(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            }
            0x05 => {
                let end = pos.checked_add(8)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Int8(i64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
            }
            0x06 => {
                let end = pos.checked_add(4)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Float4(f32::from_bits(u32::from_le_bytes([s[0], s[1], s[2], s[3]])))
            }
            0x07 => {
                let end = pos.checked_add(8)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Float8(f64::from_bits(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])))
            }
            0x09 => {
                let len = usize::try_from(take_varint_fast(bytes, &mut pos)?).ok()?;
                let end = pos.checked_add(len)?;
                let s = std::str::from_utf8(bytes.get(pos..end)?).ok()?;
                pos = end;
                Datum::Text(s.to_owned())
            }
            0x0C => {
                let end = pos.checked_add(4)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Date(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            }
            0x0D => {
                let end = pos.checked_add(8)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Time(i64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
            }
            0x0F => {
                let end = pos.checked_add(8)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Timestamp(i64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
            }
            0x10 => {
                let end = pos.checked_add(8)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::TimestampTz(i64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
            }
            0x15 => {
                let end = pos.checked_add(4)?;
                let s = bytes.get(pos..end)?;
                pos = end;
                Datum::Oid(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            }
            0x16 => {
                let b = *bytes.get(pos)?;
                pos += 1;
                Datum::Char(b)
            }
            _ => return None,
        };
        out.push(d);
    }
    if pos != bytes.len() {
        return None;
    }
    for (i, c) in td.cols.iter().enumerate().skip(stored_n) {
        if c.dropped || needed.is_some_and(|f| !f[i]) {
            out.push(Datum::Null);
        } else {
            out.push(c.missing.clone().unwrap_or(Datum::Null));
        }
    }
    Some(())
}

/// The values as they are stored, which is what a row no snapshot shows yet was written with: the bytes after the
/// version header, or what [`encode_row`] makes.
pub(crate) fn stored_values(td: &TableDesc, bytes: &[u8], needed: Option<&[bool]>) -> Result<Vec<Datum>> {
    let mut out = Vec::new();
    stored_values_into(td, bytes, needed, &mut out)?;
    Ok(out)
}

/// [`stored_values`] writing directly into `out`, reusing its `Vec<Datum>` capacity across rows.
pub(crate) fn stored_values_into(
    td: &TableDesc,
    bytes: &[u8],
    needed: Option<&[bool]>,
    out: &mut Vec<Datum>,
) -> Result<()> {
    if decode_v1_projected_into(td, bytes, needed, out).is_some() {
        return Ok(());
    }
    let flags = match needed {
        None => {
            let stored = tuple::decode_row(bytes)?;
            *out = td.complete_row(stored);
            return Ok(());
        }
        Some(flags) => flags,
    };
    let ncols = td.ncols();
    if flags.len() != ncols {
        return Err(PgError::internal(format!(
            "needed-column mask of length {} for table {} with {} attribute slots",
            flags.len(),
            td.oid,
            ncols
        )));
    }
    let wanted: Vec<usize> = (0..ncols).filter(|&i| flags[i] && !td.cols[i].dropped).collect();
    // ncols_hint = 0: the result has exactly as many entries as the row stores, so `stored.len()`
    // tells which slots were present in the row (a stored NULL differs from a missing slot).
    let mut stored = tuple::decode_columns(bytes, &wanted, 0)?;
    let stored_n = stored.len();
    out.clear();
    if out.capacity() < ncols {
        out.reserve(ncols - out.capacity());
    }
    for (i, c) in td.cols.iter().enumerate() {
        if c.dropped || !flags[i] {
            out.push(Datum::Null);
        } else if i < stored_n {
            out.push(std::mem::replace(&mut stored[i], Datum::Null));
        } else {
            out.push(c.missing.clone().unwrap_or(Datum::Null));
        }
    }
    Ok(())
}

/// A stored value: `header`, then the encoded row.
fn stored(header: &RowHeader, rowid: u64, values: &[LongValue], tuple: &[u8]) -> Vec<u8> {
    let mut value = Vec::with_capacity(tuple.len() + 8 + 8 * values.len());
    header.encode_with(rowid, values, &mut value);
    value.extend_from_slice(tuple);
    value
}

thread_local! {
    static HEAP_SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct ScratchBuf(Vec<u8>);

impl ScratchBuf {
    fn take() -> Self {
        let mut buf = HEAP_SCRATCH
            .try_with(|c| c.try_borrow_mut().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default())
            .unwrap_or_default();
        buf.clear();
        ScratchBuf(buf)
    }
}

impl Drop for ScratchBuf {
    fn drop(&mut self) {
        if self.0.capacity() <= 4096 {
            let buf = std::mem::take(&mut self.0);
            let _ = HEAP_SCRATCH.try_with(|c| {
                if let Ok(mut slot) = c.try_borrow_mut()
                    && slot.capacity() < buf.capacity()
                {
                    *slot = buf;
                }
            });
        }
    }
}

/// Write unsigned LEB128 varint into `out`.
#[inline]
pub(crate) fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

/// Encode a single plain scalar datum into `out` while updating `has_null` and physical `data`
/// size (matching `tuple::encode_row` v1 and `row_size::tuple_len` byte-for-byte).
#[inline]
pub(crate) fn encode_plain_datum_and_size(
    d: &Datum,
    ty: pgarbor_common::Oid,
    storage: Option<u8>,
    out: &mut Vec<u8>,
    has_null: &mut bool,
    data: &mut usize,
) -> bool {
    use pgarbor_types::oids;
    match d {
        Datum::Null => {
            out.push(0x00);
            *has_null = true;
            true
        }
        Datum::Bool(b) if ty == oids::BOOL => {
            out.push(if *b { 0x02 } else { 0x01 });
            *data += 1;
            true
        }
        Datum::Int2(v) if ty == oids::INT2 => {
            out.push(0x03);
            out.extend_from_slice(&v.to_le_bytes());
            *data = data.next_multiple_of(2) + 2;
            true
        }
        Datum::Int4(v) if ty == oids::INT4 => {
            out.push(0x04);
            out.extend_from_slice(&v.to_le_bytes());
            *data = data.next_multiple_of(4) + 4;
            true
        }
        Datum::Oid(v) if ty == oids::OID => {
            out.push(0x15);
            out.extend_from_slice(&v.to_le_bytes());
            *data = data.next_multiple_of(4) + 4;
            true
        }
        Datum::Int8(v) if ty == oids::INT8 => {
            out.push(0x05);
            out.extend_from_slice(&v.to_le_bytes());
            *data = data.next_multiple_of(8) + 8;
            true
        }
        Datum::Text(s)
            if matches!(ty, oids::TEXT | oids::VARCHAR | oids::BPCHAR)
                && s.len() <= 126
                && storage != Some(b'p') =>
        {
            out.push(0x09);
            put_varint(out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
            *data += 1 + s.len();
            true
        }
        _ => false,
    }
}

#[path = "rowstore_write.rs"]
mod write;
#[path = "rowstore_scan.rs"]
mod scan;
#[path = "rowstore_refill.rs"]
mod refill;

pub use self::scan::{
    check_not_moved, delete_relation_data, lock_row, lock_row_for_select, newest_version, wait_context,
    wait_context_at, HeapCursor, RowLock,
};
pub(crate) use self::scan::{lock_row_with_header, FastScanOpts};
pub use self::write::{
    delete_heap, get_row, get_row_for_query, insert_heap, insert_heap_batch, mark_locked, move_row, renumber_rows,
    rewrite_row, start_storage, store_version, write_row,
};
pub(crate) use self::write::{
    check_not_self_modified, delete_heap_fast, get_row_for_query_into, get_stored, insert_heap_allocated,
    version_at_open, write_row_locked, written_since_query_start, Placement, WriteRowOpts,
};

#[cfg(test)]
#[path = "rowstore_tests.rs"]
mod tests;
