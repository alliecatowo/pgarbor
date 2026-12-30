//! Memcomparable index-key encoding (ARCHITECTURE §4/§8, TYPE-11). Lease TYP-50 (sonnet).
//!
//! `encode_key` turns a tuple of typed values into bytes whose bytewise (memcmp) order equals the SQL
//! order `compare::cmp_sort` defines for each column's direction and NULLS placement. Index entries in
//! the KV store are `[index relid u32 BE][encoded key][rowid u64 BE if non-unique]` (ARCHITECTURE §4).
//! The encoding is NOT required to be decodable: values that compare equal in SQL MUST encode
//! identically (`1.0`/`1.00`, `'1 mon'`/`'30 days'`, bpchar `'a '`/`'a'`, `-0.0`/`0.0`) — the row
//! itself is fetched by rowid. ON-DISK FORMAT: frozen at v1; changing it requires an index rebuild and
//! an amendment.
//!
//! Some types do keep every value apart ([`reproduces`]), and [`decode_value`] reads those back for an
//! index-only scan. An entry stores the values of all other columns beside its key.
//!
//! Byte format, per column (tags are never inverted):
//! - NULL: one byte `0x00` if `nulls_first` else `0xFF`.
//! - non-NULL: one byte `0x80`, then BODY; if `desc`, every byte of BODY is bitwise inverted (`!b`).
//!   All BODY encodings are prefix-free, so inversion keeps the order correct.
//!
//! BODY by type (after following domains to the base type):
//! - bool: `0x00` / `0x01`.
//! - int2/int4/int8: big-endian two's complement with the sign bit flipped (2/4/8 bytes).
//! - oid & OID-like (`Datum::Oid`): u32 big-endian. "char": the byte. xid8/pg_lsn (`Int8` as u64): u64 BE.
//! - float4/float8: map -0.0 → 0.0 and every NaN → canonical NaN (`f64::NAN` bits `0x7ff8000000000000`,
//!   float4 `0x7fc00000`); bits = to_bits(); if sign bit set → `!bits` else `bits ^ SIGN`; big-endian.
//!   (Gives -inf < finite < +inf < NaN.)
//! - numeric: one class byte: NegInf `0x01`, negative `0x02`, zero `0x03`, positive `0x04`, PosInf `0x05`,
//!   NaN `0x06`. For nonzero finite values strip trailing fractional zeros, write the value as
//!   `0.d1d2d3... × 10^E` with d1 != 0, then: positive → `E` as i32 BE with sign bit flipped, followed by
//!   digit pairs `(10*d_i + d_{i+1}) + 2` (one byte each; odd count padded with 0 as the second digit),
//!   followed by terminator `0x01`; negative → `-E` encoded the same way (i32 BE, sign flipped) and
//!   every digit byte replaced by `0xFF - byte`, terminator `0xFE`.
//! - text/varchar/name/unknown and bytea: the bytes (UTF-8 for text) with every
//!   `0x00` written as `0x00 0xFF`, then terminator `0x00 0x01`. bpchar: trailing spaces stripped first.
//! - uuid: the 16 bytes.
//! - date: i32 BE sign-flipped. time, timestamp, timestamptz: i64 BE sign-flipped.
//! - timetz: i64 BE sign-flipped of `time + zone*1_000_000`, then i32 BE sign-flipped of `zone`.
//! - interval: `Interval::cmp_span()` as i128 BE sign-flipped (16 bytes).
//! - enum: `enum_type::label_sort_order` encoded as float4 above.
//! - jsonb: type rank byte (ranks follow `json::ops::compare_jsonb`: empty top-level array 0x00,
//!   Null 0x10, String 0x20, Number 0x30, Bool 0x40, Array 0x50, Object 0x60), then for scalars the
//!   scalar body (string as text, number as numeric, bool as bool); arrays: element count u32 BE then
//!   elements recursively (with their rank bytes); objects: pair count u32 BE then for each pair (storage
//!   order) key as text BODY and value recursively. (Matches compare_jsonb ordering.)
//! - bit strings: escaped packed bytes followed by the logical bit count as u32 BE.
//! - arrays: for each element in row-major order: `0x02` then (NULL element → `0xFF`; else `0x80` + element
//!   BODY ascending), then end marker `0x01`, then ndims (u8), then per dim length and lower bound as
//!   i32 BE sign-flipped. (Matches btarraycmp: elements first, then count, then dims.)
//! - record/composite: each field encoded as a full column (tag + body, NULLS LAST, ascending) using
//!   `env.composite_fields` types, each under the collation its field declares.
//! - range: empty `0x00`; otherwise `0x01`, then the lower bound (unbounded `0x00`, else `0x01` + subtype
//!   BODY + `0x00` inclusive / `0x01` exclusive), then the upper bound (`0x01` + subtype BODY + `0x00`
//!   exclusive / `0x01` inclusive, else unbounded `0x02`).
//! - multirange: each range as `0x02` + range BODY, then `0x01`.
//! - anonymous record: like a composite, with the field types named by the record typmod
//!   (`anon_record`); a record of unknown shape is refused (0A000).
//! - json, xml, point, other unorderable types → 42883 `could not identify an ordering operator for type json`.
//! - other unsupported types → 0A000 (`PgError::unimplemented("TYP-50", ...)`).
use crate::anon_record;
use crate::array::Array;
use crate::context::TypeEnv;
use crate::datum::Record;
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::enum_type;
use crate::names;
use crate::json::Jsonb;
use crate::numeric::Numeric;
use crate::range::{range_info, Range};
use crate::{oids, registry};
use crate::contrib::Order;
use crate::text::collate::{indeterminate, with_collation, TextOrder};
use crate::text::encoding::{server_bytes, server_text};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::collections::HashSet;

/// Encoding of one key column.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyColumn {
    pub ty: TypeId,
    pub desc: bool,
    pub nulls_first: bool,
    /// The collation that orders the text in this column, 0 for code point order.
    pub collation: Oid,
}

impl KeyColumn {
    /// `ASC NULLS LAST` (PG default for ASC).
    pub fn asc(ty: TypeId) -> KeyColumn {
        KeyColumn { ty, desc: false, nulls_first: false, collation: 0 }
    }
    /// `DESC NULLS FIRST` (PG default for DESC).
    pub fn desc(ty: TypeId) -> KeyColumn {
        KeyColumn { ty, desc: true, nulls_first: true, collation: 0 }
    }
    /// This column with its text ordered by `collation`.
    pub fn collated(self, collation: Oid) -> KeyColumn {
        KeyColumn { collation, ..self }
    }
}

/// Append the encoding of `values` (parallel to `cols`) to `out`.
/// `values.len()` may be SHORTER than `cols` (prefix keys for range scans).
// CONTRACT
pub fn encode_key(env: &dyn TypeEnv, cols: &[KeyColumn], values: &[Datum], out: &mut Vec<u8>) -> Result<()> {
    if values.len() > cols.len() {
        return Err(PgError::internal(format!(
            "index key has {} values but only {} key columns",
            values.len(),
            cols.len()
        )));
    }
    for (col, value) in cols.iter().zip(values.iter()) {
        encode_value(env, col, value, out)?;
    }
    Ok(())
}

/// What PostgreSQL reports when it would hash (not compare) a string of indeterminate collation: a key
/// built only to find equal values calls this before encoding.
pub fn refuse_indeterminate_hash(cols: &[KeyColumn], values: &[Datum]) -> Result<()> {
    let indeterminate_string = |(col, value): (&KeyColumn, &Datum)| {
        col.collation == crate::oids::INDETERMINATE_COLLATION && matches!(value, Datum::Text(_))
    };
    match cols.iter().zip(values).any(indeterminate_string) {
        true => Err(indeterminate("hashing")),
        false => Ok(()),
    }
}

/// The type whose keys stand for the values of both `a` and `b`, where their `=` across the two types holds exactly
/// when those keys are equal.
pub fn common_hash_type(a: TypeId, b: TypeId) -> Option<TypeId> {
    let among = |types: &[u32]| types.contains(&a.oid) && types.contains(&b.oid);
    if among(&[oids::INT2, oids::INT4, oids::INT8]) {
        Some(TypeId::INT8)
    } else if among(&[oids::FLOAT4, oids::FLOAT8]) {
        Some(TypeId::of(oids::FLOAT8))
    } else if among(&[oids::NAME, oids::TEXT]) {
        Some(TypeId::of(oids::TEXT))
    } else {
        None
    }
}

/// Convenience: encode into a new vector.
pub fn encode_key_vec(env: &dyn TypeEnv, cols: &[KeyColumn], values: &[Datum]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    encode_key(env, cols, values, &mut out)?;
    Ok(out)
}

/// Whether any column in `cols` is an anonymous `record` (or array of them) whose runtime values
/// may carry different record shapes (`rowtypes.c:1036`).
pub fn has_record_key(env: &dyn TypeEnv, cols: &[KeyColumn]) -> bool {
    cols.iter().any(|c| matches!(registry::base_type(env, c.ty.oid), oids::RECORD | oids::RECORD_ARRAY))
}

/// Encode `values` for a hash-table key lookup when columns may hold anonymous `record` values
/// with differing shapes (`rowtypes.c:1036`).
///
/// Returns `Ok(Some(bytes))` when all values encode normally, or `Ok(None)` when a record (or
/// record array) value does not match its declared descriptor shape or field types so the caller
/// can fall back to pairwise `compare::not_distinct` and raise PG 18.7 `42804` only when shared
/// columns agree.
pub fn try_encode_hash_key_vec(env: &dyn TypeEnv, cols: &[KeyColumn], values: &[Datum]) -> Result<Option<Vec<u8>>> {
    if values.len() > cols.len() {
        return Err(PgError::internal(format!(
            "index key has {} values but only {} key columns",
            values.len(),
            cols.len()
        )));
    }
    let mut out = Vec::new();
    for (col, value) in cols.iter().zip(values.iter()) {
        if !value.is_null() && matches!(registry::base_type(env, col.ty.oid), oids::RECORD | oids::RECORD_ARRAY) {
            anon_record::check_shape(col.ty)?;
            let start = out.len();
            match encode_value(env, col, value, &mut out) {
                Ok(()) => continue,
                Err(e) if matches!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED | SqlState::INTERNAL_ERROR) => {
                    out.truncate(start);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        encode_value(env, col, value, &mut out)?;
    }
    Ok(Some(out))
}

/// Append the encoding of one column value (tag + body) to `out`.
// CONTRACT
pub fn encode_value(env: &dyn TypeEnv, col: &KeyColumn, value: &Datum, out: &mut Vec<u8>) -> Result<()> {
    if col.collation == 0 || value.is_null() {
        return encode_typed_value(env, col, value, false, out);
    }
    with_collation(env, col.collation, |env| encode_typed_value(env, col, value, false, out))
}

fn encode_typed_value(
    env: &dyn TypeEnv,
    col: &KeyColumn,
    value: &Datum,
    declared_elems: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    if value.is_null() {
        out.push(if col.nulls_first { TAG_NULL_FIRST } else { TAG_NULL_LAST });
        return Ok(());
    }
    anon_record::check_shape(col.ty)?;
    let tag_pos = out.len();
    out.push(TAG_VALUE);
    // A descriptor of another width does not describe this value, which then has none.
    let body = match (anon_record::comparable_field_types(env, col.ty), value) {
        (Some(types), Datum::Record(fields)) if types.len() == fields.len() => {
            put_anonymous_record(env, &types, fields, out)
        }
        (Some(types), Datum::Array(a)) if a.elem == oids::RECORD => put_items(a, out, |item, out| match item {
            Datum::Record(fields) if types.len() == fields.len() => put_anonymous_record(env, &types, fields, out),
            _ => encode_body(env, a.elem, item, declared_elems, out),
        }),
        _ => encode_body(env, col.ty.oid, value, declared_elems, out),
    };
    if let Err(e) = body {
        out.truncate(tag_pos);
        return Err(e);
    }
    if col.desc {
        for b in &mut out[tag_pos + 1..] {
            *b = !*b;
        }
    }
    Ok(())
}

fn put_anonymous_record(env: &dyn TypeEnv, types: &[TypeId], fields: &[Datum], out: &mut Vec<u8>) -> Result<()> {
    for (ty, v) in types.iter().zip(fields) {
        // A NULL never reaches its type's encoder, but PG still needs a comparison for the column.
        require_comparison(env, ty.oid)?;
        encode_typed_value(env, &KeyColumn::asc(*ty), v, true, out)?;
    }
    Ok(())
}

/// PG `lookup_type_cache` for a comparison function: 42883 when `oid` has none. `record_cmp` looks up a column's comparison before looking at its values, so a NULL column of
/// a type without one is still 42883.
pub fn require_comparison(env: &dyn TypeEnv, oid: Oid) -> Result<()> {
    if has_comparison(env, oid, false, &mut HashSet::new()) {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("could not identify a comparison function for type {}", names::display_name(env, oid)),
    ))
}

/// Whether PG has a default btree comparison for values of type `oid`, or with `eq_only` a default
/// equality operator, which a hash operator class also provides (`xid`, `cid`). Arrays and composites
/// have either only if every element or column does. `seen` holds the composite types already looked
/// into: many columns can share one, and a missing operator ends the whole lookup, so none needs a
/// second visit.
pub(crate) fn has_comparison(env: &dyn TypeEnv, oid: Oid, eq_only: bool, seen: &mut HashSet<Oid>) -> bool {
    match oid {
        oids::JSON | oids::XML | oids::POINT | oids::LINE | oids::LSEG | oids::BOX | oids::PATH | oids::POLYGON
        | oids::CIRCLE | oids::UNKNOWN => false,
        oids::XID | oids::CID => eq_only,
        _ => match env.type_info(oid) {
            Some(info) if info.is_domain() && info.basetype != oid => has_comparison(env, info.basetype, eq_only, seen),
            Some(info) if info.is_array() => has_comparison(env, info.elem, eq_only, seen),
            Some(info) if info.is_composite() && seen.insert(oid) => env.composite_fields(oid).is_none_or(|fields| {
                fields.iter().filter(|f| !f.dropped).all(|f| has_comparison(env, f.type_id.oid, eq_only, seen))
            }),
            _ => true,
        },
    }
}

const TAG_NULL_FIRST: u8 = 0x00;
const TAG_NULL_LAST: u8 = 0xFF;
const TAG_VALUE: u8 = 0x80;
const SIGN32: u32 = 0x8000_0000;
const SIGN64: u64 = 0x8000_0000_0000_0000;
const SIGN128: u128 = 1u128 << 127;

/// Whether the key of every value of `col` leads back to exactly that value ([`decode_value`]). Not so for
/// types with equal values that differ (`1.0` and `1.00`), nor for text under a collation of its own.
pub fn reproduces(env: &dyn TypeEnv, col: &KeyColumn) -> bool {
    col.collation == 0
        && matches!(
            registry::base_type(env, col.ty.oid),
            oids::BOOL
                | oids::INT2
                | oids::INT4
                | oids::INT8
                | oids::OID
                | oids::CHAR
                | oids::TEXT
                | oids::VARCHAR
                | oids::NAME
                | oids::BYTEA
                | oids::UUID
                | oids::DATE
                | oids::TIME
                | oids::TIMESTAMP
                | oids::TIMESTAMPTZ
        )
}

/// Read back the value of one column that [`reproduces`] its values from the front of `key`, and move `key`
/// past it. XX001 for bytes [`encode_value`] does not write.
pub fn decode_value(env: &dyn TypeEnv, col: &KeyColumn, key: &mut &[u8]) -> Result<Datum> {
    let flip = if col.desc { 0xFF } else { 0 };
    let null = if col.nulls_first { TAG_NULL_FIRST } else { TAG_NULL_LAST };
    let [tag] = take(key, 0)?;
    if tag == null {
        return Ok(Datum::Null);
    }
    if tag != TAG_VALUE {
        return Err(invalid_key());
    }
    let int4 = |b: [u8; 4]| (u32::from_be_bytes(b) ^ SIGN32) as i32;
    let int8 = |b: [u8; 8]| (u64::from_be_bytes(b) ^ SIGN64) as i64;
    Ok(match registry::base_type(env, col.ty.oid) {
        oids::BOOL => match take(key, flip)? {
            [0] => Datum::Bool(false),
            [1] => Datum::Bool(true),
            _ => return Err(invalid_key()),
        },
        oids::INT2 => Datum::Int2((u16::from_be_bytes(take(key, flip)?) ^ 0x8000) as i16),
        oids::INT4 => Datum::Int4(int4(take(key, flip)?)),
        oids::INT8 => Datum::Int8(int8(take(key, flip)?)),
        oids::OID => Datum::Oid(u32::from_be_bytes(take(key, flip)?)),
        oids::CHAR => {
            let [byte] = take(key, flip)?;
            Datum::Char(byte)
        }
        oids::TEXT | oids::VARCHAR | oids::NAME => {
            let bytes = take_bytes(key, flip)?;
            Datum::Text(match env.text_order() {
                TextOrder::Bytes(encoding) => server_text(encoding, &bytes).map_err(|_| invalid_key())?.into_owned(),
                _ => String::from_utf8(bytes).map_err(|_| invalid_key())?,
            })
        }
        oids::BYTEA => Datum::Bytea(take_bytes(key, flip)?),
        oids::UUID => Datum::Uuid(take(key, flip)?),
        oids::DATE => Datum::Date(int4(take(key, flip)?)),
        oids::TIME => Datum::Time(int8(take(key, flip)?)),
        oids::TIMESTAMP => Datum::Timestamp(int8(take(key, flip)?)),
        oids::TIMESTAMPTZ => Datum::TimestampTz(int8(take(key, flip)?)),
        other => return Err(PgError::internal(format!("index keys of type {other} do not lead back to their values"))),
    })
}

fn invalid_key() -> PgError {
    PgError::corruption("invalid key of an index entry")
}

/// The next `N` bytes of `key`, each combined with `flip`.
fn take<const N: usize>(key: &mut &[u8], flip: u8) -> Result<[u8; N]> {
    let (head, rest) = key.split_first_chunk::<N>().ok_or_else(invalid_key)?;
    *key = rest;
    Ok(head.map(|b| b ^ flip))
}

/// The byte string [`put_bytes`] wrote.
fn take_bytes(key: &mut &[u8], flip: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let [byte] = take(key, flip)?;
        if byte != 0 {
            out.push(byte);
            continue;
        }
        match take(key, flip)? {
            [0xFF] => out.push(0),
            [0x01] => return Ok(out),
            _ => return Err(invalid_key()),
        }
    }
}

#[inline]
fn put_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&((v as u16) ^ 0x8000).to_be_bytes());
}
#[inline]
fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&((v as u32) ^ SIGN32).to_be_bytes());
}
#[inline]
fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&((v as u64) ^ SIGN64).to_be_bytes());
}

fn put_f64(out: &mut Vec<u8>, v: f64) {
    let v = if v.is_nan() {
        f64::from_bits(0x7ff8_0000_0000_0000)
    } else if v == 0.0 {
        0.0
    } else {
        v
    };
    let bits = v.to_bits();
    let key = if bits & SIGN64 != 0 { !bits } else { bits ^ SIGN64 };
    out.extend_from_slice(&key.to_be_bytes());
}

fn put_f32(out: &mut Vec<u8>, v: f32) {
    let v = if v.is_nan() {
        f32::from_bits(0x7fc0_0000)
    } else if v == 0.0 {
        0.0
    } else {
        v
    };
    let bits = v.to_bits();
    let key = if bits & SIGN32 != 0 { !bits } else { bits ^ SIGN32 };
    out.extend_from_slice(&key.to_be_bytes());
}

/// Escaped, terminated byte string (text, bytea).
pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.reserve(bytes.len() + 2);
    for &b in bytes {
        if b == 0 {
            out.extend_from_slice(&[0x00, 0xFF]);
        } else {
            out.push(b);
        }
    }
    out.extend_from_slice(&[0x00, 0x01]);
}

/// A string in the text order of `env`. Under an ICU collation that is its sort key, followed by the string
/// itself when the collation is deterministic and so tells apart strings with the same sort key.
fn put_text(env: &dyn TypeEnv, out: &mut Vec<u8>, s: &str) -> Result<()> {
    match env.text_order() {
        TextOrder::CodePoint => put_bytes(out, s.as_bytes()),
        TextOrder::Bytes(encoding) => put_bytes(out, &server_bytes(encoding, s)),
        TextOrder::Icu(c) => {
            put_bytes(out, &c.sort_key(s));
            if c.deterministic {
                put_bytes(out, s.as_bytes());
            }
        }
        TextOrder::Indeterminate => return Err(indeterminate("comparison")),
    }
    Ok(())
}

fn put_numeric(out: &mut Vec<u8>, n: &Numeric) {
    let d = match n {
        Numeric::NegInf => {
            out.push(0x01);
            return;
        }
        Numeric::PosInf => {
            out.push(0x05);
            return;
        }
        Numeric::NaN => {
            out.push(0x06);
            return;
        }
        Numeric::Finite(d) => d,
    };
    let (int, scale) = d.as_bigint_and_exponent();
    let text = int.to_string();
    let neg = text.starts_with('-');
    let digits = text.trim_start_matches('-').as_bytes();
    if digits == b"0" {
        out.push(0x03);
        return;
    }
    // value = D * 10^-scale = 0.d1..dL * 10^(L - scale); trailing zero digits do not change 0.d1..dL.
    let exp = digits.len() as i64 - scale;
    let mut n_sig = digits.len();
    while n_sig > 1 && digits[n_sig - 1] == b'0' {
        n_sig -= 1;
    }
    let exp = exp.clamp(i32::MIN as i64 + 1, i32::MAX as i64) as i32;
    if neg {
        out.push(0x02);
        put_i32(out, -exp);
    } else {
        out.push(0x04);
        put_i32(out, exp);
    }
    for pair in digits[..n_sig].chunks(2) {
        let hi = pair[0] - b'0';
        let lo = if pair.len() == 2 { pair[1] - b'0' } else { 0 };
        let byte = hi * 10 + lo + 2;
        out.push(if neg { 0xFF - byte } else { byte });
    }
    out.push(if neg { 0xFE } else { 0x01 });
}

fn unorderable(env: &dyn TypeEnv, oid: Oid) -> PgError {
    let name = env.type_info(oid).map(|t| t.name.into_owned()).unwrap_or_else(|| oid.to_string());
    PgError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("could not identify an ordering operator for type {name}"),
    )
}

/// Whether every value of type `oid` has a key encoding (so an index on it can store its rows).
pub fn can_encode(env: &dyn TypeEnv, oid: Oid) -> bool {
    let base = registry::base_type(env, oid);
    match base {
        oids::JSON | oids::XML | oids::POINT | oids::LSEG | oids::PATH | oids::BOX | oids::POLYGON | oids::LINE
        | oids::CIRCLE | oids::RECORD => false,
        oids::BOOL | oids::INT2 | oids::INT4 | oids::INT8 | oids::MONEY | oids::XID8 | oids::PG_LSN | oids::TID | oids::CHAR | oids::FLOAT4
        | oids::FLOAT8 | oids::NUMERIC | oids::TEXT | oids::VARCHAR | oids::NAME | oids::ACLITEM | oids::BPCHAR
        | oids::BYTEA | oids::BIT | oids::VARBIT | oids::UUID | oids::INET | oids::CIDR | oids::MACADDR | oids::MACADDR8
        | oids::DATE | oids::TIME | oids::TIMETZ
        | oids::TIMESTAMP | oids::TIMESTAMPTZ | oids::INTERVAL | oids::JSONB | oids::OID | oids::REGPROC
        | oids::REGPROCEDURE | oids::REGOPER | oids::REGOPERATOR | oids::REGCLASS | oids::REGTYPE | oids::REGROLE
        | oids::REGNAMESPACE | oids::REGCOLLATION | oids::REGCONFIG | oids::REGDICTIONARY | oids::XID | oids::CID => true,
        _ => match env.type_info(base) {
            Some(info) if info.is_enum() => true,
            Some(info) if info.is_array() => can_encode(env, info.elem),
            Some(info) if info.is_range() || info.is_multirange() => {
                crate::range::range_subtype_of(env, base).is_some_and(|subtype| can_encode(env, subtype))
            }
            Some(info) if info.is_composite() => env
                .composite_fields(base)
                .is_some_and(|fields| fields.iter().filter(|f| !f.dropped).all(|f| can_encode(env, f.type_id.oid))),
            Some(_) => env.type_order(base).is_some(),
            _ => false,
        },
    }
}

/// Whether the keys of type `oid` sort as its values do, so an index can be searched by key range. Keys of
/// a type that can be encoded but has no such order (a cube, or an array, composite or range holding one)
/// only tell equal values apart.
pub fn keys_sort(env: &dyn TypeEnv, oid: Oid) -> bool {
    let base = registry::base_type(env, oid);
    if let Some(order) = env.type_order(base) {
        return order.has_sort_key();
    }
    match env.type_info(base) {
        Some(info) if info.is_array() => keys_sort(env, info.elem),
        Some(info) if info.is_composite() => env
            .composite_fields(base)
            .is_none_or(|fields| fields.iter().filter(|f| !f.dropped).all(|f| keys_sort(env, f.type_id.oid))),
        Some(info) if info.is_range() || info.is_multirange() => {
            crate::range::range_subtype_of(env, base).is_none_or(|subtype| keys_sort(env, subtype))
        }
        _ => true,
    }
}

/// Whether the collation of a column of type `oid` can call values equal that their keys tell apart. The keys
/// of citext end in its folded bytes, which its `=` compares, but its order under a nondeterministic collation
/// ignores them; so for citext and arrays of it.
pub fn keys_split_ties(env: &dyn TypeEnv, oid: Oid) -> bool {
    let base = registry::base_type(env, oid);
    if let Some(order) = env.type_order(base) {
        return order == Order::Citext;
    }
    env.type_info(base).is_some_and(|info| info.is_array() && keys_split_ties(env, info.elem))
}

#[path = "keycodec_encode.rs"]
mod keycodec_encode;
use keycodec_encode::{encode_body, put_items};
