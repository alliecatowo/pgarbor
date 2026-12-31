use super::*;
use crate::array::Array;
use crate::composite::Stamp;
use crate::datum::{Interval, Record};
use crate::geometry::GeoBox;
use crate::json::jsonb_key_cmp;
use crate::range::Multirange;
use bigdecimal::BigDecimal;
use num_bigint::BigInt;
use std::cmp::Ordering;

fn read_point(r: &mut Reader<'_>) -> Result<Point> {
    Ok(Point { x: f64::from_bits(r.u64()?), y: f64::from_bits(r.u64()?) })
}

fn read_points(r: &mut Reader<'_>) -> Result<Vec<Point>> {
    let n = r.count()?;
    if n == 0 || n > r.remaining() / 16 {
        return Err(bad("invalid point count"));
    }
    std::iter::repeat_with(|| read_point(r)).take(n).collect()
}

#[inline(never)]
fn read_geo(r: &mut Reader<'_>) -> Result<Geo> {
    if r.version != TUPLE_FORMAT_V2 {
        return Err(bad("geometric value requires tuple version 2"));
    }
    r.saw_v2 = true;
    Ok(match r.u8()? {
        0 => Geo::Point(read_point(r)?),
        1 => Geo::Line {
            a: f64::from_bits(r.u64()?),
            b: f64::from_bits(r.u64()?),
            c: f64::from_bits(r.u64()?),
        },
        2 => Geo::Lseg([read_point(r)?, read_point(r)?]),
        3 => Geo::Box(GeoBox { high: read_point(r)?, low: read_point(r)? }),
        4 => Geo::Path { closed: false, points: read_points(r)? },
        5 => Geo::Path { closed: true, points: read_points(r)? },
        6 => Geo::Polygon(read_points(r)?),
        7 => Geo::Circle { center: read_point(r)?, radius: f64::from_bits(r.u64()?) },
        _ => return Err(bad("unknown geometric shape")),
    })
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    version: u8,
    saw_v2: bool,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn u8(&mut self) -> Result<u8> {
        match self.buf.get(self.pos) {
            Some(b) => {
                self.pos += 1;
                Ok(*b)
            }
            None => Err(bad("truncated input")),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(bad("truncated input"));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }

    fn varint(&mut self) -> Result<u64> {
        let mut v: u64 = 0;
        for i in 0..10u32 {
            let b = self.u8()?;
            let low = (b & 0x7f) as u64;
            if i == 9 && low > 1 {
                return Err(bad("varint overflow"));
            }
            v |= low << (7 * i);
            if b & 0x80 == 0 {
                if i > 0 && b == 0 {
                    return Err(bad("non-minimal varint"));
                }
                return Ok(v);
            }
        }
        Err(bad("varint overflow"))
    }

    /// A varint used as a byte length; must fit in the remaining input.
    fn byte_len(&mut self) -> Result<usize> {
        let n = self.varint()?;
        match usize::try_from(n) {
            Ok(n) if n <= self.remaining() => Ok(n),
            _ => Err(bad("truncated input")),
        }
    }

    /// A varint element count; every element needs at least one byte, so it is bounded by the
    /// remaining input (this also bounds allocations).
    fn count(&mut self) -> Result<usize> {
        self.byte_len()
    }

    fn string(&mut self) -> Result<String> {
        let n = self.byte_len()?;
        let b = self.take(n)?;
        match std::str::from_utf8(b) {
            Ok(s) => Ok(s.to_owned()),
            Err(_) => Err(bad("invalid UTF-8 in string")),
        }
    }

    fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.array()?))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn finish(&self) -> Result<()> {
        if self.version == TUPLE_FORMAT_V2 && !self.saw_v2 {
            return Err(bad("tuple version 2 requires a version 2 value"));
        }
        if self.pos != self.buf.len() {
            return Err(bad("trailing bytes"));
        }
        Ok(())
    }
}

/// Parse the version byte and column count.
fn read_header(bytes: &[u8]) -> Result<(Reader<'_>, usize)> {
    let mut r = Reader { buf: bytes, pos: 0, version: TUPLE_FORMAT_V1, saw_v2: false };
    let ver = r.u8()?;
    if !matches!(ver, TUPLE_FORMAT_V1 | TUPLE_FORMAT_V2) {
        return Err(PgError::corruption(format!("unsupported tuple format version {ver}")));
    }
    r.version = ver;
    let n = r.count()?;
    Ok((r, n))
}

fn read_bits<'a>(r: &mut Reader<'a>) -> Result<(u32, &'a [u8])> {
    if r.version != TUPLE_FORMAT_V2 {
        return Err(bad("bit value requires tuple version 2"));
    }
    let len = u32::try_from(r.varint()?).map_err(|_| bad("bit length out of range"))?;
    let bytes = r.take((len as usize).div_ceil(8))?;
    if !crate::datum::BitString::valid_packed(len, bytes) {
        return Err(bad("invalid packed bit string"));
    }
    r.saw_v2 = true;
    Ok((len, bytes))
}

/// Read a numeric payload. `allow_special` is false inside jsonb numbers.
fn read_numeric(r: &mut Reader<'_>, allow_special: bool) -> Result<Numeric> {
    let kind = r.u8()?;
    match kind {
        0 => {
            let scale = r.varint()?;
            if scale > NUMERIC_MAX_DSCALE as u64 {
                return Err(bad("numeric scale out of range"));
            }
            let n = r.byte_len()?;
            let b = r.take(n)?;
            if b.is_empty() {
                return Err(bad("empty numeric digits"));
            }
            let int = BigInt::from_signed_bytes_be(b);
            if int.to_signed_bytes_be() != b {
                return Err(bad("non-canonical numeric digits"));
            }
            Ok(Numeric::Finite(BigDecimal::new(int, scale as i64)))
        }
        1..=3 if allow_special => Ok(match kind {
            1 => Numeric::NaN,
            2 => Numeric::PosInf,
            _ => Numeric::NegInf,
        }),
        _ => Err(bad("unknown numeric kind")),
    }
}

fn skip_numeric(r: &mut Reader<'_>) -> Result<()> {
    match r.u8()? {
        0 => {
            r.varint()?;
            let n = r.byte_len()?;
            r.take(n)?;
            Ok(())
        }
        1..=3 => Ok(()),
        _ => Err(bad("unknown numeric kind")),
    }
}

fn read_jsonb(r: &mut Reader<'_>, depth: usize) -> Result<Jsonb> {
    if depth > MAX_DEPTH {
        return Err(bad("nesting too deep"));
    }
    Ok(match r.u8()? {
        0 => Jsonb::Null,
        1 => Jsonb::Bool(false),
        2 => Jsonb::Bool(true),
        3 => Jsonb::Number(read_numeric(r, false)?),
        4 => Jsonb::String(r.string()?),
        5 => read_jsonb_array(r, depth + 1)?,
        6 => read_jsonb_object(r, depth + 1)?,
        _ => return Err(bad("unknown jsonb kind")),
    })
}

// Recursive jsonb arms live out of line so `read_jsonb`'s frame stays small (see `read_leaf`).
#[inline(never)]
fn read_jsonb_array(r: &mut Reader<'_>, depth: usize) -> Result<Jsonb> {
    let n = r.count()?;
    let mut items = Vec::with_capacity(n);
    for _ in 0..n {
        items.push(read_jsonb(r, depth)?);
    }
    Ok(Jsonb::Array(items))
}

#[inline(never)]
fn read_jsonb_object(r: &mut Reader<'_>, depth: usize) -> Result<Jsonb> {
    let n = r.count()?;
    let mut pairs: Vec<(String, Jsonb)> = Vec::with_capacity(n);
    for _ in 0..n {
        let k = r.string()?;
        if let Some((prev, _)) = pairs.last() {
            // Keys beyond ASCII are in the order of the database's encoding, which is not known here.
            let ordered = jsonb_key_cmp(prev, &k) == Ordering::Less || !(prev.is_ascii() && k.is_ascii()) && *prev != k;
            if !ordered {
                return Err(bad("jsonb object keys not sorted and unique"));
            }
        }
        let v = read_jsonb(r, depth)?;
        pairs.push((k, v));
    }
    Ok(Jsonb::Object(pairs))
}

fn skip_jsonb(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(bad("nesting too deep"));
    }
    match r.u8()? {
        0..=2 => {}
        3 => skip_numeric(r)?,
        4 => {
            let n = r.byte_len()?;
            r.take(n)?;
        }
        5 => skip_jsonb_array(r, depth + 1)?,
        6 => skip_jsonb_object(r, depth + 1)?,
        _ => return Err(bad("unknown jsonb kind")),
    }
    Ok(())
}

#[inline(never)]
fn skip_jsonb_array(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    let n = r.count()?;
    for _ in 0..n {
        skip_jsonb(r, depth)?;
    }
    Ok(())
}

#[inline(never)]
fn skip_jsonb_object(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    let n = r.count()?;
    for _ in 0..n {
        let k = r.byte_len()?;
        r.take(k)?;
        skip_jsonb(r, depth)?;
    }
    Ok(())
}

/// Read the array header; returns (elem oid, dims, nitems).
type ArrayHeader = (u32, Vec<(i32, i32)>, usize);
fn read_array_header(r: &mut Reader<'_>) -> Result<ArrayHeader> {
    let elem = u32::try_from(r.varint()?).map_err(|_| bad("array element oid out of range"))?;
    let ndims = r.u8()? as usize;
    if ndims > MAXDIM {
        return Err(bad("too many array dimensions"));
    }
    let mut dims = Vec::with_capacity(ndims);
    let mut product: u64 = u64::from(ndims != 0);
    for _ in 0..ndims {
        let (len, lb) = (r.i32()?, r.i32()?);
        if len < 0 {
            return Err(bad("negative array dimension"));
        }
        product = product.checked_mul(len as u64).ok_or_else(|| bad("array size overflow"))?;
        dims.push((len, lb));
    }
    let n = r.count()?;
    if n as u64 != product {
        return Err(bad("array element count does not match dimensions"));
    }
    Ok((elem, dims, n))
}

fn read_value(r: &mut Reader<'_>, depth: usize) -> Result<Datum> {
    if depth > MAX_DEPTH {
        return Err(bad("nesting too deep"));
    }
    let tag = r.u8()?;
    match tag {
        T_JSONB => Ok(Datum::Jsonb(read_jsonb(r, depth + 1)?)),
        T_ARRAY => read_array(r, depth + 1),
        T_RECORD => read_record(r, None, depth + 1),
        T_COMPOSITE => {
            let stamp = read_stamp(r)?;
            read_record(r, Some(stamp), depth + 1)
        }
        T_RANGE => Ok(Datum::Range(Box::new(read_range(r, depth + 1)?))),
        T_MULTIRANGE => read_multirange(r, depth + 1),
        _ => read_leaf(r, tag),
    }
}

/// Non-recursive scalar decode. Kept out of line so the recursive frames (`read_value`,
/// `read_array`, `read_record`) stay small: an inlined copy of this whole match made debug-build
/// frames large enough that MAX_DEPTH nested records overflowed a 2 MiB thread stack.
#[inline(never)]
fn read_leaf(r: &mut Reader<'_>, tag: u8) -> Result<Datum> {
    Ok(match tag {
        T_NULL => Datum::Null,
        T_FALSE => Datum::Bool(false),
        T_TRUE => Datum::Bool(true),
        T_INT2 => Datum::Int2(r.i16()?),
        T_INT4 => Datum::Int4(r.i32()?),
        T_INT8 => Datum::Int8(r.i64()?),
        T_FLOAT4 => Datum::Float4(f32::from_bits(r.u32()?)),
        T_FLOAT8 => Datum::Float8(f64::from_bits(r.u64()?)),
        T_NUMERIC => Datum::Numeric(read_numeric(r, true)?),
        T_TEXT => Datum::Text(r.string()?),
        T_BYTEA => {
            let n = r.byte_len()?;
            Datum::Bytea(r.take(n)?.to_vec())
        }
        T_BITS => {
            let (len, bytes) = read_bits(r)?;
            Datum::Bits(crate::datum::BitString::from_packed(len, bytes.to_vec()))
        }
        T_TSVECTOR => {
            let n = r.byte_len()?;
            let v = crate::tsearch::TsVector::recv(r.take(n)?).ok_or_else(|| bad("bad tsvector"))?;
            Datum::TsVector(Box::new(v))
        }
        T_TSQUERY => {
            let n = r.byte_len()?;
            let q = crate::tsearch::TsQuery::recv(r.take(n)?).map_err(|_| bad("bad tsquery"))?;
            Datum::TsQuery(Box::new(q))
        }
        T_GEO => Datum::Geo(Box::new(read_geo(r)?)),
        T_UUID => Datum::Uuid(r.array::<16>()?),
        T_INET => {
            let (family, bits) = (r.u8()?, r.u8()?);
            let len = match family {
                2 => 4,
                3 => 16,
                _ => return Err(bad("invalid network address")),
            };
            let value = crate::datum::Inet::from_parts(family, bits, r.take(len)?);
            Datum::Inet(value.ok_or_else(|| bad("invalid network address"))?)
        }
        T_MACADDR => Datum::MacAddr(r.array::<6>()?),
        T_MACADDR8 => Datum::MacAddr8(r.array::<8>()?),
        T_DATE => Datum::Date(r.i32()?),
        T_TIME => Datum::Time(r.i64()?),
        T_TIMETZ => {
            let t = r.i64()?;
            let z = r.i32()?;
            Datum::TimeTz(t, z)
        }
        T_TIMESTAMP => Datum::Timestamp(r.i64()?),
        T_TIMESTAMPTZ => Datum::TimestampTz(r.i64()?),
        T_INTERVAL => {
            let months = r.i32()?;
            let days = r.i32()?;
            let micros = r.i64()?;
            Datum::Interval(Interval { months, days, micros })
        }
        T_JSON => Datum::Json(r.string()?),
        T_OID => Datum::Oid(r.u32()?),
        T_CHAR => Datum::Char(r.u8()?),
        _ => return Err(bad(&format!("unknown value tag 0x{tag:02x}"))),
    })
}

#[inline(never)]
fn read_array(r: &mut Reader<'_>, depth: usize) -> Result<Datum> {
    let (elem, dims, n) = read_array_header(r)?;
    let mut items = Vec::with_capacity(n);
    for _ in 0..n {
        items.push(read_value(r, depth)?);
    }
    Ok(Datum::Array(Box::new(Array { elem, dims, items })))
}

#[inline(never)]
fn read_record(r: &mut Reader<'_>, stamp: Option<Stamp>, depth: usize) -> Result<Datum> {
    let n = r.count()?;
    let mut fields = Vec::with_capacity(n);
    for _ in 0..n {
        fields.push(read_value(r, depth)?);
    }
    Ok(Datum::Record(Record::with_stamp(fields, stamp)))
}

/// Type and version in front of a stamped record.
fn read_stamp(r: &mut Reader<'_>) -> Result<Stamp> {
    if r.version != TUPLE_FORMAT_V2 {
        return Err(bad("composite value requires tuple version 2"));
    }
    r.saw_v2 = true;
    let type_oid = u32::try_from(r.varint()?).map_err(|_| bad("composite type oid out of range"))?;
    let version = r.varint()?;
    Stamp::new(type_oid, version).ok_or_else(|| bad("composite value without a type"))
}

/// Range header after the tag: type OID and flags.
fn read_range_header(r: &mut Reader<'_>) -> Result<(u32, u8)> {
    if r.version != TUPLE_FORMAT_V2 {
        return Err(bad("range value requires tuple version 2"));
    }
    r.saw_v2 = true;
    let type_oid = u32::try_from(r.varint()?).map_err(|_| bad("range type oid out of range"))?;
    let flags = r.u8()?;
    if !Range::valid_flags(flags) {
        return Err(bad("invalid range flags"));
    }
    Ok((type_oid, flags))
}

fn read_multirange_header(r: &mut Reader<'_>) -> Result<(u32, usize)> {
    if r.version != TUPLE_FORMAT_V2 {
        return Err(bad("multirange value requires tuple version 2"));
    }
    r.saw_v2 = true;
    let type_oid = u32::try_from(r.varint()?).map_err(|_| bad("multirange type oid out of range"))?;
    Ok((type_oid, r.count()?))
}

/// The members of a multirange are written as complete range values.
fn expect_range_tag(r: &mut Reader<'_>) -> Result<()> {
    if r.u8()? == T_RANGE { Ok(()) } else { Err(bad("multirange member is not a range")) }
}

#[inline(never)]
fn read_range(r: &mut Reader<'_>, depth: usize) -> Result<Range> {
    let (type_oid, flags) = read_range_header(r)?;
    Range::from_flags(type_oid, flags, || match read_value(r, depth)? {
        Datum::Null => Err(bad("NULL range bound")),
        v => Ok(v),
    })
}

#[inline(never)]
fn read_multirange(r: &mut Reader<'_>, depth: usize) -> Result<Datum> {
    let (type_oid, n) = read_multirange_header(r)?;
    let mut ranges = Vec::with_capacity(n);
    for _ in 0..n {
        expect_range_tag(r)?;
        ranges.push(read_range(r, depth)?);
    }
    Ok(Datum::Multirange(Box::new(Multirange { type_oid, ranges })))
}

/// Advance past one value without materializing it (still bounds-checked and structure-checked).
fn skip_value(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(bad("nesting too deep"));
    }
    let tag = r.u8()?;
    match tag {
        T_JSONB => skip_jsonb(r, depth + 1),
        T_ARRAY => skip_array(r, depth + 1),
        T_RECORD => skip_record(r, depth + 1),
        T_COMPOSITE => {
            read_stamp(r)?;
            skip_record(r, depth + 1)
        }
        T_RANGE => skip_range(r, depth + 1),
        T_MULTIRANGE => skip_multirange(r, depth + 1),
        _ => skip_leaf(r, tag),
    }
}

/// Non-recursive skip of a scalar tag; out of line to keep `skip_value`'s recursive frame small.
#[inline(never)]
fn skip_leaf(r: &mut Reader<'_>, tag: u8) -> Result<()> {
    match tag {
        T_NULL | T_FALSE | T_TRUE => {}
        T_INT2 => {
            r.take(2)?;
        }
        T_INT4 | T_FLOAT4 | T_DATE | T_OID => {
            r.take(4)?;
        }
        T_INT8 | T_FLOAT8 | T_TIME | T_TIMESTAMP | T_TIMESTAMPTZ => {
            r.take(8)?;
        }
        T_NUMERIC => skip_numeric(r)?,
        T_TEXT | T_BYTEA | T_JSON | T_TSVECTOR | T_TSQUERY => {
            let n = r.byte_len()?;
            r.take(n)?;
        }
        T_BITS => {
            read_bits(r)?;
        }
        T_GEO => {
            read_geo(r)?;
        }
        T_UUID => {
            r.take(16)?;
        }
        T_INET => {
            let (family, bits) = (r.u8()?, r.u8()?);
            let len = match family {
                2 => 4,
                3 => 16,
                _ => return Err(bad("invalid network address")),
            };
            crate::datum::Inet::from_parts(family, bits, r.take(len)?)
                .ok_or_else(|| bad("invalid network address"))?;
        }
        T_MACADDR => {
            r.take(6)?;
        }
        T_MACADDR8 => {
            r.take(8)?;
        }
        T_TIMETZ => {
            r.take(12)?;
        }
        T_INTERVAL => {
            r.take(16)?;
        }
        T_CHAR => {
            r.u8()?;
        }
        _ => return Err(bad(&format!("unknown value tag 0x{tag:02x}"))),
    }
    Ok(())
}

#[inline(never)]
fn skip_array(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    let (_, _, n) = read_array_header(r)?;
    for _ in 0..n {
        skip_value(r, depth)?;
    }
    Ok(())
}

#[inline(never)]
fn skip_record(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    let n = r.count()?;
    for _ in 0..n {
        skip_value(r, depth)?;
    }
    Ok(())
}

#[inline(never)]
fn skip_range(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    let (_, flags) = read_range_header(r)?;
    for _ in 0..Range::stored_bounds(flags) {
        if depth <= MAX_DEPTH && r.buf.get(r.pos) == Some(&T_NULL) {
            return Err(bad("NULL range bound"));
        }
        skip_value(r, depth)?;
    }
    Ok(())
}

#[inline(never)]
fn skip_multirange(r: &mut Reader<'_>, depth: usize) -> Result<()> {
    let (_, n) = read_multirange_header(r)?;
    for _ in 0..n {
        expect_range_tag(r)?;
        skip_range(r, depth)?;
    }
    Ok(())
}

/// Decode a full row (as many values as were stored; callers pad missing trailing columns with the
/// column default / NULL after ADD COLUMN).
// CONTRACT
pub fn decode_row(bytes: &[u8]) -> Result<Vec<Datum>> {
    let (mut r, n) = read_header(bytes)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(read_value(&mut r, 0)?);
    }
    r.finish()?;
    Ok(out)
}

/// Decode only columns whose index is in `wanted` (ascending), skipping the others cheaply; returns
/// `Datum::Null` for columns not wanted or not stored. Result length = `ncols_hint.max(stored)`.
// CONTRACT
pub fn decode_columns(bytes: &[u8], wanted: &[usize], ncols_hint: usize) -> Result<Vec<Datum>> {
    let (mut r, n) = read_header(bytes)?;
    let mut out = vec![Datum::Null; ncols_hint.max(n)];
    let mut wi = 0usize;
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        while wi < wanted.len() && wanted[wi] < i {
            wi += 1;
        }
        if wi < wanted.len() && wanted[wi] == i {
            *slot = read_value(&mut r, 0)?;
        } else {
            skip_value(&mut r, 0)?;
        }
    }
    r.finish()?;
    Ok(out)
}
