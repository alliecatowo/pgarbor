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

/// Encode the BODY of a non-NULL value of type `oid` (domains are followed here).
fn encode_body(
    env: &dyn TypeEnv,
    oid: Oid,
    d: &Datum,
    declared_elems: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let base = registry::base_type(env, oid);
    match base {
        oids::BOOL => match d {
            Datum::Bool(v) => out.push(*v as u8),
            _ => return Err(type_mismatch("bool", d)),
        },
        oids::INT2 => match d {
            Datum::Int2(v) => put_i16(out, *v),
            _ => return Err(type_mismatch("int2", d)),
        },
        oids::INT4 => match d {
            Datum::Int4(v) => put_i32(out, *v),
            _ => return Err(type_mismatch("int4", d)),
        },
        oids::INT8 | oids::MONEY => match d {
            Datum::Int8(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("int8", d)),
        },
        oids::XID8 | oids::PG_LSN | oids::TID => match d {
            Datum::Int8(v) => out.extend_from_slice(&(*v as u64).to_be_bytes()),
            _ => return Err(type_mismatch("int8", d)),
        },
        oids::CHAR => match d {
            Datum::Char(v) => out.push(*v),
            _ => return Err(type_mismatch("char", d)),
        },
        oids::FLOAT4 => match d {
            Datum::Float4(v) => put_f32(out, *v),
            _ => return Err(type_mismatch("float4", d)),
        },
        oids::FLOAT8 => match d {
            Datum::Float8(v) => put_f64(out, *v),
            _ => return Err(type_mismatch("float8", d)),
        },
        oids::NUMERIC => match d {
            Datum::Numeric(n) => put_numeric(out, n),
            _ => return Err(type_mismatch("numeric", d)),
        },
        oids::TEXT | oids::VARCHAR | oids::NAME | oids::UNKNOWN | oids::CSTRING | oids::PG_NODE_TREE
        | oids::ACLITEM => match d {
            Datum::Text(s) => put_text(env, out, s)?,
            _ => return Err(type_mismatch("text", d)),
        },
        oids::BPCHAR => match d {
            Datum::Text(s) => put_text(env, out, s.trim_end_matches(' '))?,
            _ => return Err(type_mismatch("bpchar", d)),
        },
        oids::BYTEA => match d {
            Datum::Bytea(b) => put_bytes(out, b),
            _ => return Err(type_mismatch("bytea", d)),
        },
        oids::BIT | oids::VARBIT => match d {
            Datum::Bits(bits) => {
                put_bytes(out, bits.bytes());
                out.extend_from_slice(&bits.len().to_be_bytes());
            }
            _ => return Err(type_mismatch("bit string", d)),
        },
        oids::UUID => match d {
            Datum::Uuid(u) => out.extend_from_slice(u),
            _ => return Err(type_mismatch("uuid", d)),
        },
        oids::INET | oids::CIDR => match d {
            Datum::Inet(v) => v.sort_key(out),
            _ => return Err(type_mismatch("inet", d)),
        },
        oids::MACADDR => match d {
            Datum::MacAddr(v) => out.extend_from_slice(v),
            _ => return Err(type_mismatch("macaddr", d)),
        },
        oids::MACADDR8 => match d {
            Datum::MacAddr8(v) => out.extend_from_slice(v),
            _ => return Err(type_mismatch("macaddr8", d)),
        },
        oids::DATE => match d {
            Datum::Date(v) => put_i32(out, *v),
            _ => return Err(type_mismatch("date", d)),
        },
        oids::TIME => match d {
            Datum::Time(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("time", d)),
        },
        oids::TIMETZ => match d {
            Datum::TimeTz(t, zone) => {
                put_i64(out, t.saturating_add((*zone as i64) * 1_000_000));
                put_i32(out, *zone);
            }
            _ => return Err(type_mismatch("timetz", d)),
        },
        oids::TIMESTAMP => match d {
            Datum::Timestamp(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("timestamp", d)),
        },
        oids::TIMESTAMPTZ => match d {
            Datum::TimestampTz(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("timestamptz", d)),
        },
        oids::INTERVAL => match d {
            Datum::Interval(iv) => {
                out.extend_from_slice(&((iv.cmp_span() as u128) ^ SIGN128).to_be_bytes());
            }
            _ => return Err(type_mismatch("interval", d)),
        },
        oids::TSVECTOR => match d {
            Datum::TsVector(v) => v.key_body(out),
            _ => return Err(type_mismatch("tsvector", d)),
        },
        oids::TSQUERY => match d {
            Datum::TsQuery(q) => q.key_body(out),
            _ => return Err(type_mismatch("tsquery", d)),
        },
        oids::JSONB => match d {
            Datum::Jsonb(j) => put_jsonb(out, j, true),
            _ => return Err(type_mismatch("jsonb", d)),
        },
        oids::OID | oids::REGPROC | oids::REGPROCEDURE | oids::REGOPER | oids::REGOPERATOR | oids::REGCLASS
        | oids::REGTYPE | oids::REGROLE | oids::REGNAMESPACE | oids::REGCOLLATION | oids::REGCONFIG
        | oids::REGDICTIONARY | oids::XID | oids::CID => match d {
            Datum::Oid(v) => out.extend_from_slice(&v.to_be_bytes()),
            _ => return Err(type_mismatch("oid", d)),
        },
        oids::JSON | oids::XML | oids::POINT | oids::LSEG | oids::PATH | oids::BOX | oids::POLYGON | oids::LINE
        | oids::CIRCLE => return Err(unorderable(env, base)),
        oids::RECORD => {
            return Err(PgError::unimplemented("TYP-50", "using a record of unknown column types as a key"));
        }
        _ => {
            let info = match env.type_info(base) {
                Some(i) => i,
                None => return Err(PgError::internal(format!("cache lookup failed for type {base}"))),
            };
            if info.is_enum() {
                match d {
                    Datum::Text(label) => {
                        let order = enum_type::label_sort_order(env, base, label)?;
                        put_f32(out, order);
                    }
                    _ => return Err(type_mismatch("enum label", d)),
                }
            } else if info.is_array() {
                match d {
                    Datum::Array(a) => {
                        // An array column keeps the element type it stores. Fields of a record or
                        // composite compare by their declared type, whatever the array stores.
                        let elem = if declared_elems || a.elem == 0 { info.elem } else { a.elem };
                        put_array(env, a, elem, declared_elems, out)?;
                    }
                    _ => return Err(type_mismatch("array", d)),
                }
            } else if info.is_composite() {
                match d {
                    Datum::Record(fields) => put_record(env, base, fields, declared_elems, out)?,
                    _ => return Err(type_mismatch("record", d)),
                }
            } else if info.is_range() || info.is_multirange() {
                match d {
                    Datum::Range(r) => put_range(env, r, declared_elems, out)?,
                    Datum::Multirange(m) => {
                        for r in &m.ranges {
                            out.push(0x02);
                            put_range(env, r, declared_elems, out)?;
                        }
                        out.push(0x01);
                    }
                    _ => return Err(type_mismatch("range", d)),
                }
            } else if let Some(order) = env.type_order(base) {
                match d {
                    Datum::Text(value) => {
                        let key = order.key(env.database_text().ctype, value)?;
                        // citext sorts by the collation; its own bytes then tell unequal values apart.
                        if order == Order::Citext {
                            if let TextOrder::Icu(c) = env.text_order() {
                                put_bytes(out, &c.sort_key(&String::from_utf8_lossy(&key)));
                            }
                        }
                        encode_body(env, oids::BYTEA, &Datum::Bytea(key), declared_elems, out)?;
                    }
                    _ => return Err(type_mismatch("text", d)),
                }
            } else {
                return Err(PgError::unimplemented(
                    "TYP-50",
                    format!("index key encoding of type {}", info.name),
                ));
            }
        }
    }
    Ok(())
}

fn put_array(env: &dyn TypeEnv, a: &Array, elem: Oid, declared_elems: bool, out: &mut Vec<u8>) -> Result<()> {
    put_items(a, out, |item, out| encode_body(env, elem, item, declared_elems, out))
}

/// The items of an array, each written by `put`, then its dimensions.
fn put_items(a: &Array, out: &mut Vec<u8>, mut put: impl FnMut(&Datum, &mut Vec<u8>) -> Result<()>) -> Result<()> {
    for item in &a.items {
        out.push(0x02);
        if item.is_null() {
            out.push(0xFF);
        } else {
            out.push(0x80);
            put(item, out)?;
        }
    }
    out.push(0x01);
    out.push(a.dims.len().min(255) as u8);
    // PG array_cmp: all dimension lengths first, then all lower bounds.
    for (len, _) in &a.dims {
        put_i32(out, *len);
    }
    for (_, lb) in &a.dims {
        put_i32(out, *lb);
    }
    Ok(())
}

fn put_range(env: &dyn TypeEnv, r: &Range, declared_elems: bool, out: &mut Vec<u8>) -> Result<()> {
    let Some((lower, upper)) = &r.bounds else {
        out.push(0x00);
        return Ok(());
    };
    let info = range_info(env, r.type_oid)?;
    let subtype = info.subtype;
    out.push(0x01);
    // The bounds are ordered by the collation of the range type, whatever that of the column.
    with_collation(env, info.collation, |env| {
    match &lower.value {
        None => out.push(0x00),
        Some(v) => {
            out.push(0x01);
            encode_body(env, subtype, v, declared_elems, out)?;
            out.push(u8::from(!lower.inclusive));
        }
    }
    match &upper.value {
        None => out.push(0x02),
        Some(v) => {
            out.push(0x01);
            encode_body(env, subtype, v, declared_elems, out)?;
            out.push(u8::from(upper.inclusive));
        }
    }
        Ok(())
    })
}

fn put_record(
    env: &dyn TypeEnv,
    type_oid: Oid,
    value: &Record,
    declared_elems: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    // An attribute the value was made without counts as NULL, as in a comparison.
    for ((ty, collation), v) in crate::record_version::attributes_as(env, type_oid, value, |f| (f.type_id, f.collation))? {
        // Composite keys outside an anonymous record are persisted: their encoding must not change.
        with_collation(env, collation, |env| {
            encode_typed_value(env, &KeyColumn::asc(ty), v, declared_elems, out)
        })?;
    }
    Ok(())
}

const J_EMPTY_ARRAY: u8 = 0x00;
const J_NULL: u8 = 0x10;
const J_STRING: u8 = 0x20;
const J_NUMBER: u8 = 0x30;
const J_BOOL: u8 = 0x40;
const J_ARRAY: u8 = 0x50;
const J_OBJECT: u8 = 0x60;

fn put_jsonb(out: &mut Vec<u8>, j: &Jsonb, top: bool) {
    match j {
        Jsonb::Null => out.push(J_NULL),
        Jsonb::String(s) => {
            out.push(J_STRING);
            put_bytes(out, s.as_bytes());
        }
        Jsonb::Number(n) => {
            out.push(J_NUMBER);
            put_numeric(out, n);
        }
        Jsonb::Bool(b) => {
            out.push(J_BOOL);
            out.push(*b as u8);
        }
        Jsonb::Array(items) => {
            out.push(if top && items.is_empty() { J_EMPTY_ARRAY } else { J_ARRAY });
            out.extend_from_slice(&(items.len() as u32).to_be_bytes());
            for it in items {
                put_jsonb(out, it, false);
            }
        }
        Jsonb::Object(pairs) => {
            out.push(J_OBJECT);
            out.extend_from_slice(&(pairs.len() as u32).to_be_bytes());
            for (k, v) in pairs {
                put_bytes(out, k.as_bytes());
                put_jsonb(out, v, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::cmp_sort;
    use crate::datum::Interval;
    use crate::numeric::bigdecimal::BigDecimal;
    use pgarbor_common::SqlState;
    use proptest::prelude::*;
    use std::cmp::Ordering;

    #[test]
    fn ordinary_array_key_keeps_runtime_element_encoding() {
        let array = Datum::array(Array::from_vec(oids::TEXT, vec![Datum::text("x ")]));
        let declared = enc(TypeId::of(oids::BPCHAR_ARRAY), &array, false, false);
        assert_eq!(declared, enc(TypeId::of(oids::TEXT_ARRAY), &array, false, false));
        let unpadded = Datum::array(Array::from_vec(oids::TEXT, vec![Datum::text("x")]));
        assert_ne!(declared, enc(TypeId::of(oids::BPCHAR_ARRAY), &unpadded, false, false));
    }

    #[test]
    fn array_without_an_element_oid_uses_the_column_element_type() {
        let array = |elem| Datum::array(Array::from_vec(elem, vec![Datum::Int4(1)]));
        let ty = TypeId::of(oids::INT4_ARRAY);
        assert_eq!(enc(ty, &array(0), false, false), enc(ty, &array(oids::INT4), false, false));
    }

    #[test]
    fn shaped_record_array_key_uses_declared_element_comparison() {
        let ty = anon_record::record_type(env(), [TypeId::of(oids::BPCHAR_ARRAY)]).unwrap();
        let key = |value: &str| {
            let array = Array::from_vec(oids::TEXT, vec![Datum::text(value)]);
            encode_key_vec(env(), &[KeyColumn::asc(ty)], &[Datum::record(vec![Datum::array(array)])]).unwrap()
        };
        assert_eq!(key("x "), key("x"));
    }

    #[test]
    fn record_of_another_width_than_its_descriptor_has_no_shape() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::INT4]).unwrap();
        for fields in [vec![Datum::Int4(1)], vec![Datum::Int4(1); 3]] {
            let err = encode_value(env(), &KeyColumn::asc(ty), &Datum::record(fields), &mut Vec::new()).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        }
    }

    #[test]
    fn hash_key_falls_back_for_mismatched_anonymous_records() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::INT4]).unwrap();
        let cols = [KeyColumn::asc(ty)];
        assert!(has_record_key(env(), &cols));
        assert!(!has_record_key(env(), &[KeyColumn::asc(TypeId::INT4)]));
        // Matching shape encodes normally.
        let matching = Datum::record(vec![Datum::Int4(1), Datum::Int4(2)]);
        assert_eq!(
            try_encode_hash_key_vec(env(), &cols, std::slice::from_ref(&matching)).unwrap(),
            Some(encode_key_vec(env(), &cols, std::slice::from_ref(&matching)).unwrap()),
        );
        // Wrong column count or dissimilar field type falls back to pairwise comparison.
        for val in [
            Datum::record(vec![Datum::Int4(1)]),
            Datum::record(vec![Datum::Int4(1), Datum::Int8(2)]),
            Datum::record(vec![Datum::Int4(1), Datum::text("x")]),
        ] {
            assert_eq!(try_encode_hash_key_vec(env(), &cols, &[val]).unwrap(), None);
        }
        // Unshaped record falls back too.
        let unshaped = [KeyColumn::asc(TypeId::RECORD)];
        assert!(has_record_key(env(), &unshaped));
        assert_eq!(try_encode_hash_key_vec(env(), &unshaped, &[matching]).unwrap(), None);
        // Missing comparison function (42883) still propagates as an error.
        let with_json = [KeyColumn::asc(anon_record::record_type(env(), [TypeId::INT4, TypeId::of(oids::JSON)]).unwrap())];
        let err = try_encode_hash_key_vec(env(), &with_json, &[Datum::record(vec![Datum::Int4(1), Datum::Null])]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);
    }

    #[test]
    fn shaped_record_rejects_incompatible_fields_without_appending_a_partial_key() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::INT4]).unwrap();
        let mut out = vec![42];
        for fields in [vec![Datum::Int4(1)], vec![Datum::Int4(1), Datum::Int8(2)]] {
            assert!(encode_value(env(), &KeyColumn::asc(ty), &Datum::record(fields), &mut out).is_err());
            assert_eq!(out, [42]);
        }
    }

    #[test]
    fn shaped_record_needs_a_comparison_for_a_null_column_too() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::of(oids::JSON)]).unwrap();
        let mut out = vec![42];
        let value = Datum::record(vec![Datum::Int4(1), Datum::Null]);
        let err = encode_value(env(), &KeyColumn::asc(ty), &value, &mut out).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(out, [42]);
    }

    fn env() -> &'static dyn TypeEnv {
        registry::builtin_env()
    }

    fn enc(ty: TypeId, d: &Datum, desc: bool, nf: bool) -> Vec<u8> {
        let col = KeyColumn { ty, desc, nulls_first: nf, collation: 0 };
        encode_key_vec(env(), &[col], std::slice::from_ref(d)).unwrap()
    }

    fn num(s: &str) -> Datum {
        Datum::Numeric(Numeric::from_decimal(s.parse::<BigDecimal>().unwrap()))
    }

    fn check_pair(ty: TypeId, a: &Datum, b: &Datum) {
        for &(desc, nf) in &[(false, false), (false, true), (true, false), (true, true)] {
            let want = cmp_sort(env(), ty, a, b, desc, nf).unwrap();
            let ea = enc(ty, a, desc, nf);
            let eb = enc(ty, b, desc, nf);
            assert_eq!(ea.cmp(&eb), want, "{a:?} vs {b:?} desc={desc} nf={nf}");
        }
        let want = cmp_sort(env(), ty, a, b, false, false).unwrap();
        assert_eq!(enc(ty, a, false, false) == enc(ty, b, false, false), want == Ordering::Equal);
    }

    #[test]
    fn acceptance_basics() {
        assert_eq!(enc(TypeId::INT4, &Datum::Int4(-1), false, false), vec![0x80, 0x7f, 0xff, 0xff, 0xff]);
        assert_eq!(enc(TypeId::INT4, &Datum::Null, false, false), vec![0xFF]);
        assert_eq!(enc(TypeId::INT4, &Datum::Null, false, true), vec![0x00]);
        assert_eq!(enc(TypeId::NUMERIC, &num("1.0"), false, false), enc(TypeId::NUMERIC, &num("1.00"), false, false));
        assert_eq!(enc(TypeId::NUMERIC, &num("100"), false, false), enc(TypeId::NUMERIC, &num("1E+2"), false, false));
        let a = enc(TypeId::TEXT, &Datum::text("a"), false, false);
        let a0 = enc(TypeId::TEXT, &Datum::text("a\0"), false, false);
        let ab = enc(TypeId::TEXT, &Datum::text("ab"), false, false);
        assert!(a < a0 && a0 < ab);
        let lo = enc(TypeId::INT4, &Datum::Int4(1), true, false);
        let hi = enc(TypeId::INT4, &Datum::Int4(2), true, false);
        assert!(hi < lo);
    }

    #[test]
    fn equal_values_encode_equal() {
        let f = |v: f64| enc(TypeId::FLOAT8, &Datum::Float8(v), false, false);
        assert_eq!(f(-0.0), f(0.0));
        assert_eq!(f(f64::NAN), f(-f64::NAN));
        assert!(f(f64::INFINITY) < f(f64::NAN));
        let iv = |m, d| enc(TypeId::INTERVAL, &Datum::Interval(Interval::new(m, d, 0)), false, false);
        assert_eq!(iv(1, 0), iv(0, 30));
        let bp = |s: &str| enc(TypeId::BPCHAR, &Datum::text(s), false, false);
        assert_eq!(bp("a "), bp("a"));
    }

    #[test]
    fn numeric_order() {
        let vals = ["-Infinity", "-100.5", "-1", "-0.01", "0", "0.001", "0.5", "1", "1.5", "10", "123456", "Infinity", "NaN"];
        let mk = |s: &str| match s {
            "-Infinity" => Datum::Numeric(Numeric::NegInf),
            "Infinity" => Datum::Numeric(Numeric::PosInf),
            "NaN" => Datum::Numeric(Numeric::NaN),
            _ => num(s),
        };
        let encs: Vec<Vec<u8>> = vals.iter().map(|s| enc(TypeId::NUMERIC, &mk(s), false, false)).collect();
        for w in encs.windows(2) {
            assert!(w[0] < w[1]);
        }
    }

    #[test]
    fn reproducing_columns_read_their_values_back() {
        let values = [
            (oids::BOOL, vec![Datum::Bool(true), Datum::Bool(false)]),
            (oids::INT2, vec![Datum::Int2(i16::MIN), Datum::Int2(-1), Datum::Int2(i16::MAX)]),
            (oids::INT4, vec![Datum::Int4(i32::MIN), Datum::Int4(0), Datum::Int4(7)]),
            (oids::INT8, vec![Datum::Int8(i64::MIN), Datum::Int8(-9), Datum::Int8(i64::MAX)]),
            (oids::OID, vec![Datum::Oid(0), Datum::Oid(u32::MAX)]),
            (oids::CHAR, vec![Datum::Char(0), Datum::Char(255)]),
            (oids::TEXT, vec![Datum::Text(String::new()), Datum::Text("a\u{0}b".into()), Datum::Text("\u{ff}z ".into())]),
            (oids::BYTEA, vec![Datum::Bytea(vec![0, 1, 0xFF, 0]), Datum::Bytea(Vec::new())]),
            (oids::UUID, vec![Datum::Uuid([0xA5; 16])]),
            (oids::DATE, vec![Datum::Date(-1), Datum::Date(i32::MAX)]),
            (oids::TIME, vec![Datum::Time(86_400_000_000)]),
            (oids::TIMESTAMP, vec![Datum::Timestamp(-5)]),
            (oids::TIMESTAMPTZ, vec![Datum::TimestampTz(5)]),
        ];
        for (oid, datums) in values {
            for (desc, nulls_first) in [(false, false), (true, true), (true, false), (false, true)] {
                let col = KeyColumn { ty: TypeId::of(oid), desc, nulls_first, collation: 0 };
                assert!(reproduces(env(), &col));
                for value in datums.iter().chain([&Datum::Null]) {
                    let mut key = enc(col.ty, value, desc, nulls_first);
                    key.push(0x5A);
                    let mut rest = key.as_slice();
                    assert_eq!(&decode_value(env(), &col, &mut rest).unwrap(), value);
                    assert_eq!(rest, [0x5A], "{oid} {value:?}");
                }
            }
        }
        for oid in [oids::NUMERIC, oids::FLOAT8, oids::BPCHAR, oids::INTERVAL, oids::JSONB, oids::TIMETZ] {
            assert!(!reproduces(env(), &KeyColumn::asc(TypeId::of(oid))));
        }
        assert!(!reproduces(env(), &KeyColumn::asc(TypeId::of(oids::TEXT)).collated(16500)));
    }

    #[test]
    fn a_damaged_key_is_reported() {
        let col = KeyColumn::asc(TypeId::of(oids::INT4));
        for bytes in [&[][..], &[0x80, 1, 2][..], &[0x33, 0, 0, 0, 0][..]] {
            let mut rest = bytes;
            assert_eq!(decode_value(env(), &col, &mut rest).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);
        }
    }

    #[test]
    fn unorderable_json() {
        let col = KeyColumn::asc(TypeId::JSON);
        let e = encode_key_vec(env(), &[col], &[Datum::Json("1".into())]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "could not identify an ordering operator for type json");
    }

    #[test]
    fn prefix_keys() {
        let cols = [KeyColumn::asc(TypeId::INT4), KeyColumn::desc(TypeId::TEXT)];
        let full = encode_key_vec(env(), &cols, &[Datum::Int4(1), Datum::text("x")]).unwrap();
        let pre = encode_key_vec(env(), &cols, &[Datum::Int4(1)]).unwrap();
        assert!(full.starts_with(&pre));
        assert!(encode_key_vec(env(), &cols[..1], &[Datum::Int4(1), Datum::Int4(2)]).is_err());
    }

    fn arb_f64() -> impl Strategy<Value = f64> {
        prop_oneof![
            any::<f64>(),
            Just(0.0),
            Just(-0.0),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            (-5i32..5).prop_map(|v| v as f64),
        ]
    }

    fn nullable(s: impl Strategy<Value = Datum> + 'static) -> impl Strategy<Value = Datum> {
        prop_oneof![1 => Just(Datum::Null), 9 => s]
    }

    proptest! {
        #[test]
        fn ints(a in nullable(any::<i32>().prop_map(Datum::Int4)), b in nullable(any::<i32>().prop_map(Datum::Int4))) {
            check_pair(TypeId::INT4, &a, &b);
        }

        #[test]
        fn int8s(a in nullable(any::<i64>().prop_map(Datum::Int8)), b in nullable(any::<i64>().prop_map(Datum::Int8))) {
            check_pair(TypeId::INT8, &a, &b);
        }

        #[test]
        fn floats(a in nullable(arb_f64().prop_map(Datum::Float8)), b in nullable(arb_f64().prop_map(Datum::Float8))) {
            check_pair(TypeId::FLOAT8, &a, &b);
        }

        #[test]
        fn numerics(
            ma in -100000i64..100000, sa in 0i64..6,
            mb in -100000i64..100000, sb in 0i64..6,
        ) {
            let mk = |m: i64, s: i64| Datum::Numeric(Numeric::from_decimal(BigDecimal::from(m).with_scale(s)));
            check_pair(TypeId::NUMERIC, &mk(ma, sa), &mk(mb, sb));
        }

        #[test]
        fn texts(
            a in prop::collection::vec(prop::sample::select(vec!['a', 'b', '\0', 'é', '\u{1F600}']), 0..5),
            b in prop::collection::vec(prop::sample::select(vec!['a', 'b', '\0', 'é', '\u{1F600}']), 0..5),
        ) {
            let a = Datum::Text(a.into_iter().collect());
            let b = Datum::Text(b.into_iter().collect());
            check_pair(TypeId::TEXT, &a, &b);
        }

        #[test]
        fn timestamps(a in any::<i64>(), b in any::<i64>()) {
            check_pair(TypeId::TIMESTAMP, &Datum::Timestamp(a), &Datum::Timestamp(b));
            check_pair(TypeId::TIMESTAMPTZ, &Datum::TimestampTz(a), &Datum::TimestampTz(b));
        }

        #[test]
        fn intervals(
            a in (-1000i32..1000, -1000i32..1000, -1_000_000_000_000i64..1_000_000_000_000),
            b in (-1000i32..1000, -1000i32..1000, -1_000_000_000_000i64..1_000_000_000_000),
        ) {
            check_pair(
                TypeId::INTERVAL,
                &Datum::Interval(Interval::new(a.0, a.1, a.2)),
                &Datum::Interval(Interval::new(b.0, b.1, b.2)),
            );
        }

        #[test]
        fn int_arrays(
            a in prop::collection::vec(prop::option::of(-3i32..3), 0..4),
            b in prop::collection::vec(prop::option::of(-3i32..3), 0..4),
        ) {
            let mk = |v: Vec<Option<i32>>| {
                Datum::array(Array::from_vec(
                    oids::INT4,
                    v.into_iter().map(|x| x.map(Datum::Int4).unwrap_or(Datum::Null)).collect(),
                ))
            };
            check_pair(TypeId::INT4_ARRAY, &mk(a), &mk(b));
        }
    }
}
