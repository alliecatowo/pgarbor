//! Row (tuple) storage encoding, versioned (ARCHITECTURE §8). Lease TYP-51 (sonnet).
//!
//! Table rows are stored as `[relid][rowid u64 BE]` → `encode_row(values)`. The encoding is
//! SELF-DESCRIBING (each value carries a tag), so decoding needs no catalog: dropped columns, binary-
//! compatible type changes and ADD COLUMN all keep working. Rows containing bit strings or ranges use v2.
//!
//! Layout v1 (little-endian for fixed-width fields; `varint` = unsigned LEB128 u64, minimal length):
//! ```text
//! row    := 0x01 (format version) varint(ncols) value*ncols
//! value  := tag payload
//! tag 0x00 Null           (no payload)
//!     0x01 Bool false     0x02 Bool true
//!     0x03 Int2  i16 LE   0x04 Int4 i32 LE   0x05 Int8 i64 LE
//!     0x06 Float4 u32 LE (to_bits)          0x07 Float8 u64 LE (to_bits)  -- NaN bits preserved
//!     0x08 Numeric numeric_payload
//!     0x09 Text  varint(len) utf8-bytes
//!     0x0A Bytea varint(len) bytes
//!     0x0B Uuid  16 bytes
//!     0x0C Date  i32 LE   0x0D Time i64 LE   0x0E TimeTz i64 LE (µs) + i32 LE (zone)
//!     0x0F Timestamp i64 LE   0x10 TimestampTz i64 LE
//!     0x11 Interval i32 LE months, i32 LE days, i64 LE micros
//!     0x12 Json  varint(len) utf8-bytes
//!     0x13 Jsonb jsonb_payload
//!     0x14 Array varint(elem oid) u8(ndims) [i32 LE len, i32 LE lbound]*ndims varint(nitems) value*nitems
//!     0x15 Oid   u32 LE
//!     0x16 Char  u8
//!     0x17 Record varint(nfields) value*nfields
//! numeric_payload := u8 kind (0 finite, 1 NaN, 2 +Inf, 3 -Inf)
//!                    [finite: varint(scale) varint(len) bytes]   -- bytes = BigInt::to_signed_bytes_be of the
//!                                                                   unscaled integer (value = int × 10^-scale)
//! jsonb_payload   := u8 jkind: 0 null | 1 false | 2 true | 3 number numeric_payload | 4 string varint(len) utf8
//!                    | 5 array varint(n) jsonb_payload*n | 6 object varint(n) (varint(klen) key jsonb_payload)*n
//! ```
//! Version 2 adds these tags; rows without them keep the version 1 encoding:
//! ```text
//!     0x18 Bits       varint(bit count) packed MSB-first bytes
//!     0x20 Range      varint(range type oid) u8(flags) value*(finite bounds, lower first)
//!     0x21 Multirange varint(multirange type oid) varint(count) (0x20-tagged range)*count
//!     0x22 Composite  varint(type oid) varint(version) varint(nfields) value*nfields  -- a record with a stamp
//! range flags := 0x01 empty | 0x02 lower inclusive | 0x04 upper inclusive | 0x08 lower unbounded
//!                | 0x10 upper unbounded
//! ```
//!
//! Decoding errors (truncated input, unknown tag, bad UTF-8, varint overflow, trailing bytes) →
//! XX001 `PgError::corruption("invalid tuple encoding: <what>")`. Unknown version byte → XX001
//! `unsupported tuple format version N`. Decoded Numerics must satisfy the Numeric invariant.
//! `encode_row(decode_row(b)) == b` for every valid `b` (canonical encoding), tested with proptest.
use crate::geometry::{Geo, Point};
use crate::array::MAXDIM;
use crate::datum::Datum;
use crate::json::Jsonb;
use crate::numeric::{Numeric, NUMERIC_MAX_DSCALE};
use crate::range::Range;
use pgarbor_common::{PgError, Result, SqlState};

/// Tuple format used for rows without version 2 values.
pub const TUPLE_FORMAT_V1: u8 = 0x01;

/// Maximum nesting depth (records / arrays / jsonb) accepted by the encoder and decoder. Keeps
/// recursion bounded on hostile input; encoder and decoder agree so every encoded row decodes.
/// Sized for debug-build frames (~4-8 KiB per level on the record/jsonb paths) on a 2 MiB thread
/// stack: 512 overflowed in debug builds before the recursive arms were split out of line.
const MAX_DEPTH: usize = 128;

pub const T_NULL: u8 = 0x00;
pub const T_FALSE: u8 = 0x01;
pub const T_TRUE: u8 = 0x02;
pub const T_INT2: u8 = 0x03;
pub const T_INT4: u8 = 0x04;
pub const T_INT8: u8 = 0x05;
pub const T_FLOAT4: u8 = 0x06;
pub const T_FLOAT8: u8 = 0x07;
pub const T_NUMERIC: u8 = 0x08;
pub const T_TEXT: u8 = 0x09;
pub const T_BYTEA: u8 = 0x0A;
pub const T_UUID: u8 = 0x0B;
pub const T_DATE: u8 = 0x0C;
pub const T_TIME: u8 = 0x0D;
pub const T_TIMETZ: u8 = 0x0E;
pub const T_TIMESTAMP: u8 = 0x0F;
pub const T_TIMESTAMPTZ: u8 = 0x10;
pub const T_INTERVAL: u8 = 0x11;
pub const T_JSON: u8 = 0x12;
const T_JSONB: u8 = 0x13;
const T_ARRAY: u8 = 0x14;
pub const T_OID: u8 = 0x15;
pub const T_CHAR: u8 = 0x16;
const T_RECORD: u8 = 0x17;
const T_BITS: u8 = 0x18;
/// Text search values hold their length-prefixed binary wire format (amendment types-tsearch).
const T_TSVECTOR: u8 = 0x1D;
const T_TSQUERY: u8 = 0x1E;
const T_RANGE: u8 = 0x20;
const T_MULTIRANGE: u8 = 0x21;
/// A record with a stamp (amendment `pgarbor-types-attribute-versions`).
const T_COMPOSITE: u8 = 0x22;
/// Followed by a shape byte and the shape's little-endian float8 fields (version 2 only).
const T_GEO: u8 = 0x1C;
const T_INET: u8 = 0x19;
const T_MACADDR: u8 = 0x1A;
const T_MACADDR8: u8 = 0x1B;
/// Tuple format used for rows containing version 2 values.
pub const TUPLE_FORMAT_V2: u8 = 2;

/// Decode an unsigned LEB128 varint from `buf`, returning `None` on truncation or overflow.
pub fn take_varint(buf: &mut &[u8]) -> Option<u64> {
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

/// Advance `buf` past `n` bytes, returning `None` if fewer than `n` bytes remain.
pub fn skip_bytes(buf: &mut &[u8], n: usize) -> Option<()> {
    if buf.len() < n {
        return None;
    }
    *buf = &buf[n..];
    Some(())
}

/// Advance `buf` past one non-nested tuple v1 value, returning `None` for compound/v2 tags or
/// malformed input so callers can fall back to the full decoder.
pub fn skip_simple_value(buf: &mut &[u8]) -> Option<()> {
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

fn bad(what: &str) -> PgError {
    PgError::corruption(format!("invalid tuple encoding: {what}"))
}

fn depth_exceeded() -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "value nesting is too deep to store in a row")
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn put_numeric(n: &Numeric, out: &mut Vec<u8>) -> Result<()> {
    match n {
        Numeric::Finite(d) => {
            let (mut int, mut scale) = d.as_bigint_and_exponent();
            if scale < 0 {
                // Non-normalized value: re-express with scale 0 (same numeric value).
                let (i, _) = d.with_scale(0).as_bigint_and_exponent();
                int = i;
                scale = 0;
            }
            if scale > NUMERIC_MAX_DSCALE {
                return Err(PgError::internal(format!("numeric display scale {scale} exceeds the storable maximum")));
            }
            out.push(0);
            put_varint(out, scale as u64);
            put_bytes(out, &int.to_signed_bytes_be());
        }
        Numeric::NaN => out.push(1),
        Numeric::PosInf => out.push(2),
        Numeric::NegInf => out.push(3),
    }
    Ok(())
}

fn put_jsonb(j: &Jsonb, out: &mut Vec<u8>, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(depth_exceeded());
    }
    match j {
        Jsonb::Null => out.push(0),
        Jsonb::Bool(false) => out.push(1),
        Jsonb::Bool(true) => out.push(2),
        Jsonb::Number(n) => {
            if !n.is_finite() {
                return Err(PgError::internal("jsonb number must be finite"));
            }
            out.push(3);
            put_numeric(n, out)?;
        }
        Jsonb::String(s) => {
            out.push(4);
            put_bytes(out, s.as_bytes());
        }
        Jsonb::Array(items) => {
            out.push(5);
            put_varint(out, items.len() as u64);
            for it in items {
                put_jsonb(it, out, depth + 1)?;
            }
        }
        Jsonb::Object(pairs) => {
            out.push(6);
            put_varint(out, pairs.len() as u64);
            for (k, v) in pairs {
                put_bytes(out, k.as_bytes());
                put_jsonb(v, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn put_value(value: &Datum, out: &mut Vec<u8>, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(depth_exceeded());
    }
    match value {
        Datum::Null => out.push(T_NULL),
        Datum::Bool(false) => out.push(T_FALSE),
        Datum::Bool(true) => out.push(T_TRUE),
        Datum::Int2(v) => {
            out.push(T_INT2);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Int4(v) => {
            out.push(T_INT4);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Int8(v) => {
            out.push(T_INT8);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Float4(v) => {
            out.push(T_FLOAT4);
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        Datum::Float8(v) => {
            out.push(T_FLOAT8);
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        Datum::Numeric(n) => {
            out.push(T_NUMERIC);
            put_numeric(n, out)?;
        }
        Datum::Text(s) => {
            out.push(T_TEXT);
            put_bytes(out, s.as_bytes());
        }
        Datum::Bytea(b) => {
            out.push(T_BYTEA);
            put_bytes(out, b);
        }
        Datum::Bits(bits) => {
            out.push(T_BITS);
            put_varint(out, u64::from(bits.len()));
            out.extend_from_slice(bits.bytes());
        }
        Datum::TsVector(v) => {
            out.push(T_TSVECTOR);
            put_bytes(out, &v.send());
        }
        Datum::TsQuery(q) => {
            q.check_storable()?;
            out.push(T_TSQUERY);
            put_bytes(out, &q.send());
        }
        Datum::Geo(geo) => {
            out.push(T_GEO);
            put_geo(geo, out);
        }
        Datum::Uuid(u) => {
            out.push(T_UUID);
            out.extend_from_slice(u);
        }
        Datum::Inet(v) => {
            out.extend_from_slice(&[T_INET, v.family_byte(), v.bits]);
            out.extend_from_slice(v.bytes());
        }
        Datum::MacAddr(v) => {
            out.push(T_MACADDR);
            out.extend_from_slice(v);
        }
        Datum::MacAddr8(v) => {
            out.push(T_MACADDR8);
            out.extend_from_slice(v);
        }
        Datum::Date(v) => {
            out.push(T_DATE);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Time(v) => {
            out.push(T_TIME);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::TimeTz(t, z) => {
            out.push(T_TIMETZ);
            out.extend_from_slice(&t.to_le_bytes());
            out.extend_from_slice(&z.to_le_bytes());
        }
        Datum::Timestamp(v) => {
            out.push(T_TIMESTAMP);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::TimestampTz(v) => {
            out.push(T_TIMESTAMPTZ);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Interval(iv) => {
            out.push(T_INTERVAL);
            out.extend_from_slice(&iv.months.to_le_bytes());
            out.extend_from_slice(&iv.days.to_le_bytes());
            out.extend_from_slice(&iv.micros.to_le_bytes());
        }
        Datum::Json(s) => {
            out.push(T_JSON);
            put_bytes(out, s.as_bytes());
        }
        Datum::Jsonb(j) => {
            out.push(T_JSONB);
            put_jsonb(j, out, depth + 1)?;
        }
        Datum::Array(a) => {
            if a.dims.len() > MAXDIM {
                return Err(PgError::internal("array has too many dimensions to store"));
            }
            if a.dims.iter().any(|(l, _)| *l < 0) || a.items.len() != a.expected_len() {
                return Err(PgError::internal("array dimensions do not match its element count"));
            }
            out.push(T_ARRAY);
            put_varint(out, a.elem as u64);
            out.push(a.dims.len() as u8);
            for (len, lb) in &a.dims {
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&lb.to_le_bytes());
            }
            put_varint(out, a.items.len() as u64);
            for it in &a.items {
                put_value(it, out, depth + 1)?;
            }
        }
        Datum::Oid(v) => {
            out.push(T_OID);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Char(c) => {
            out.push(T_CHAR);
            out.push(*c);
        }
        Datum::Record(fields) => {
            match fields.stamp() {
                None => out.push(T_RECORD),
                Some(stamp) => {
                    out.push(T_COMPOSITE);
                    put_varint(out, u64::from(stamp.type_oid()));
                    put_varint(out, stamp.version);
                }
            }
            put_varint(out, fields.len() as u64);
            for f in fields {
                put_value(f, out, depth + 1)?;
            }
        }
        Datum::Range(range) => put_range(range, out, depth)?,
        Datum::Multirange(m) => {
            out.push(T_MULTIRANGE);
            put_varint(out, u64::from(m.type_oid));
            put_varint(out, m.ranges.len() as u64);
            for range in &m.ranges {
                put_range(range, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

#[inline(never)]
fn put_range(range: &Range, out: &mut Vec<u8>, depth: usize) -> Result<()> {
    out.push(T_RANGE);
    put_varint(out, u64::from(range.type_oid));
    out.push(range.flags());
    for v in range.values() {
        put_value(v, out, depth + 1)?;
    }
    Ok(())
}

fn put_geo(geo: &Geo, out: &mut Vec<u8>) {
    fn points(out: &mut Vec<u8>, points: &[Point]) {
        for p in points {
            out.extend_from_slice(&p.x.to_bits().to_le_bytes());
            out.extend_from_slice(&p.y.to_bits().to_le_bytes());
        }
    }
    fn counted(out: &mut Vec<u8>, list: &[Point]) {
        put_varint(out, list.len() as u64);
        points(out, list);
    }
    match geo {
        Geo::Point(p) => {
            out.push(0);
            points(out, &[*p]);
        }
        Geo::Line { a, b, c } => {
            out.push(1);
            for v in [a, b, c] {
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
        }
        Geo::Lseg(list) => {
            out.push(2);
            points(out, list);
        }
        Geo::Box(b) => {
            out.push(3);
            points(out, &[b.high, b.low]);
        }
        Geo::Path { closed, points: list } => {
            out.push(if *closed { 5 } else { 4 });
            counted(out, list);
        }
        Geo::Polygon(list) => {
            out.push(6);
            counted(out, list);
        }
        Geo::Circle { center, radius } => {
            out.push(7);
            points(out, &[*center]);
            out.extend_from_slice(&radius.to_bits().to_le_bytes());
        }
    }
}

/// Encode a full row.
// CONTRACT
pub fn encode_row(values: &[Datum]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(2 + values.len() * 9);
    out.push(TUPLE_FORMAT_V1);
    put_varint(&mut out, values.len() as u64);
    for v in values {
        put_value(v, &mut out, 0)?;
    }
    if values.iter().any(needs_v2) {
        out[0] = TUPLE_FORMAT_V2;
    }
    Ok(out)
}

/// Whether some value in `row`, encoded as `encoded`, is a composite with a stamp, which older builds cannot read.
pub fn has_stamps(row: &[Datum], encoded: &[u8]) -> bool {
    fn stamped(value: &Datum) -> bool {
        match value {
            Datum::Array(array) => array.items.iter().any(stamped),
            Datum::Record(fields) => fields.stamp().is_some() || fields.iter().any(stamped),
            Datum::Range(range) => range.values().any(stamped),
            Datum::Multirange(m) => m.ranges.iter().any(|range| range.values().any(stamped)),
            _ => false,
        }
    }
    encoded.first() == Some(&TUPLE_FORMAT_V2) && row.iter().any(stamped)
}

fn needs_v2(value: &Datum) -> bool {
    match value {
        Datum::Bits(_) | Datum::Geo(_) | Datum::Range(_) | Datum::Multirange(_) => true,
        Datum::Array(array) => array.items.iter().any(needs_v2),
        Datum::Record(fields) => fields.stamp().is_some() || fields.iter().any(needs_v2),
        _ => false,
    }
}

/// Append one value (tag + payload) — also used by `record_image_*` comparisons and `pg_column_size`.
// CONTRACT
pub fn encode_value(value: &Datum, out: &mut Vec<u8>) -> Result<()> {
    let start = out.len();
    let r = put_value(value, out, 0);
    if r.is_err() {
        out.truncate(start);
    }
    r
}

#[path = "tuple_decode.rs"]
mod tuple_decode;
pub use self::tuple_decode::{decode_row, decode_columns};

#[cfg(test)]
#[path = "tuple_tests.rs"]
mod tests;
