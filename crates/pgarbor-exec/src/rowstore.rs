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
use std::collections::VecDeque;
use std::ops::Bound;

use crate::toast;
use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{LongValue, Oid, PgError, Result, RowHeader, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::tuple;
use pgarbor_types::Datum;

use crate::row_order::{self, MovedRows, StoredRow};
use crate::row_size::tuple_len;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::txn::{kv_scan_vec, LatestRead};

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
/// `RowHeader::split` for all other headers and corruption checks.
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
        0x00 | 0x01 | 0x02 => {}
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
        0x00 | 0x01 | 0x02 => 0u64,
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
    if let Some(flags) = needed {
        if flags.len() != ncols {
            return None;
        }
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
                0x00 | 0x01 | 0x02 => {}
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

const HEADER_RESERVE: usize = 48;

/// Single-pass encoder + physical size calculator for plain short scalar rows.
/// Appends tuple v1 bytes directly into `out` and returns `Some(size)` (matching `encode_row` v1
/// and `row_size::tuple_len` byte-for-byte, guaranteeing no TOAST and no composite stamps).
/// Returns `None` (leaving `out` truncated to its starting length) on any error condition or
/// non-plain datum so callers fall back cleanly to the general path.
fn encode_plain_row_to_buf(td: &TableDesc, row: &[Datum], out: &mut Vec<u8>) -> Option<u32> {
    use pgarbor_types::physical::{max_align, TUPLE_HEADER};
    let ncols = td.ncols();
    if row.len() != ncols {
        return None;
    }
    let start = out.len();
    out.push(0x01);
    put_varint(out, ncols as u64);
    let mut has_null = false;
    let mut data = 0usize;
    for (col, d) in td.cols.iter().zip(row.iter()) {
        if col.dropped && !matches!(d, Datum::Null) {
            out.truncate(start);
            return None;
        }
        if !encode_plain_datum_and_size(d, col.ty.oid, col.storage, out, &mut has_null, &mut data) {
            out.truncate(start);
            return None;
        }
        if data > 2032 {
            out.truncate(start);
            return None;
        }
    }
    if out.len() - start >= toast::MAYBE_LONG {
        out.truncate(start);
        return None;
    }
    let bitmap = if has_null { ncols.div_ceil(8) } else { 0 };
    let size = max_align(TUPLE_HEADER + bitmap) + data;
    if size > 2032 {
        out.truncate(start);
        return None;
    }
    Some(size as u32)
}

/// Write a pre-encoded plain tuple stored at `scratch.0[HEADER_RESERVE..tuple_end]` (no TOAST,
/// no stamps) by encoding the `RowHeader` directly in front of it with zero extra allocation or
/// tuple copy.
fn put_plain_heap(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    slot: u64,
    moved: bool,
    cid: u32,
    scratch: &mut Vec<u8>,
    tuple_end: usize,
) -> Result<()> {
    let header = RowHeader { moved, ..RowHeader::new(ex.txn().write_xid(), cid, slot) };
    header.encode_with(rowid, &[], scratch);
    let hdr_len = scratch.len() - tuple_end;
    if hdr_len <= HEADER_RESERVE {
        let start = HEADER_RESERVE - hdr_len;
        scratch.copy_within(tuple_end..tuple_end + hdr_len, start);
        ex.txn().put_fresh(&row_key(td.oid, rowid), &scratch[start..tuple_end])?;
    } else {
        let hdr = scratch[tuple_end..].to_vec();
        let mut value = Vec::with_capacity(hdr.len() + (tuple_end - HEADER_RESERVE));
        value.extend_from_slice(&hdr);
        value.extend_from_slice(&scratch[HEADER_RESERVE..tuple_end]);
        ex.txn().put_fresh(&row_key(td.oid, rowid), &value)?;
    }
    if moved {
        row_order::place(ex.cx, td.oid, rowid, &header)?;
    }
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Insert a NEW row: allocate a rowid, `put_fresh` the key. Returns the rowid. Does NOT touch
/// indexes, constraints or foreign keys (`dml_insert` orchestrates those).
pub fn insert_heap(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<u64> {
    // Encode first so that a malformed row burns no row id.
    let mut scratch = ScratchBuf::take();
    if scratch.0.len() < HEADER_RESERVE {
        scratch.0.resize(HEADER_RESERVE, 0);
    } else {
        scratch.0.truncate(HEADER_RESERVE);
    }
    if let Some(size) = encode_plain_row_to_buf(td, row, &mut scratch.0) {
        let tuple_end = scratch.0.len();
        let cid = ex.output_command()?;
        let new = ex.txn().alloc_rows(td.oid, &[size], td.fill_reserve)?;
        let &(rowid, slot, moved) = new.rows.first().ok_or_else(|| PgError::internal("no row id was allocated"))?;
        put_plain_heap(ex, td, rowid, slot, moved, cid, &mut scratch.0, tuple_end)?;
        return Ok(rowid);
    }
    drop(scratch);
    let tuple = encode_for_storage(ex, td, row)?;
    let values = toast::long_values(ex, td, row, tuple.len(), None, &[])?;
    let cid = ex.output_command()?;
    let size = tuple_len(ex, td, row)?;
    let new = ex.txn().alloc_rows(td.oid, &[size], td.fill_reserve)?;
    let &(rowid, slot, moved) = new.rows.first().ok_or_else(|| PgError::internal("no row id was allocated"))?;
    let header = RowHeader { moved, ..RowHeader::new(ex.txn().write_xid(), cid, slot) };
    ex.txn().put_fresh(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
    if moved {
        row_order::place(ex.cx, td.oid, rowid, &header)?;
    }
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(rowid)
}

/// Insert a NEW row using an already-allocated `(rowid, slot, moved)` tuple from `alloc_rows`.
pub(crate) fn insert_heap_allocated(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    rowid: u64,
    slot: u64,
    moved: bool,
) -> Result<()> {
    let mut scratch = ScratchBuf::take();
    if scratch.0.len() < HEADER_RESERVE {
        scratch.0.resize(HEADER_RESERVE, 0);
    } else {
        scratch.0.truncate(HEADER_RESERVE);
    }
    if encode_plain_row_to_buf(td, row, &mut scratch.0).is_some() {
        let tuple_end = scratch.0.len();
        let cid = ex.output_command()?;
        return put_plain_heap(ex, td, rowid, slot, moved, cid, &mut scratch.0, tuple_end);
    }
    drop(scratch);
    let tuple = encode_for_storage(ex, td, row)?;
    let values = toast::long_values(ex, td, row, tuple.len(), None, &[])?;
    let cid = ex.output_command()?;
    let header = RowHeader { moved, ..RowHeader::new(ex.txn().write_xid(), cid, slot) };
    ex.txn().put_fresh(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
    if moved {
        row_order::place(ex.cx, td.oid, rowid, &header)?;
    }
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Insert many rows with ONE `alloc_rowids(n)` call (COPY, INSERT..SELECT). Returns the rowids.
pub fn insert_heap_batch(ex: &mut Executor, td: &TableDesc, rows: &[Vec<Datum>]) -> Result<Vec<u64>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    // Encode everything first so that a malformed row burns no row ids.
    let mut values: Vec<Vec<u8>> = Vec::with_capacity(rows.len());
    for row in rows {
        values.push(encode_for_storage(ex, td, row)?);
    }
    let mut sizes = Vec::with_capacity(rows.len());
    for row in rows {
        sizes.push(tuple_len(ex, td, row)?);
    }
    let cid = ex.output_command()?;
    let new = ex.txn().alloc_rows(td.oid, &sizes, td.fill_reserve)?;
    let xmin = ex.txn().write_xid();
    if new.rows.len() != rows.len() {
        return Err(PgError::internal(format!(
            "row id allocation for table {} returned {} ids instead of {}",
            td.oid,
            new.rows.len(),
            rows.len()
        )));
    }
    let mut ids: Vec<u64> = Vec::with_capacity(rows.len());
    for (i, value) in values.iter().enumerate() {
        if i > 0 && i % 1024 == 0 {
            ex.check_interrupts()?;
        }
        let (rowid, slot, moved) = new.rows[i];
        let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
        let long = toast::long_values(ex, td, &rows[i], value.len(), None, &[])?;
        ex.txn().put_fresh(&row_key(td.oid, rowid), &stored(&header, rowid, &long, value))?;
        row_order::place(ex.cx, td.oid, rowid, &header)?;
        ids.push(rowid);
    }
    Ok(ids)
}

/// The header of the row's version in the transaction view, `None` for an absent row.
fn current_version(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<Option<RowHeader>> {
    if let Some(header) = ex.rt.versions.latest(relid, rowid) {
        return Ok(Some(header));
    }
    let value = ex.txn().get(&row_key(relid, rowid))?;
    value.map(|v| RowHeader::split(rowid, &v).map(|(header, _)| header)).transpose()
}

/// Read one row through the transaction view (own writes visible). `None` if absent.
pub fn get_row(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<Option<Vec<Datum>>> {
    let key = row_key(td.oid, rowid);
    match ex.txn().get(&key)? {
        Some(bytes) => Ok(Some(decode_row(td, &bytes, None)?)),
        None => Ok(None),
    }
}

/// The stored value of a row, through the statement's read view.
pub(crate) fn get_stored(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<Option<Vec<u8>>> {
    let key = row_key(relid, rowid);
    match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, &key),
        None => ex.cx.txn.get(&key),
    }
}

/// [`get_row`] for a query's scan, with the version's header: through the statement's read view.
pub fn get_row_for_query(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<Option<(RowHeader, Vec<Datum>)>> {
    let key = row_key(td.oid, rowid);
    let value = match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, &key)?,
        None => ex.cx.txn.get(&key)?,
    };
    let Some(value) = value else { return Ok(None) };
    let (header, tuple) = RowHeader::split(rowid, &value)?;
    Ok(Some((header, decode_tuple(td, Some(&header), tuple, None)?)))
}

/// [`get_row_for_query`] writing directly into `out`, reusing its `Vec<Datum>` capacity across rows.
pub(crate) fn get_row_for_query_into(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    out: &mut Vec<Datum>,
) -> Result<Option<RowHeader>> {
    let key = row_key(td.oid, rowid);
    let value = match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, &key)?,
        None => ex.cx.txn.get(&key)?,
    };
    let Some(value) = value else { return Ok(None) };
    let (header, tuple) = RowHeader::split(rowid, &value)?;
    decode_tuple_into(td, Some(&header), tuple, None, out)?;
    Ok(Some(header))
}

/// Whether a command nested in the running query (a trigger's or a volatile function's) wrote the row
/// after the query took its read view. Callers rule out the query's own writes first. A query without
/// a view has nothing that could nest a write (`build::nested_writes_possible`).
pub(crate) fn written_since_query_start(ex: &Executor, relid: Oid, rowid: u64) -> bool {
    ex.cx.stmt.view.as_ref().is_some_and(|view| view.written(&row_key(relid, rowid)))
}

/// The version of the row that the running query reads, when that can be older than the statement's
/// snapshot: a cursor's query keeps the snapshot of the moment it was opened.
pub(crate) fn version_at_open(ex: &Executor, relid: Oid, rowid: u64) -> Result<Option<RowHeader>> {
    let Some(view) = ex.cx.stmt.view.as_ref().filter(|v| v.is_pinned()) else { return Ok(None) };
    let value = ex.cx.txn.view_get(view, &row_key(relid, rowid))?;
    value.map(|v| RowHeader::split(rowid, &v).map(|(header, _)| header)).transpose()
}

/// Refuse to write a row a nested command wrote (PG `TM_SelfModified` with a later command id): the
/// change would be lost.
pub(crate) fn check_not_self_modified(ex: &Executor, relid: Oid, rowid: u64, change: &str) -> Result<()> {
    if written_since_query_start(ex, relid, rowid) {
        return Err(crate::error::tuple_already_modified(change));
    }
    Ok(())
}

/// Replace a row by a new version (UPDATE keeps the rowid, the version gets its own slot). Plain `put`
/// (takes the key lock if not yet held).
pub fn write_row(ex: &mut Executor, td: &TableDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    let anywhere = Placement { heap_only: false };
    write_row_locked(ex, td, rowid, row, LockMode::ForUpdate, anywhere, &[], None, false)
}

/// Where an UPDATE may put the new version.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Placement {
    /// No index needs an entry for it if it is on the page of the old one.
    pub heap_only: bool,
}

impl Placement {
    /// The slots on the page of `slot`.
    fn page(slot: u64) -> std::ops::Range<u64> {
        let start = slot.saturating_sub(1) / ROWS_PER_BLOCK * ROWS_PER_BLOCK + 1;
        start..start.saturating_add(ROWS_PER_BLOCK)
    }
}

/// Store a row using the mode selected by the current UPDATE: `ForNoKeyUpdate` if the key stays, which the
/// replaced version tells others. When the caller already locked `rowid` and read its header, pass
/// `known_header` to skip the redundant `current_version` lookup; pass `lock_held = true` only when
/// the caller already holds a lock on `row_key(td.oid, rowid)` at least as strong as `mode` and no
/// nested command can have modified the row since locking.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_row_locked(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    row: &[Datum],
    mode: LockMode,
    placement: Placement,
    computed: &[i16],
    known_header: Option<RowHeader>,
    lock_held: bool,
) -> Result<()> {
    let tuple = encode_for_storage(ex, td, row)?;
    let old = match known_header {
        Some(header) => Some(header),
        None => current_version(ex, td.oid, rowid)?,
    };
    let key = row_key(td.oid, rowid);
    let values = toast::long_values(ex, td, row, tuple.len(), Some(&key), computed)?;
    let cid = ex.output_command()?;
    let page = old.map(|old| Placement::page(old.slot));
    let size = tuple_len(ex, td, row)?;
    let slot = match page.clone() {
        Some(page) => ex.txn().alloc_slot_near(td.oid, page, size, td.fill_reserve)?,
        None => placed_slot(ex, td, size)?,
    };
    let xmin = ex.txn().write_xid();
    // The row id does not tell where the row is now.
    let mut header = RowHeader { moved: true, ..RowHeader::new(xmin, cid, slot) };
    let Some(old) = old else {
        ex.txn().put(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
        row_order::place(ex.cx, td.oid, rowid, &header)?;
        ex.rt.versions.wrote(td.oid, rowid, header);
        return Ok(());
    };
    let same_page = page.is_some_and(|page| page.contains(&slot));
    if placement.heap_only && same_page {
        header.root = old.root;
    }
    if let Some(stats) = ex.txn().stats() {
        let counter = stats.reads(td.oid);
        if !same_page {
            counter.newpage_updated.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else if placement.heap_only {
            counter.hot_updated.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // Both writes take the same lock: a plain `put` would raise a no-key-update lock.
    // When the caller already holds a lock at least as strong as `mode`, `put_fresh` skips the
    // redundant `lock_key` (and its fresh-head B+tree comparison on concurrent commits).
    let put = |ex: &mut Executor, value: &[u8]| {
        if lock_held {
            ex.txn().put_fresh(&key, value)
        } else {
            match mode {
                LockMode::ForNoKeyUpdate => ex.txn().put_no_key_update(&key, value),
                _ => ex.txn().put(&key, value),
            }
        }
    };
    put(ex, &stored(&header, rowid, &values, &tuple))?;
    // Now that this transaction holds the row, tell others that the old version ends.
    header.xmax = ex.txn().end_version(td.oid, &old, cid, mode);
    ex.txn().note_replaced(td.oid, rowid, &old);
    if header.xmax != 0 {
        put(ex, &stored(&header, rowid, &values, &tuple))?;
    }
    row_order::leave(ex.cx, td.oid, &old)?;
    row_order::place(ex.cx, td.oid, rowid, &header)?;
    ex.rt.versions.ended(td.oid, old);
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Store a row of a table that is written again as a whole (ALTER TABLE), after [`renumber_rows`] gave its
/// version `at` a place in the new storage: a new row of this transaction, like PG `ATRewriteTable`.
pub fn rewrite_row(ex: &mut Executor, td: &TableDesc, rowid: u64, at: &RowHeader, row: &[Datum]) -> Result<()> {
    let (xmin, cid) = (ex.txn().write_xid(), ex.output_command()?);
    let header = RowHeader { xmin, cid, xmax: 0, ..*at };
    let tuple = encode_for_storage(ex, td, row)?;
    // The new TOAST table gets the values anew.
    let values = toast::long_values(ex, td, row, tuple.len(), None, &[])?;
    ex.txn().put(&row_key(td.oid, rowid), &stored(&header, rowid, &values, &tuple))?;
    ex.rt.versions.wrote(td.oid, rowid, header);
    Ok(())
}

/// Rows of `relid` are going to be stored from an empty start ([`move_row`]).
pub fn start_storage(ex: &mut Executor, relid: Oid) -> Result<()> {
    row_order::forget(ex.cx, relid, false)?;
    ex.txn().new_storage(relid);
    ex.rt.versions.forget();
    Ok(())
}

/// Store a row of a table whose rows move to a new storage (CLUSTER), after [`start_storage`] and in
/// ascending order of `rowid`: the version stays as it was, except for its slot. An `xmax` left behind is
/// that of a finished transaction, which PG clears too. `values`: what the row remembers of its long values.
pub fn move_row(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    version: RowHeader,
    values: &[LongValue],
    row: &[Datum],
) -> Result<()> {
    let size = tuple_len(ex, td, row)?;
    let slot = placed_slot(ex, td, size)?;
    let tuple = encode_for_storage(ex, td, row)?;
    let version = RowHeader::new(version.xmin, version.cid, slot);
    let values = toast::moved_values(ex, td, row, tuple.len(), values.to_vec())?;
    ex.txn().put(&row_key(td.oid, rowid), &stored(&version, rowid, &values, &tuple))?;
    ex.rt.versions.wrote(td.oid, rowid, version);
    Ok(())
}

/// Move the rows of a table to a new storage in their physical order (PG `VACUUM FULL`): the versions stay
/// as they are, without the marks of finished transactions, and get the slots from 1. Row ids do not
/// change, so neither do the indexes, nor what a branch comparison sees. The caller holds ACCESS
/// EXCLUSIVE and reads the latest commit.
pub fn renumber_rows(ex: &mut Executor, relid: Oid, stored_as: Option<&TableDesc>) -> Result<()> {
    let (prefix, end) = (row_key(relid, 0), row_key(relid, u64::MAX));
    let mut order: Vec<(u64, u64)> = Vec::new();
    let mut last: Option<Vec<u8>> = None;
    loop {
        ex.check_interrupts()?;
        let lower = last.as_deref().map_or(Bound::Included(&prefix[..]), Bound::Excluded);
        let batch = kv_scan_vec(&*ex.cx.txn, lower, Bound::Included(&end[..]), SCAN_BATCH)?;
        let n = batch.len();
        for (key, value) in batch {
            let rowid = rowid_of_key(&key)?;
            order.push((RowHeader::split(rowid, &value)?.0.slot, rowid));
            last = Some(key);
        }
        if n < SCAN_BATCH {
            break;
        }
    }
    order.sort_unstable();
    start_storage(ex, relid)?;
    // The rows decide where they go by their size; `stored_as` describes them while ALTER TABLE converts them.
    let built = match stored_as {
        None if !order.is_empty() => Some(crate::tabledesc::build_table_desc(ex.se(), relid)?),
        _ => None,
    };
    let described = stored_as.or(built.as_ref());
    let in_place = row_order::in_place(order.iter().map(|(_, rowid)| *rowid));
    for (i, ((_, rowid), in_place)) in order.into_iter().zip(in_place).enumerate() {
        if i % 1024 == 0 {
            ex.check_interrupts()?;
        }
        let Some(td) = described else { break };
        let key = row_key(relid, rowid);
        let Some(value) = ex.txn().get(&key)? else { continue };
        let (old, tuple) = RowHeader::split(rowid, &value)?;
        let row = decode_tuple(td, Some(&old), tuple, None)?;
        let size = tuple_len(ex, td, &row)?;
        let slot = placed_slot(ex, td, size)?;
        let new = RowHeader { moved: !in_place, ..RowHeader::new(old.xmin, old.cid, slot) };
        let values = if tuple.len() < toast::MAYBE_LONG {
            Vec::new()
        } else {
            toast::moved_values(ex, td, &decode_tuple(td, Some(&old), tuple, None)?, tuple.len(), RowHeader::long_values(&value)?)?
        };
        if new != old || !values.is_empty() {
            ex.txn().put(&key, &stored(&new, rowid, &values, tuple))?;
        }
        row_order::place(ex.cx, relid, rowid, &new)?;
    }
    Ok(())
}

/// Store a row under a given version header: a change of how a value is stored that PG does not make
/// (it keeps an enum label's OID in the row), so the version must not change, nor its place.
pub fn store_version(ex: &mut Executor, td: &TableDesc, rowid: u64, version: &RowHeader, row: &[Datum]) -> Result<()> {
    let tuple = encode_for_storage(ex, td, row)?;
    let key = row_key(td.oid, rowid);
    let values = toast::long_values(ex, td, row, tuple.len(), Some(&key), &[])?;
    ex.txn().put(&key, &stored(version, rowid, &values, &tuple))?;
    ex.rt.versions.wrote(td.oid, rowid, *version);
    Ok(())
}

/// The slot of one more version with a tuple of `size` bytes, after all others.
fn placed_slot(ex: &mut Executor, td: &TableDesc, size: u32) -> Result<u64> {
    let slots = ex.txn().alloc_placed_slots(td.oid, &[size], td.fill_reserve)?;
    slots.first().copied().ok_or_else(|| PgError::internal("no slot was allocated"))
}

/// Delete a row's heap key. Returns whether it existed in the transaction view.
pub fn delete_heap(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<bool> {
    let old = current_version(ex, relid, rowid)?;
    let cid = ex.output_command()?;
    let key = row_key(relid, rowid);
    toast::lock_for_dropped(ex, relid, &key, 0)?;
    let existed = ex.txn().delete(&key)?;
    if let Some(old) = old {
        row_order::leave(ex.cx, relid, &old)?;
        ex.txn().end_version(relid, &old, cid, LockMode::ForUpdate);
        ex.rt.versions.ended(relid, old);
    }
    Ok(existed)
}

/// Fast heap delete when the caller already locked `rowid` (`ForUpdate`) and optionally captured
/// its `RowHeader` from `lock_row_with_header`. Skips redundant `current_version`, TOAST lookup
/// (when `!has_toast`), and existence-read/re-lock (when `known_header.is_some()`).
pub(crate) fn delete_heap_fast(
    ex: &mut Executor,
    relid: Oid,
    rowid: u64,
    known_header: Option<RowHeader>,
    has_toast: bool,
) -> Result<bool> {
    let key = row_key(relid, rowid);
    let cid = ex.output_command()?;
    let (old, existed) = match known_header {
        Some(header) => {
            if has_toast {
                toast::lock_for_dropped(ex, relid, &key, 0)?;
            }
            ex.txn().delete_fresh(&key)?;
            (Some(header), true)
        }
        None => {
            let old = current_version(ex, relid, rowid)?;
            if has_toast {
                toast::lock_for_dropped(ex, relid, &key, 0)?;
            }
            let existed = ex.txn().delete(&key)?;
            (old, existed)
        }
    };
    if let Some(old) = old {
        row_order::leave(ex.cx, relid, &old)?;
        ex.txn().end_version(relid, &old, cid, LockMode::ForUpdate);
        ex.rt.versions.ended(relid, old);
    }
    Ok(existed)
}

/// This transaction locked the row at the request of a statement (`SELECT ... FOR UPDATE`, a foreign
/// key check, ON CONFLICT): the version just locked by [`lock_row`] shows it.
pub fn mark_locked(ex: &mut Executor, relid: Oid, rowid: u64, mode: LockMode) -> Result<()> {
    if let Some(version) = current_version(ex, relid, rowid)? {
        ex.txn().lock_version(relid, &version, mode);
    }
    Ok(())
}

/// Result of [`lock_row`].
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum RowLock {
    /// The row no longer exists (deleted by a concurrent committed transaction, or by this one).
    Gone,
    /// The row is locked and unchanged since the statement snapshot; payload = its current image
    /// (own earlier modifications of this transaction included).
    Current(Vec<Datum>),
    /// READ COMMITTED only: a concurrent transaction committed a new version after the snapshot;
    /// payload = the latest committed image. Callers run EvalPlanQual (module `modify`).
    Changed(Vec<Datum>),
    /// `NoWait` / `SkipLocked` and the row is locked by someone else.
    NotAvailable,
}

/// Lock the row `[td.oid][rowid]` and classify it (`ExecTxn::lock_and_read_latest`), decoding the
/// returned bytes with [`decode_row`] (`needed = None`). Under REPEATABLE READ / SERIALIZABLE a
/// concurrent change surfaces as the 40001 error of `lock_and_read_latest`. For UPDATE and DELETE;
/// see [`lock_row_for_select`].
pub fn lock_row(ex: &mut Executor, td: &TableDesc, rowid: u64, mode: LockMode, policy: WaitPolicy) -> Result<RowLock> {
    Ok(lock_row_with_header(ex, td, rowid, mode, policy)?.0)
}

/// Like [`lock_row`], also returning the decoded [`RowHeader`] for `Current`/`Changed` rows so
/// callers (`DELETE`) avoid a redundant `current_version` lookup.
pub(crate) fn lock_row_with_header(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    mode: LockMode,
    policy: WaitPolicy,
) -> Result<(RowLock, Option<RowHeader>)> {
    let read = ex
        .txn()
        .lock_and_read_latest(&row_key(td.oid, rowid), mode, policy)
        .map_err(|e| moved_is_updated(ex, td.oid, rowid, e))?;
    classify_with_header(ex, td, rowid, read)
}

/// [`lock_row`] for a SELECT with a locking clause and the queries of foreign keys, which PG runs as such
/// (`nodeLockRows.c`): the 40001 error calls a concurrent deletion an update too. `ForKeyShare` ignores an
/// UPDATE that keeps the key: [`lock_row_key_share`].
pub fn lock_row_for_select(ex: &mut Executor, td: &TableDesc, rowid: u64, mode: LockMode, policy: WaitPolicy) -> Result<RowLock> {
    if mode == LockMode::ForKeyShare {
        return lock_row_key_share(ex, td, rowid, policy);
    }
    let read = ex.txn().lock_current(&row_key(td.oid, rowid), mode, policy)?;
    if matches!(read, LatestRead::Locked { changed: true, .. }) && !ex.txn().isolation().uses_statement_snapshot() {
        return Err(pgarbor_core::error::serialization_concurrent_update());
    }
    Ok(classify_with_header(ex, td, rowid, read)?.0)
}

fn classify_with_header(ex: &mut Executor, td: &TableDesc, rowid: u64, read: LatestRead) -> Result<(RowLock, Option<RowHeader>)> {
    match read {
        LatestRead::NotAvailable => Ok((RowLock::NotAvailable, None)),
        LatestRead::Locked { value: None, .. } => Ok((RowLock::Gone, None)),
        LatestRead::Locked { value: Some(bytes), changed } => {
            let (header, tuple) = RowHeader::split(rowid, &bytes)?;
            let row = decode_tuple(td, Some(&header), tuple, None)?;
            ex.rt.versions.locked(td.oid, rowid, header);
            if changed {
                Ok((RowLock::Changed(row), Some(header)))
            } else {
                Ok((RowLock::Current(row), Some(header)))
            }
        }
    }
}

/// PG follows the versions of a row it locks, except into another partition: 40001 for a
/// [`RowLock::Gone`] row that went there. Not for ON CONFLICT, which starts over.
pub fn check_not_moved(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<()> {
    if ex.txn().row_moved_away(relid, rowid) {
        return Err(PgError::new(
            SqlState::SERIALIZATION_FAILURE,
            "tuple to be locked was already moved to another partition due to concurrent update",
        ));
    }
    Ok(())
}

/// Under a transaction snapshot a row that went to another partition is one that was updated.
fn moved_is_updated(ex: &mut Executor, relid: Oid, rowid: u64, e: PgError) -> PgError {
    if e.sqlstate == SqlState::SERIALIZATION_FAILURE && ex.txn().row_moved_away(relid, rowid) {
        return pgarbor_core::error::serialization_concurrent_update();
    }
    e
}

/// PG `heap_lock_tuple` with `LockTupleKeyShare`. An UPDATE that keeps the key does not conflict with this
/// lock, running or committed: the statement goes on with the version it read, whose values are the old
/// ones, and a transaction snapshot raises no 40001. Only another key or a deletion counts as a change.
fn lock_row_key_share(ex: &mut Executor, td: &TableDesc, rowid: u64, policy: WaitPolicy) -> Result<RowLock> {
    let key = row_key(td.oid, rowid);
    let read = get_stored(ex, td.oid, rowid)?;
    let read = read.as_deref().map(|v| RowHeader::split(rowid, v)).transpose()?;
    let mut lock = ex.txn().lock_current(&key, LockMode::ForKeyShare, policy)?;
    if lock == LatestRead::NotAvailable
        && let Some((version, _)) = &read
        && conflict_is_with_later_version(ex, td.oid, &key, rowid, version)?
    {
        // PG `heap_lock_updated_tuple`: NOWAIT and SKIP LOCKED hold for the version read, not for the later
        // ones, which it always waits for.
        lock = ex.txn().lock_current(&key, LockMode::ForKeyShare, WaitPolicy::Block)?;
    }
    let (latest, mut changed) = match lock {
        LatestRead::NotAvailable => return Ok(RowLock::NotAvailable),
        LatestRead::Locked { value, changed } => (value, changed),
    };
    if let Some(bytes) = &latest {
        let (header, tuple) = RowHeader::split(rowid, bytes)?;
        ex.rt.versions.locked(td.oid, rowid, header);
        let row = decode_tuple(td, Some(&header), tuple, None)?;
        // A row this transaction changed itself has its own rules, and they are the callers'.
        let read = read.filter(|(version, _)| *version != header && !ex.cx.txn.is_own_xid(header.xmin));
        if let Some((version, tuple)) = read {
            let old = decode_tuple(td, Some(&version), tuple, None)?;
            // The version read, and those between it and the newest one.
            let key_kept = ex.cx.txn.version_replaced(td.oid, &version).is_none_or(|r| r.key_kept)
                && !ex.cx.txn.rekeyed_since_snapshot(td.oid, rowid);
            if key_kept && !td.key_changed(&old, &row) {
                return Ok(RowLock::Current(old));
            }
            changed = true;
        }
        if !changed {
            return Ok(RowLock::Current(row));
        }
        if ex.txn().isolation().uses_statement_snapshot() {
            return Ok(RowLock::Changed(row));
        }
    } else if !changed || ex.txn().isolation().uses_statement_snapshot() {
        return Ok(RowLock::Gone);
    }
    Err(pgarbor_core::error::serialization_concurrent_update())
}

/// Whether the version of the row that the statement read was replaced under the same key, so that a lock
/// FOR KEY SHARE has to wait for belongs to a later version of the row.
fn conflict_is_with_later_version(
    ex: &mut Executor,
    relid: Oid,
    key: &[u8],
    rowid: u64,
    read: &RowHeader,
) -> Result<bool> {
    let Some(replaced) = ex.txn().version_replaced(relid, read).filter(|r| r.key_kept) else { return Ok(false) };
    if replaced.running {
        return Ok(true);
    }
    // Whoever replaced it is done: with a commit there is a newer version, else this one is current.
    let latest = ex.txn().latest_scan_vec(Bound::Included(key), Bound::Included(key), 1)?;
    let latest = latest.first().map(|(_, v)| RowHeader::split(rowid, v)).transpose()?;
    Ok(latest.is_none_or(|(header, _)| header != *read))
}

/// The CONTEXT PG gives an error raised while waiting for another transaction's row lock
/// (`XactLockTableWaitErrorCb`): deadlock, lock timeout or cancellation. `action` is the operation
/// that was waiting (`updating`, `deleting`, `locking`, `inserting index`).
pub fn wait_context(ex: &mut Executor, e: PgError, td: &TableDesc, rowid: u64, action: &str) -> PgError {
    if !is_wait_error(&e) {
        return e;
    }
    let slot = newest_version(ex, td.oid, rowid).ok().flatten().map_or(rowid, |v| v.slot);
    wait_context_at(e, slot, &td.name, action)
}

/// [`wait_context`] for the version in `slot` and a relation, or index, called `name`.
pub fn wait_context_at(e: PgError, slot: u64, name: &str, action: &str) -> PgError {
    match pgarbor_types::tid::rowid_text(slot) {
        Ok(tid) if is_wait_error(&e) => e.with_context_line(format!("while {action} tuple {tid} in relation \"{name}\"")),
        _ => e,
    }
}

/// Whether `e` ended a wait for a lock.
fn is_wait_error(e: &PgError) -> bool {
    [SqlState::DEADLOCK_DETECTED, SqlState::LOCK_NOT_AVAILABLE, SqlState::QUERY_CANCELED].contains(&e.sqlstate)
}

/// The newest committed version of a row, or this transaction's own.
pub fn newest_version(ex: &mut Executor, relid: Oid, rowid: u64) -> Result<Option<RowHeader>> {
    let key = row_key(relid, rowid);
    let newest = ex.txn().latest_scan_vec(Bound::Included(&key), Bound::Included(&key), 1)?;
    newest.first().map(|(_, stored)| RowHeader::split(rowid, stored).map(|(version, _)| version)).transpose()
}

/// Delete EVERY key whose first four bytes equal `relid` (a table's heap rows or an index's
/// entries) and what `heap_space` recorded for it: DROP TABLE/INDEX data, TRUNCATE, REFRESH, aborted
/// index builds. PG gives the relation a new file or none at all, whatever the snapshot of the
/// statement shows, so rows committed since then go too: the caller's lock keeps out new ones. Scans in
/// `SCAN_BATCH` chunks and deletes through the transaction view. Returns the number of keys deleted.
pub fn delete_relation_data(ex: &mut Executor, relid: Oid) -> Result<u64> {
    let prior = ex.txn().begin_latest_read()?;
    let deleted = delete_keys_of(ex, relid);
    if let Some(prior) = prior {
        ex.txn().end_latest_read(prior);
    }
    deleted
}

fn delete_keys_of(ex: &mut Executor, relid: Oid) -> Result<u64> {
    ex.txn().new_storage(relid);
    ex.rt.versions.forget();
    let prefix = relid.to_be_bytes();
    let next = relid.checked_add(1).map(|r| r.to_be_bytes());
    let upper: Bound<&[u8]> = match &next {
        Some(b) => Bound::Excluded(&b[..]),
        None => Bound::Unbounded,
    };
    crate::heap_space::forget(ex.cx, relid, true)?;
    row_order::forget(ex.cx, relid, true)?;
    if let Some(next_bytes) = &next
        && ex.txn().can_bulk_write()
    {
        let deleted = ex.txn().count_prefix_range(&prefix, next_bytes)?;
        ex.txn().delete_range(&prefix, next_bytes)?;
        return Ok(deleted);
    }
    let mut last: Option<Vec<u8>> = None;
    let mut deleted: u64 = 0;
    loop {
        ex.check_interrupts()?;
        // Collect one chunk first: no KvIter is alive while the keys are deleted.
        let batch = {
            let lower: Bound<&[u8]> = match &last {
                Some(k) => Bound::Excluded(k.as_slice()),
                None => Bound::Included(&prefix[..]),
            };
            kv_scan_vec(&*ex.cx.txn, lower, upper, SCAN_BATCH)?
        };
        let n = batch.len();
        for (k, _) in batch {
            // Nobody else writes to the relation: the caller holds ACCESS EXCLUSIVE.
            ex.txn().delete_fresh(&k)?;
            deleted += 1;
            last = Some(k);
        }
        if n < SCAN_BATCH {
            break;
        }
    }
    Ok(deleted)
}

/// Maximum adaptive batch size for sequential raw scans after the initial `SCAN_BATCH`.
/// Kept modest so `raw_bytes` + `raw_ends` + `raw_rowids` remain L1/L2-hot while cutting B+tree
/// re-descents by 4x on large scans.
const MAX_SCAN_BATCH: usize = 1024;
/// Byte cap for `raw_bytes` per refill so wide rows stay cache-friendly.
const MAX_SCAN_BATCH_BYTES: usize = 32 * 1024;

/// Resumable sequential scan of one table (module docs). Rows come in their physical order.
// CONTRACT
#[derive(Debug)]
pub struct HeapCursor {
    relid: Oid,
    /// Last key returned (exclusive lower bound of the next refill); `None` = start of the table.
    last_key: Option<[u8; 12]>,
    /// Fetched but not yet returned (`StoredRow` path for callers needing raw bytes / `long_values`).
    buf: VecDeque<StoredRow>,
    /// Packed tuple bytes for the current `next_for_scan` batch (reused across refills).
    raw_bytes: Vec<u8>,
    /// Exclusive end offsets into `raw_bytes` (start of row `i` is `0` for `i == 0`, else `raw_ends[i - 1]`).
    raw_ends: Vec<u32>,
    /// Row ids for the current raw batch (parallel to `raw_ends` or length `raw_count`).
    raw_rowids: Vec<u64>,
    /// Row headers for the current raw batch (populated ONLY when `need_version == true`).
    raw_versions: Vec<RowHeader>,
    /// Single projected scalar column decoded directly from pinned leaf pages (zero `raw_bytes`
    /// copy and zero tuple re-parse).
    raw_scalars: Vec<(u8, u64)>,
    raw_scalar_col: Option<usize>,
    /// Row count in the current zero-copy batch when no tuple bytes are needed (e.g. `count(*)`).
    raw_count: usize,
    raw_pos: usize,
    /// Adaptive fetch limit for `refill_raw` (starts at `SCAN_BATCH`, ramps to `MAX_SCAN_BATCH`).
    batch_limit: usize,
    /// The last refill returned fewer than the requested batch size: no more data.
    exhausted: bool,
    /// [`HeapCursor::for_query`].
    query: bool,
    /// Last rowid of the scan ([`HeapCursor::seek`]); `None` = end of the table.
    last_rowid: Option<u64>,
    /// What is remembered of the long values of the row returned last.
    pub long_values: Vec<LongValue>,
    /// The rows that are not where their row id is, which `buf` then leaves out; `None` = order by row id.
    moved: Option<MovedRows>,
    /// True once `moved` has been checked and found permanently empty for this scan pass.
    no_moved: bool,
    /// The rows come from a scan shared with other participants of a parallel plan.
    share: Option<crate::node_gather::Share>,
}

impl HeapCursor {
    pub fn new(relid: Oid) -> HeapCursor {
        HeapCursor {
            relid,
            last_key: None,
            buf: VecDeque::new(),
            raw_bytes: Vec::new(),
            raw_ends: Vec::new(),
            raw_rowids: Vec::new(),
            raw_versions: Vec::new(),
            raw_scalars: Vec::new(),
            raw_scalar_col: None,
            raw_count: 0,
            raw_pos: 0,
            batch_limit: SCAN_BATCH,
            exhausted: false,
            query: false,
            last_rowid: None,
            moved: Some(MovedRows::default()),
            no_moved: false,
            long_values: Vec::new(),
            share: None,
        }
    }

    /// [`HeapCursor::new`] in the order of the row ids: for what is kept by row id, like block ranges.
    pub fn by_rowid(relid: Oid) -> HeapCursor {
        HeapCursor { moved: None, ..HeapCursor::new(relid) }
    }

    /// A query's scan: reads through the statement's read view (`StmtState::view`), unlike
    /// [`HeapCursor::new`], which always sees the latest writes.
    pub fn for_query(relid: Oid) -> HeapCursor {
        HeapCursor { query: true, ..HeapCursor::new(relid) }
    }

    /// Continue with the rows `lo..=hi` in the order of their row ids.
    pub fn seek(&mut self, lo: u64, hi: u64) {
        self.reset();
        self.last_key = lo.checked_sub(1).map(|before| row_key(self.relid, before));
        self.last_rowid = Some(hi);
        self.moved = None;
    }

    /// Rowid of the next row in the order of the row ids, without decoding or consuming it.
    pub fn first_rowid(&mut self, ex: &Executor) -> Result<Option<u64>> {
        if let Some(&rowid) = self.raw_rowids.get(self.raw_pos) {
            return Ok(Some(rowid));
        }
        if self.buf.is_empty() && !self.exhausted {
            self.refill(ex)?;
        }
        Ok(self.buf.front().map(|row| row.rowid))
    }

    /// Restart from the first row.
    pub fn reset(&mut self) {
        self.last_rowid = None;
        self.last_key = None;
        self.moved = self.moved.is_some().then(MovedRows::default);
        self.no_moved = false;
        self.buf.clear();
        self.raw_bytes.clear();
        self.raw_ends.clear();
        self.raw_rowids.clear();
        self.raw_versions.clear();
        self.raw_scalars.clear();
        self.raw_scalar_col = None;
        self.raw_count = 0;
        self.raw_pos = 0;
        self.batch_limit = SCAN_BATCH;
        self.exhausted = false;
    }

    /// True when the next call to [`Self::next_for_scan`] / [`Self::next_row_fast`] is guaranteed
    /// not to perform KV I/O.
    #[inline]
    pub(crate) fn buffered_without_io(&self) -> bool {
        (self.raw_pos < self.raw_count || !self.buf.is_empty())
            && (self.moved.is_none() || self.no_moved)
    }

    /// Ultra-fast check for the plain unshared sequential path (`raw_count > 0` implies
    /// `share.is_none() && (moved.is_none() || no_moved)`).
    #[inline]
    pub(crate) fn has_raw_buffered(&self) -> bool {
        self.raw_pos < self.raw_count
    }

    pub fn relid(&self) -> Oid {
        self.relid
    }

    /// Row id and version of the next row, without decoding it.
    pub(crate) fn next_place(&mut self, ex: &Executor) -> Result<Option<(u64, RowHeader)>> {
        Ok(self.next_stored(ex)?.map(|row| (row.rowid, row.version)))
    }

    /// Next `(rowid, completed row)`; `needed` as in [`decode_row`]. Calls
    /// `ex.check_interrupts()` once per refill.
    pub fn next(&mut self, ex: &mut Executor, td: &TableDesc, needed: Option<&[bool]>) -> Result<Option<(u64, Vec<Datum>)>> {
        Ok(self.next_version(ex, td, needed)?.map(|(rowid, _, row)| (rowid, row)))
    }

    /// [`HeapCursor::next`] with the header of the row's version.
    pub fn next_version(
        &mut self,
        ex: &mut Executor,
        td: &TableDesc,
        needed: Option<&[bool]>,
    ) -> Result<Option<(u64, RowHeader, Vec<Datum>)>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        let Some(row) = self.next_stored(ex)? else { return Ok(None) };
        self.long_values = row.long_values()?;
        let values = decode_tuple(td, Some(&row.version), row.tuple(), needed)?;
        Ok(Some((row.rowid, row.version, values)))
    }

    /// Rowid of a heap key (inline fast path for `refill_raw` without copying a `[u8; 12]`).
    #[inline]
    fn rowid_only(key: &[u8]) -> Result<u64> {
        let arr: &[u8; 12] = key
            .try_into()
            .map_err(|_| PgError::corruption(format!("invalid heap key of length {}", key.len())))?;
        Ok(u64::from_be_bytes([arr[4], arr[5], arr[6], arr[7], arr[8], arr[9], arr[10], arr[11]]))
    }

    /// Pop one decoded row from the current raw batch directly into `out` (reusing `Vec<Datum>`
    /// capacity and skipping `RowHeader` consumption when `need_version == false`).
    #[inline]
    fn take_raw_row_into(
        &mut self,
        td: &TableDesc,
        needed: Option<&[bool]>,
        need_version: bool,
        out: &mut Vec<Datum>,
    ) -> Result<(u64, Option<RowHeader>)> {
        let idx = self.raw_pos;
        self.raw_pos = idx + 1;
        let rowid = self.raw_rowids[idx];
        let version = if need_version { self.raw_versions.get(idx).copied() } else { None };
        let ncols = td.ncols();
        if let Some(col) = self.raw_scalar_col {
            let (tag, bits) = self.raw_scalars[idx];
            if out.len() != ncols {
                out.clear();
                out.resize(ncols, Datum::Null);
            } else {
                for (i, slot) in out.iter_mut().enumerate() {
                    if i != col && !matches!(slot, Datum::Null) {
                        *slot = Datum::Null;
                    }
                }
            }
            if let Some(slot) = out.get_mut(col) {
                *slot = datum_from_scalar(tag, bits);
            }
        } else if self.raw_ends.is_empty() {
            if out.len() != ncols {
                out.clear();
                out.resize(ncols, Datum::Null);
            } else {
                for slot in out.iter_mut() {
                    if !matches!(slot, Datum::Null) {
                        *slot = Datum::Null;
                    }
                }
            }
        } else {
            let start = if idx == 0 { 0 } else { self.raw_ends[idx - 1] as usize };
            let end = self.raw_ends[idx] as usize;
            let tuple = self.raw_bytes.get(start..end).unwrap_or_default();
            decode_tuple_into(td, version.as_ref(), tuple, needed, out)?;
        }
        Ok((rowid, version))
    }

    /// Ultra-fast single-row pop into `out` when `self.has_raw_buffered()` is already true and the
    /// caller does not need `RowHeader` fields.
    #[inline]
    pub(crate) fn next_buffered_fast_into(
        &mut self,
        td: &TableDesc,
        needed: Option<&[bool]>,
        need_version: bool,
        out: &mut Vec<Datum>,
    ) -> Result<u64> {
        let (rowid, _) = self.take_raw_row_into(td, needed, need_version, out)?;
        Ok(rowid)
    }

    /// Fast path for plain sequential scans that do not need `RowHeader` fields, writing directly
    /// into `out` to avoid per-row `Vec<Datum>` allocation.
    #[inline]
    pub(crate) fn next_row_fast_into(
        &mut self,
        ex: &mut Executor,
        td: &TableDesc,
        needed: Option<&[bool]>,
        need_version: bool,
        need_tuple: bool,
        single_col: Option<usize>,
        out: &mut Vec<Datum>,
    ) -> Result<Option<u64>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        if self.share.is_none() && (self.moved.is_none() || self.no_moved) {
            if self.raw_pos < self.raw_count {
                let (rowid, _) = self.take_raw_row_into(td, needed, need_version, out)?;
                return Ok(Some(rowid));
            }
            if !self.buf.is_empty() {
                let Some(row) = self.buf.pop_front() else { return Ok(None) };
                decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
                return Ok(Some(row.rowid));
            }
            while !self.exhausted {
                self.refill_raw(ex, td.ncols(), need_version, need_tuple, single_col)?;
                if self.raw_pos < self.raw_count {
                    let (rowid, _) = self.take_raw_row_into(td, needed, need_version, out)?;
                    return Ok(Some(rowid));
                }
            }
            return Ok(None);
        }
        // Check whether `moved` is empty before allocating `StoredRow` buffers on batch 1.
        if self.share.is_none() && self.buf.is_empty() && !self.exhausted {
            if let Some(moved) = &mut self.moved {
                if moved.peek(ex, self.relid, self.query)?.is_none() {
                    self.no_moved = true;
                    return self.next_row_fast_into(ex, td, needed, need_version, need_tuple, single_col, out);
                }
            }
        }
        let Some(row) = self.next_stored(ex)? else { return Ok(None) };
        decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
        Ok(Some(row.rowid))
    }

    /// Next `(rowid, version)` writing the decoded row into `out`, reusing its `Vec<Datum>`
    /// capacity across rows.
    #[inline]
    pub(crate) fn next_for_scan_into(
        &mut self,
        ex: &mut Executor,
        td: &TableDesc,
        needed: Option<&[bool]>,
        out: &mut Vec<Datum>,
    ) -> Result<Option<(u64, RowHeader)>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        if self.share.is_none() && (self.moved.is_none() || self.no_moved) {
            if self.raw_pos < self.raw_count && !self.raw_versions.is_empty() {
                let (rowid, version) = self.take_raw_row_into(td, needed, true, out)?;
                if let Some(version) = version {
                    return Ok(Some((rowid, version)));
                }
            }
            if !self.buf.is_empty() {
                let Some(row) = self.buf.pop_front() else { return Ok(None) };
                decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
                return Ok(Some((row.rowid, row.version)));
            }
            while !self.exhausted {
                self.refill_raw(ex, td.ncols(), true, true, None)?;
                if self.raw_pos < self.raw_count {
                    let (rowid, version) = self.take_raw_row_into(td, needed, true, out)?;
                    if let Some(version) = version {
                        return Ok(Some((rowid, version)));
                    }
                }
            }
            return Ok(None);
        }
        // Check whether `moved` is empty before allocating `StoredRow` buffers on batch 1.
        if self.share.is_none() && self.buf.is_empty() && !self.exhausted {
            if let Some(moved) = &mut self.moved {
                if moved.peek(ex, self.relid, self.query)?.is_none() {
                    self.no_moved = true;
                    return self.next_for_scan_into(ex, td, needed, out);
                }
            }
        }
        let Some(row) = self.next_stored(ex)? else { return Ok(None) };
        decode_tuple_into(td, Some(&row.version), row.tuple(), needed, out)?;
        Ok(Some((row.rowid, row.version)))
    }

    /// Fast path for ungrouped scalar aggregates over an unshared sequential scan with no moved
    /// rows: folds rows directly from borrowed B+tree leaf slices in large batches without
    /// populating `raw_rowids` / `raw_scalars` / `Vec<Datum>`. Returns `Ok(None)` when the cursor
    /// cannot enter the fast path (no rows consumed); otherwise returns
    /// `Ok(Some((consumed, last_rowid, finished)))`. If `f` returns `Ok(false)` or a tuple is not
    /// plain v1 fixed-width scalar, that row is left unconsumed and `finished` is `false`.
    pub(crate) fn fold_plain_scalar(
        &mut self,
        ex: &Executor,
        td: &TableDesc,
        col: Option<usize>,
        f: &mut dyn FnMut(u8, u64) -> Result<bool>,
    ) -> Result<Option<(u64, Option<u64>, bool)>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        if self.share.is_some()
            || self.raw_pos < self.raw_count
            || !self.buf.is_empty()
            || self.last_rowid.is_some()
        {
            return Ok(None);
        }
        if self.exhausted {
            return Ok(Some((0, None, true)));
        }
        if let Some(moved) = &mut self.moved {
            if !self.no_moved {
                if moved.peek(ex, self.relid, self.query)?.is_some() {
                    return Ok(None);
                }
                self.no_moved = true;
            }
        }
        const FAST_FOLD_BATCH: usize = 16_384;
        let prefix = self.relid.to_be_bytes();
        let next = self.relid.checked_add(1).map(|r| r.to_be_bytes());
        let upper: Bound<&[u8]> = match &next {
            Some(b) => Bound::Excluded(&b[..]),
            None => Bound::Unbounded,
        };
        let view = ex.cx.stmt.view.as_ref().filter(|_| self.query);
        let skip_moved = self.moved.is_some();
        let ncols = td.ncols();
        let mut total_consumed = 0u64;
        let mut last_rowid_seen: Option<u64> = None;
        let mut stopped = false;
        let mut callback_err: Option<PgError> = None;

        while !self.exhausted && !stopped {
            ex.check_interrupts()?;
            let lower: Bound<&[u8]> = match &self.last_key {
                Some(k) => Bound::Excluded(&k[..]),
                None => Bound::Included(&prefix[..]),
            };
            let mut batch_n = 0usize;
            let mut batch_last_rowid: Option<u64> = None;
            let mut batch_consumed = 0u64;
            match col {
                None => {
                    ex.cx.txn.visit_range_in_view(view, lower, upper, FAST_FOLD_BATCH, &mut |k, v| {
                        let rowid = Self::rowid_only(k)?;
                        let (moved, _tuple) = split_tuple_fast(rowid, v)?;
                        if !skip_moved || !moved {
                            match f(0x00, 0) {
                                Ok(true) => batch_consumed += 1,
                                Ok(false) => {
                                    stopped = true;
                                    return Ok(false);
                                }
                                Err(e) => {
                                    callback_err = Some(e);
                                    return Ok(false);
                                }
                            }
                        }
                        batch_last_rowid = Some(rowid);
                        batch_n += 1;
                        Ok(true)
                    })?;
                }
                Some(c) => {
                    ex.cx.txn.visit_range_in_view(view, lower, upper, FAST_FOLD_BATCH, &mut |k, v| {
                        let rowid = Self::rowid_only(k)?;
                        let (moved, tuple) = split_tuple_fast(rowid, v)?;
                        if !skip_moved || !moved {
                            let Some((tag, bits)) = decode_v1_single_scalar(tuple, ncols, c) else {
                                stopped = true;
                                return Ok(false);
                            };
                            match f(tag, bits) {
                                Ok(true) => batch_consumed += 1,
                                Ok(false) => {
                                    stopped = true;
                                    return Ok(false);
                                }
                                Err(e) => {
                                    callback_err = Some(e);
                                    return Ok(false);
                                }
                            }
                        }
                        batch_last_rowid = Some(rowid);
                        batch_n += 1;
                        Ok(true)
                    })?;
                }
            }
            if let Some(rowid) = batch_last_rowid {
                self.last_key = Some(row_key(self.relid, rowid));
                last_rowid_seen = Some(rowid);
            }
            total_consumed += batch_consumed;
            if let Some(e) = callback_err {
                return Err(e);
            }
            if !stopped && batch_n < FAST_FOLD_BATCH {
                self.exhausted = true;
            }
        }
        Ok(Some((total_consumed, last_rowid_seen, self.exhausted)))
    }

    /// Move the next `n` rows of this cursor, which other scans share, into the buffer of `to`. False at the end.
    pub(crate) fn hand_over(&mut self, ex: &Executor, to: &mut HeapCursor, n: usize) -> Result<bool> {
        for _ in 0..n {
            match self.next_stored(ex)? {
                Some(row) => to.buf.push_back(row),
                None => break,
            }
        }
        Ok(!to.buf.is_empty())
    }

    /// Read a part of a scan that several participants share.
    pub(crate) fn share(&mut self, share: crate::node_gather::Share) {
        self.share = Some(share);
        self.moved = None;
    }

    fn next_stored(&mut self, ex: &Executor) -> Result<Option<StoredRow>> {
        if let Some(share) = &self.share {
            if self.buf.is_empty() && !self.exhausted {
                let share = share.clone();
                self.exhausted = !share.take(ex, self)?;
            }
            return Ok(self.buf.pop_front());
        }
        if self.moved.is_none() || self.no_moved {
            while self.buf.is_empty() && !self.exhausted {
                self.refill(ex)?;
            }
            return Ok(self.buf.pop_front());
        }
        let (relid, query) = (self.relid, self.query);
        loop {
            let Some(moved) = &mut self.moved else { return Ok(None) };
            let next = moved.peek(ex, relid, query)?.map(|row| row.version.slot);
            if next.is_none() {
                self.no_moved = true;
            }
            match (self.buf.front().map(|row| row.version.slot), next) {
                (Some(in_place), Some(slot)) if slot <= in_place => return Ok(moved.pop()),
                (Some(in_place), _) => {
                    moved.passed(in_place);
                    return Ok(self.buf.pop_front());
                }
                // Read on only if a row in place may come first.
                (None, Some(slot)) if self.exhausted || moved.none_in_place_below(ex, relid, query, slot)? => {
                    return Ok(moved.pop());
                }
                (None, None) if self.exhausted => return Ok(None),
                (None, _) => self.refill(ex)?,
            }
        }
    }

    /// Fetch the next batch of tuple bytes into a compact reusable SoA buffer (`raw_bytes` +
    /// `raw_ends` + `raw_rowids`, `raw_scalars` for single-scalar projections, and `raw_versions`
    /// only when `need_version == true`) with zero per-row `Vec<u8>` key/value heap allocations.
    fn refill_raw(
        &mut self,
        ex: &Executor,
        ncols: usize,
        need_version: bool,
        need_tuple: bool,
        single_col: Option<usize>,
    ) -> Result<()> {
        ex.check_interrupts()?;
        let prefix = self.relid.to_be_bytes();
        let next = self.relid.checked_add(1).map(|r| r.to_be_bytes());
        let last = self.last_rowid.map(|rowid| row_key(self.relid, rowid));
        let upper: Bound<&[u8]> = match (&last, &next) {
            (Some(k), _) => Bound::Included(&k[..]),
            (None, Some(b)) => Bound::Excluded(&b[..]),
            (None, None) => Bound::Unbounded,
        };
        let lower: Bound<&[u8]> = match &self.last_key {
            Some(k) => Bound::Excluded(&k[..]),
            None => Bound::Included(&prefix[..]),
        };
        let view = ex.cx.stmt.view.as_ref().filter(|_| self.query);
        let skip_moved = self.moved.is_some();
        self.raw_bytes.clear();
        self.raw_ends.clear();
        self.raw_rowids.clear();
        self.raw_versions.clear();
        self.raw_scalars.clear();
        self.raw_scalar_col = None;
        self.raw_count = 0;
        self.raw_pos = 0;

        if !need_version
            && let Some(col) = single_col
        {
            let limit = self.batch_limit.max(2048);
            let mut last_rowid_seen: Option<u64> = None;
            let mut n = 0usize;
            let mut fallback = false;
            let raw_rowids = &mut self.raw_rowids;
            let raw_scalars = &mut self.raw_scalars;
            ex.cx.txn.visit_range_in_view(view, lower, upper, limit, &mut |k, v| {
                let rowid = Self::rowid_only(k)?;
                let (moved, tuple) = split_tuple_fast(rowid, v)?;
                if !skip_moved || !moved {
                    let Some(sc) = decode_v1_single_scalar(tuple, ncols, col) else {
                        fallback = true;
                        return Ok(false);
                    };
                    raw_rowids.push(rowid);
                    raw_scalars.push(sc);
                }
                last_rowid_seen = Some(rowid);
                n += 1;
                Ok(true)
            })?;
            if !fallback || !self.raw_scalars.is_empty() {
                self.raw_scalar_col = Some(col);
                self.raw_count = self.raw_rowids.len();
                if let Some(rowid) = last_rowid_seen {
                    self.last_key = Some(row_key(self.relid, rowid));
                }
                if !fallback && n < limit {
                    self.exhausted = true;
                } else {
                    self.batch_limit = (self.batch_limit * 2).min(MAX_SCAN_BATCH);
                }
                return Ok(());
            }
            self.raw_rowids.clear();
            self.raw_scalars.clear();
        }

        let limit = if need_tuple { self.batch_limit } else { self.batch_limit.max(4096) };
        let mut last_rowid_seen: Option<u64> = None;
        let mut n = 0usize;
        let raw_bytes = &mut self.raw_bytes;
        let raw_ends = &mut self.raw_ends;
        let raw_rowids = &mut self.raw_rowids;
        let raw_versions = &mut self.raw_versions;
        let mut byte_capped = false;
        ex.cx.txn.visit_range_in_view(view, lower, upper, limit, &mut |k, v| {
            let rowid = Self::rowid_only(k)?;
            if need_version {
                let (version, tuple) = RowHeader::split(rowid, v)?;
                if !skip_moved || !version.moved {
                    raw_rowids.push(rowid);
                    raw_versions.push(version);
                    if need_tuple {
                        raw_bytes.extend_from_slice(tuple);
                        let end = u32::try_from(raw_bytes.len())
                            .map_err(|_| PgError::internal("scan batch buffer overflow"))?;
                        raw_ends.push(end);
                        if raw_bytes.len() >= MAX_SCAN_BATCH_BYTES {
                            last_rowid_seen = Some(rowid);
                            n += 1;
                            byte_capped = true;
                            return Ok(false);
                        }
                    }
                }
            } else {
                let (moved, tuple) = split_tuple_fast(rowid, v)?;
                if !skip_moved || !moved {
                    raw_rowids.push(rowid);
                    if need_tuple {
                        raw_bytes.extend_from_slice(tuple);
                        let end = u32::try_from(raw_bytes.len())
                            .map_err(|_| PgError::internal("scan batch buffer overflow"))?;
                        raw_ends.push(end);
                        if raw_bytes.len() >= MAX_SCAN_BATCH_BYTES {
                            last_rowid_seen = Some(rowid);
                            n += 1;
                            byte_capped = true;
                            return Ok(false);
                        }
                    }
                }
            }
            last_rowid_seen = Some(rowid);
            n += 1;
            Ok(true)
        })?;
        self.raw_count = self.raw_rowids.len();
        if let Some(rowid) = last_rowid_seen {
            self.last_key = Some(row_key(self.relid, rowid));
        }
        if n < limit && !byte_capped {
            self.exhausted = true;
        } else {
            self.batch_limit = (self.batch_limit * 2).min(MAX_SCAN_BATCH);
        }
        Ok(())
    }

    /// Fetch the next batch into `buf`.
    fn refill(&mut self, ex: &Executor) -> Result<()> {
        ex.check_interrupts()?;
        let prefix = self.relid.to_be_bytes();
        let next = self.relid.checked_add(1).map(|r| r.to_be_bytes());
        let last = self.last_rowid.map(|rowid| row_key(self.relid, rowid));
        let upper: Bound<&[u8]> = match (&last, &next) {
            (Some(k), _) => Bound::Included(&k[..]),
            (None, Some(b)) => Bound::Excluded(&b[..]),
            (None, None) => Bound::Unbounded,
        };
        let lower: Bound<&[u8]> = match &self.last_key {
            Some(k) => Bound::Excluded(&k[..]),
            None => Bound::Included(&prefix[..]),
        };
        let view = ex.cx.stmt.view.as_ref().filter(|_| self.query);
        let skip_moved = self.moved.is_some();
        let mut last_key = self.last_key;
        let mut n = 0usize;
        let buf = &mut self.buf;
        ex.cx.txn.visit_range_in_view(view, lower, upper, SCAN_BATCH, &mut |k, v| {
            let (rowid, arr) = rowid_of_key_arr(k)?;
            let (version, _) = RowHeader::split(rowid, v)?;
            if !skip_moved || !version.moved {
                buf.push_back(StoredRow::new(rowid, v.to_vec())?);
            }
            last_key = Some(arr);
            n += 1;
            Ok(true)
        })?;
        self.last_key = last_key;
        if n < SCAN_BATCH {
            self.exhausted = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::{KvRead, KvWrite};
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use crate::tabledesc::ColDesc;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;
    use std::cell::Cell;

    const RELID: Oid = 16400;

    fn col(attnum: i16, name: &str, dropped: bool, missing: Option<Datum>) -> ColDesc {
        ColDesc {
            attnum,
            name: name.to_string(),
            ty: TypeId::of(23),
            not_null: false,
            dropped,
            generated: None,
            identity: None,
            missing,
            storage: None,
            compression: None,
            collation: 0,
        }
    }

    fn table(cols: Vec<ColDesc>) -> TableDesc {
        TableDesc {
            oid: RELID,
            schema: "public".to_string(),
            name: "t".to_string(),
            kind: RelKind::Table,
            cols,
            indexes: Vec::new(),
            unfinished: Vec::new(),
            checks: Vec::new(),
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
            renamed_labels: None,
            toast_target: None,
            fill_reserve: 0,
            fks_out: Vec::new(),
            fks_in: Vec::new(),
        }
    }

    /// Three live int4 columns.
    fn simple_table() -> TableDesc {
        table(vec![col(1, "a", false, None), col(2, "b", false, None), col(3, "c", false, None)])
    }

    /// Run `f` with an executor over `txn` (catalog env from the bootstrapped in-memory store).
    fn with_ex<T>(txn: &mut MemTxn, f: impl FnOnce(&mut Executor<'_, '_, '_>) -> T) -> T {
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn row3(i: i32) -> Vec<Datum> {
        vec![Datum::Int4(i), Datum::text(format!("v{i}")), Datum::Null]
    }

    #[test]
    fn encode_decode_roundtrip() {
        let td = simple_table();
        let row = row3(7);
        let bytes = encode_row(&td, &row).unwrap();
        assert_eq!(decode_row(&td, &bytes, None).unwrap(), row);
        assert_eq!(decode_row(&td, &bytes, Some(&[true, true, true])).unwrap(), row);
        assert_eq!(decode_row(&td, &bytes, Some(&[false, true, false])).unwrap(), vec![Datum::Null, Datum::text("v7"), Datum::Null]);
    }

    #[test]
    fn encode_rejects_wrong_width_and_dropped_values() {
        let td = simple_table();
        assert!(encode_row(&td, &[Datum::Int4(1)]).is_err());
        let td2 = table(vec![col(1, "a", false, None), col(2, "b", true, None)]);
        assert!(encode_row(&td2, &[Datum::Int4(1), Datum::Int4(5)]).is_err());
        assert!(encode_row(&td2, &[Datum::Int4(1), Datum::Null]).is_ok());
    }

    #[test]
    fn short_row_is_completed_with_missing_value() {
        let td = table(vec![
            col(1, "a", false, None),
            col(2, "b", true, None),
            col(3, "c", false, Some(Datum::Int4(9))),
        ]);
        // Written before `c` existed: one stored value, and the dropped slot 2 is not present.
        let stored = tuple::encode_row(&[Datum::Int4(1)]).unwrap();
        let expect = vec![Datum::Int4(1), Datum::Null, Datum::Int4(9)];
        assert_eq!(decode_row(&td, &stored, None).unwrap(), expect);
        assert_eq!(decode_row(&td, &stored, Some(&[true, true, true])).unwrap(), expect);
        assert_eq!(decode_row(&td, &stored, Some(&[true, false, true])).unwrap(), vec![Datum::Int4(1), Datum::Null, Datum::Int4(9)]);
        assert_eq!(decode_row(&td, &stored, Some(&[false, false, false])).unwrap(), vec![Datum::Null, Datum::Null, Datum::Null]);
        // A stored NULL is not replaced by the missing value.
        let stored_null = tuple::encode_row(&[Datum::Int4(1), Datum::Null, Datum::Null]).unwrap();
        assert_eq!(decode_row(&td, &stored_null, None).unwrap(), vec![Datum::Int4(1), Datum::Null, Datum::Null]);
    }

    #[test]
    fn insert_get_and_write_rows() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        with_ex(&mut txn, |ex| {
            assert_eq!(insert_heap(ex, &td, &row3(1)).unwrap(), 1);
            assert_eq!(insert_heap(ex, &td, &row3(2)).unwrap(), 2);
            assert_eq!(insert_heap(ex, &td, &row3(3)).unwrap(), 3);
            assert_eq!(get_row(ex, &td, 2).unwrap(), Some(row3(2)));
            assert_eq!(get_row(ex, &td, 99).unwrap(), None);
            write_row(ex, &td, 2, &row3(20)).unwrap();
            assert_eq!(get_row(ex, &td, 2).unwrap(), Some(row3(20)));
        });
    }

    #[test]
    fn cursor_scans_in_rowid_order_across_batches() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        let rows: Vec<Vec<Datum>> = (0..600).map(row3).collect();
        let out = with_ex(&mut txn, |ex| {
            let ids = insert_heap_batch(ex, &td, &rows).unwrap();
            assert_eq!(ids, (1..=600u64).collect::<Vec<u64>>());
            let mut cur = HeapCursor::new(RELID);
            let mut out: Vec<(u64, Vec<Datum>)> = Vec::new();
            while let Some(item) = cur.next(ex, &td, None).unwrap() {
                out.push(item);
            }
            // Exhausted cursors keep returning None.
            assert!(cur.next(ex, &td, None).unwrap().is_none());
            out
        });
        assert_eq!(out.len(), 600);
        for (i, (rowid, row)) in out.iter().enumerate() {
            assert_eq!(*rowid, i as u64 + 1);
            assert_eq!(row, &row3(i as i32));
        }
    }

    /// Row ids in the order of a scan.
    fn scan(ex: &mut Executor, td: &TableDesc) -> Vec<u64> {
        let mut cur = HeapCursor::new(td.oid);
        std::iter::from_fn(|| cur.next(ex, td, None).unwrap()).map(|(rowid, _)| rowid).collect()
    }

    #[test]
    fn updated_rows_are_scanned_after_the_others() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        with_ex(&mut txn, |ex| {
            insert_heap_batch(ex, &td, &(1..=4).map(row3).collect::<Vec<_>>()).unwrap();
            write_row(ex, &td, 2, &row3(20)).unwrap();
            assert_eq!(scan(ex, &td), [1, 3, 4, 2]);
            write_row(ex, &td, 1, &row3(10)).unwrap();
            assert_eq!(insert_heap(ex, &td, &row3(5)).unwrap(), 5);
            assert_eq!(scan(ex, &td), [3, 4, 2, 1, 5]);
            // The place a row left does not count.
            write_row(ex, &td, 2, &row3(21)).unwrap();
            assert_eq!(scan(ex, &td), [3, 4, 1, 5, 2]);
            delete_heap(ex, RELID, 1).unwrap();
            assert_eq!(scan(ex, &td), [3, 4, 5, 2]);
            let mut cur = HeapCursor::by_rowid(RELID);
            assert_eq!(cur.next(ex, &td, None).unwrap(), Some((2, row3(21))));
            // A new storage keeps the order, and rows written later still come last.
            renumber_rows(ex, RELID, Some(&td)).unwrap();
            assert_eq!(scan(ex, &td), [3, 4, 5, 2]);
            assert_eq!(insert_heap(ex, &td, &row3(6)).unwrap(), 6);
            write_row(ex, &td, 4, &row3(40)).unwrap();
            assert_eq!(scan(ex, &td), [3, 5, 2, 6, 4]);
            delete_relation_data(ex, RELID).unwrap();
            assert_eq!(scan(ex, &td), [0u64; 0]);
            assert_eq!(insert_heap(ex, &td, &row3(7)).unwrap(), 7);
            assert_eq!(scan(ex, &td), [7]);
        });
    }

    #[test]
    fn many_updated_rows_keep_the_order_of_their_updates() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        with_ex(&mut txn, |ex| {
            insert_heap_batch(ex, &td, &(1..=1500).map(row3).collect::<Vec<_>>()).unwrap();
            let (odd, even): (Vec<u64>, Vec<u64>) = (1..=1500).partition(|r| r % 2 == 1);
            for rowid in even.iter().chain(odd.iter().rev()) {
                write_row(ex, &td, *rowid, &row3(0)).unwrap();
            }
            assert_eq!(scan(ex, &td), even.iter().chain(odd.iter().rev()).copied().collect::<Vec<_>>());
        });
    }

    #[test]
    fn cursor_reset_restarts_scan() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        with_ex(&mut txn, |ex| {
            insert_heap(ex, &td, &row3(1)).unwrap();
            insert_heap(ex, &td, &row3(2)).unwrap();
            let mut cur = HeapCursor::new(RELID);
            assert_eq!(cur.next(ex, &td, None).unwrap().map(|r| r.0), Some(1));
            cur.reset();
            assert_eq!(cur.next(ex, &td, None).unwrap().map(|r| r.0), Some(1));
            assert_eq!(cur.next(ex, &td, None).unwrap().map(|r| r.0), Some(2));
            assert!(cur.next(ex, &td, None).unwrap().is_none());
        });
    }

    #[test]
    fn delete_relation_data_removes_only_that_prefix() {
        let mut txn = MemTxn::new();
        let val = tuple::encode_row(&[Datum::Int4(1)]).unwrap();
        for r in 1..=600u64 {
            txn.put(&row_key(RELID, r), &val).unwrap();
        }
        txn.put(&row_key(RELID - 1, 1), &val).unwrap();
        txn.put(&row_key(RELID + 1, 1), &val).unwrap();
        let deleted = with_ex(&mut txn, |ex| delete_relation_data(ex, RELID).unwrap());
        assert_eq!(deleted, 600);
        assert_eq!(txn.scan_prefix(&RELID.to_be_bytes()).unwrap().count(), 0);
        assert!(txn.get(&row_key(RELID - 1, 1)).unwrap().is_some());
        assert!(txn.get(&row_key(RELID + 1, 1)).unwrap().is_some());
    }

    #[test]
    fn lock_row_reports_current_then_gone() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        with_ex(&mut txn, |ex| {
            let id = insert_heap(ex, &td, &row3(5)).unwrap();
            let before = lock_row(ex, &td, id, LockMode::ForUpdate, WaitPolicy::Block).unwrap();
            assert_eq!(before, RowLock::Current(row3(5)));
            assert!(delete_heap(ex, RELID, id).unwrap());
            assert!(!delete_heap(ex, RELID, id).unwrap());
            assert_eq!(lock_row(ex, &td, id, LockMode::ForUpdate, WaitPolicy::Block).unwrap(), RowLock::Gone);
        });
    }

    #[test]
    fn heap_cursor_rejects_foreign_descriptor() {
        let mut txn = MemTxn::new();
        let td = simple_table();
        let mut other = table(vec![col(1, "a", false, None)]);
        other.oid = RELID + 1;
        with_ex(&mut txn, |ex| {
            let mut cur = HeapCursor::new(RELID);
            assert!(cur.next(ex, &other, None).is_err());
            assert!(cur.next(ex, &td, None).unwrap().is_none());
        });
    }

    #[test]
    fn plain_buf_encoder_matches_encode_row_and_tuple_len() {
        use pgarbor_types::oids;
        let mut c_bool = col(1, "b", false, None);
        c_bool.ty = TypeId::of(oids::BOOL);
        let mut c_i2 = col(2, "s", false, None);
        c_i2.ty = TypeId::of(oids::INT2);
        let c_i4 = col(3, "i", false, None);
        let mut c_oid = col(4, "o", false, None);
        c_oid.ty = TypeId::of(oids::OID);
        let mut c_i8 = col(5, "l", false, None);
        c_i8.ty = TypeId::of(oids::INT8);
        let mut c_txt = col(6, "t", false, None);
        c_txt.ty = TypeId::of(oids::TEXT);
        let c_drop = col(7, "gone", true, None);
        let td = table(vec![c_bool, c_i2, c_i4, c_oid, c_i8, c_txt, c_drop]);
        let row = vec![
            Datum::Bool(true),
            Datum::Int2(-12),
            Datum::Int4(42),
            Datum::Oid(99),
            Datum::Int8(1234567890123),
            Datum::text("payload-00000001"),
            Datum::Null,
        ];
        let mut txn = MemTxn::new();
        with_ex(&mut txn, |ex| {
            let mut buf = Vec::new();
            let size = encode_plain_row_to_buf(&td, &row, &mut buf).expect("plain row");
            assert_eq!(buf.as_slice(), encode_row(&td, &row).unwrap().as_slice());
            assert_eq!(size, tuple_len(ex, &td, &row).unwrap());

            // Wrong width, non-null dropped slot, and long text must fall back cleanly.
            buf.clear();
            assert!(encode_plain_row_to_buf(&td, &row[..3], &mut buf).is_none());
            assert!(buf.is_empty());
            let mut bad_drop = row.clone();
            bad_drop[6] = Datum::Int4(1);
            assert!(encode_plain_row_to_buf(&td, &bad_drop, &mut buf).is_none());
            assert!(buf.is_empty());
            let mut long_txt = row.clone();
            long_txt[5] = Datum::Text("x".repeat(127));
            assert!(encode_plain_row_to_buf(&td, &long_txt, &mut buf).is_none());
            assert!(buf.is_empty());
        });
    }
}
