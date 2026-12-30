//! Hashing, opclass predicates, fallible sorting, and PG hash functions for `compare`.
use super::{
    classify, composite_pairs, infer_kind, json_err, kind_for_value, kind_of, trim_pad,
    unknown_hash_err, unsupported_err, Kind,
};
use crate::anon_record;
use crate::context::TypeEnv;
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::json::Jsonb;
use crate::keycodec;
use crate::names;
use crate::numeric::Numeric;
use crate::oids;
use crate::range;
use crate::registry;
use crate::text::collate::{indeterminate, with_collation, TextOrder};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::Hasher;

// ---------------------------------------------------------------------------------------------
// Hashing (consistent with equality, not PG-valued)
// ---------------------------------------------------------------------------------------------

fn hash_f64(v: f64, state: &mut dyn Hasher) {
    let bits = if v.is_nan() {
        0x7ff8_0000_0000_0000u64
    } else if v == 0.0 {
        0u64
    } else {
        v.to_bits()
    };
    state.write_u64(bits);
}

fn hash_numeric(n: &Numeric, state: &mut dyn Hasher) {
    match n {
        Numeric::NaN => state.write_u8(1),
        Numeric::PosInf => state.write_u8(2),
        Numeric::NegInf => state.write_u8(3),
        Numeric::Finite(d) => {
            state.write_u8(0);
            if bigdecimal::Zero::is_zero(d) {
                state.write_u8(0);
            } else {
                let norm = d.normalized();
                let (bi, exp) = norm.as_bigint_and_exponent();
                state.write_u8(1);
                state.write(&bi.to_signed_bytes_le());
                state.write_i64(exp);
            }
        }
    }
}

fn hash_str(s: &str, state: &mut dyn Hasher) {
    state.write(s.as_bytes());
    state.write_u8(0xff);
}

/// Strings that are equal in the text order of `env` hash the same.
fn hash_collated(env: &dyn TypeEnv, s: &str, state: &mut dyn Hasher) -> Result<()> {
    match env.text_order() {
        TextOrder::Icu(c) if !c.deterministic => state.write(&c.sort_key(s)),
        TextOrder::Icu(_) | TextOrder::CodePoint | TextOrder::Bytes(_) => hash_str(s, state),
        TextOrder::Indeterminate => return Err(indeterminate("hashing")),
    }
    Ok(())
}

fn hash_jsonb(j: &Jsonb, state: &mut dyn Hasher) {
    match j {
        Jsonb::Null => state.write_u8(0),
        Jsonb::Bool(b) => {
            state.write_u8(1);
            state.write_u8(*b as u8);
        }
        Jsonb::Number(n) => {
            state.write_u8(2);
            hash_numeric(n, state);
        }
        Jsonb::String(s) => {
            state.write_u8(3);
            hash_str(s, state);
        }
        Jsonb::Array(v) => {
            state.write_u8(4);
            state.write_usize(v.len());
            for e in v {
                hash_jsonb(e, state);
            }
        }
        Jsonb::Object(kv) => {
            state.write_u8(5);
            state.write_usize(kv.len());
            for (k, v) in kv {
                hash_str(k, state);
                hash_jsonb(v, state);
            }
        }
    }
}

fn hash_nullable(env: &dyn TypeEnv, kind: &Kind, d: &Datum, state: &mut dyn Hasher) -> Result<()> {
    if d.is_null() {
        state.write_u8(0);
        return Ok(());
    }
    state.write_u8(1);
    hash_kind(env, kind, d, state)
}

fn hash_kind(env: &dyn TypeEnv, kind: &Kind, d: &Datum, state: &mut dyn Hasher) -> Result<()> {
    match kind {
        Kind::Json => return Err(json_err(true)),
        Kind::Extension(order) => {
            let Datum::Text(value) = d else {
                return Err(PgError::internal("value of an extension type is not text"));
            };
            state.write(&order.key(env.database_text().ctype, value)?);
            return Ok(());
        }
        Kind::Unsupported(name) => return Err(unsupported_err(name)),
        Kind::Unknown => return Err(unknown_hash_err()),
        _ => {}
    }
    match d {
        Datum::Null => state.write_u8(0),
        Datum::Bool(v) => state.write_u8(*v as u8),
        Datum::Int2(v) => state.write_i64(*v as i64),
        Datum::Int4(v) => state.write_i64(*v as i64),
        Datum::Int8(v) => state.write_i64(*v),
        Datum::Float4(v) => hash_f64(*v as f64, state),
        Datum::Float8(v) => hash_f64(*v, state),
        Datum::Numeric(n) => hash_numeric(n, state),
        Datum::Text(s) => match kind {
            Kind::Bpchar => hash_collated(env, trim_pad(s), state)?,
            Kind::Enum(_) => hash_str(s, state),
            _ => hash_collated(env, s, state)?,
        },
        Datum::Bytea(b) => {
            state.write(b);
            state.write_u8(0xff);
        }
        Datum::Bits(bits) => {
            state.write_u32(bits.len());
            state.write(bits.bytes());
        }
        Datum::TsVector(v) => state.write(&v.send()),
        Datum::TsQuery(q) => state.write(&q.send()),
        // No geometric type has a default equality operator, so no hash lookup can depend on this.
        Datum::Geo(_) => {}
        Datum::Uuid(u) => state.write(u),
        Datum::Inet(v) => state.write(&crate::network::inet_hash_bytes(v)),
        Datum::MacAddr(v) => state.write(v),
        Datum::MacAddr8(v) => state.write(v),
        Datum::Date(v) => state.write_i32(*v),
        Datum::Time(v) => state.write_i64(*v),
        Datum::TimeTz(t, z) => {
            state.write_i64(*t);
            state.write_i32(*z);
        }
        Datum::Timestamp(v) | Datum::TimestampTz(v) => state.write_i64(*v),
        Datum::Interval(i) => state.write_i128(i.cmp_span()),
        Datum::Json(_) => return Err(json_err(true)),
        Datum::Jsonb(j) => hash_jsonb(j, state),
        Datum::Array(a) => {
            let elem = match kind {
                Kind::Array(k) => k.as_ref(),
                _ => return Err(type_mismatch(kind.name(), d)),
            };
            if matches!(elem, Kind::Json) {
                return Err(json_err(true));
            }
            state.write_usize(a.items.len());
            state.write_usize(a.dims.len());
            for (len, lb) in &a.dims {
                state.write_i32(*len);
                state.write_i32(*lb);
            }
            for it in &a.items {
                hash_nullable(env, elem, it, state)?;
            }
        }
        Datum::Oid(v) => state.write_u32(*v),
        Datum::Char(v) => state.write_u8(*v),
        Datum::Record(vals) => match kind {
            Kind::Composite(oid) => {
                let pairs = composite_pairs(env, *oid, vals)?;
                state.write_usize(pairs.len());
                for ((toid, collation), v) in pairs {
                    let k = classify(env, toid)?;
                    with_collation(env, collation, |env| hash_nullable(env, &k, v, state))?;
                }
            }
            Kind::Row(kinds) if kinds.len() == vals.len() => {
                state.write_usize(vals.len());
                for (k, v) in kinds.iter().zip(vals) {
                    hash_nullable(env, k, v, state)?;
                }
            }
            Kind::Record | Kind::Row(_) => {
                state.write_usize(vals.len());
                for v in vals {
                    if v.is_null() {
                        state.write_u8(0);
                    } else {
                        let k = infer_kind(env, v)?;
                        hash_nullable(env, &k, v, state)?;
                    }
                }
            }
            _ => return Err(type_mismatch(kind.name(), d)),
        },
        Datum::Range(r) => hash_range(env, r, state)?,
        Datum::Multirange(m) => {
            state.write_usize(m.ranges.len());
            for r in &m.ranges {
                hash_range(env, r, state)?;
            }
        }
    }
    Ok(())
}

fn hash_range(env: &dyn TypeEnv, r: &range::Range, state: &mut dyn Hasher) -> Result<()> {
    let Some((lower, upper)) = &r.bounds else {
        state.write_u8(0);
        return Ok(());
    };
    let kind = classify(env, range::range_info(env, r.type_oid)?.subtype)?;
    for bound in [lower, upper] {
        state.write_u8(1 + u8::from(bound.inclusive));
        hash_nullable(env, &kind, bound.value.as_ref().unwrap_or(&Datum::Null), state)?;
    }
    Ok(())
}

/// Feed a hash of `d` (type `ty`) consistent with `not_distinct` equality into `state`.
// CONTRACT
pub fn hash_datum(env: &dyn TypeEnv, ty: TypeId, d: &Datum, state: &mut dyn Hasher) -> Result<()> {
    if d.is_null() {
        state.write_u8(0);
        return Ok(());
    }
    let kind = kind_for_value(env, ty, d)?;
    state.write_u8(1);
    hash_kind(env, &kind, d, state)
}

fn kind_orderable(env: &dyn TypeEnv, kind: &Kind) -> Result<bool> {
    Ok(match kind {
        Kind::Json | Kind::AclItem | Kind::Unsupported(_) => false,
        Kind::Array(k) => kind_orderable(env, k)?,
        Kind::Composite(oid) => {
            let fields = env
                .composite_fields(*oid)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for composite type {oid}")))?;
            for f in fields.iter().filter(|f| !f.dropped) {
                let k = classify(env, f.type_id.oid)?;
                if !kind_orderable(env, &k)? {
                    return Ok(false);
                }
            }
            true
        }
        _ => true,
    })
}

/// Whether PG finds a default equality operator for type `oid` (the type cache's `eq_opr`).
pub fn has_equality(env: &dyn TypeEnv, oid: Oid) -> bool {
    keycodec::has_comparison(env, oid, true, &mut HashSet::new())
}

/// Whether PG finds a default btree comparison for type `oid` (the type cache's `cmp_proc`).
pub fn has_default_comparison(env: &dyn TypeEnv, oid: Oid) -> bool {
    keycodec::has_comparison(env, oid, false, &mut HashSet::new())
}

/// The 42883 that `array_eq` and `record_eq` (`eq`), or `array_cmp` and `record_cmp`, raise before
/// they look at any value of an element or column of type `oid`. A type cache lookup: `xid` passes an
/// ordering here only through the key order of the engine's own grouping.
pub fn require_comparable(env: &dyn TypeEnv, oid: Oid, eq: bool) -> Result<()> {
    if has_equality(env, oid) {
        return Ok(());
    }
    let what = if eq { "an equality operator" } else { "a comparison function" };
    Err(PgError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("could not identify {what} for type {}", names::display_name(env, oid)),
    ))
}

/// True if values of `ty` can be ordered (default btree opclass exists: false for json, xml, point...).
// CONTRACT
pub fn is_orderable(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    // PG has no default btree operator class for xid or cid (only equality and hashing), although
    // they are compared as unsigned integers here.
    if matches!(ty.oid, oids::XID | oids::CID) {
        return Ok(false);
    }
    let kind = kind_of(env, ty)?;
    kind_orderable(env, &kind)
}

/// Whether equal values of `ty` have equal keys, so that they can be matched by hashing. Not so for cube,
/// for which PostgreSQL has no hash operator class: a NaN coordinate equals every number.
pub fn has_equality_key(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    kind_has_keys(env, &kind_of(env, ty)?, &mut HashSet::new())
}

/// Whether PostgreSQL finds a hash function for `ty` (the type cache's `hash_proc`), so that a plan can
/// match its values by hashing. Several types that can be sorted have none. An anonymous record is not
/// known to have one before its fields are seen.
pub fn is_hashable(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    hash_function(env, ty.oid)
}

fn hash_function(env: &dyn TypeEnv, oid: Oid) -> Result<bool> {
    if oid == oids::RECORD || crate::array::funcs::lacks_hash_opclass(oid) {
        return Ok(false);
    }
    Ok(match classify(env, oid)? {
        Kind::Unsupported(_) | Kind::Unknown => false,
        Kind::Extension(order) => order.has_sort_key(),
        kind => {
            let info = registry::type_info(env, oid)?;
            if info.is_domain() {
                return hash_function(env, info.basetype);
            }
            match kind {
                Kind::Array(_) => hash_function(env, info.elem)?,
                Kind::Composite(_) => {
                    for f in env.composite_fields(oid).unwrap_or_default().iter().filter(|f| !f.dropped) {
                        if !hash_function(env, f.type_id.oid)? {
                            return Ok(false);
                        }
                    }
                    true
                }
                Kind::Range => range::range_subtype_of(env, oid).map_or(Ok(true), |subtype| hash_function(env, subtype))?,
                _ => true,
            }
        }
    })
}

/// The 42883 of `hash_record` for an anonymous record, or an array of them, with a field that has no hash
/// function.
pub fn check_record_hash(env: &dyn TypeEnv, ty: TypeId) -> Result<()> {
    if ty.oid == oids::RECORD_ARRAY {
        return check_record_hash(env, anon_record::element_type(ty, oids::RECORD));
    }
    for field in anon_record::field_types(env, ty).iter().flat_map(|fields| fields.iter()) {
        if matches!(field.oid, oids::RECORD | oids::RECORD_ARRAY) {
            check_record_hash(env, *field)?;
        } else if !is_hashable(env, *field)? {
            let message = crate::array::funcs::missing_hash_function(&names::display_name(env, field.oid), false);
            return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, message));
        }
    }
    Ok(())
}

/// Whether `ty` has equality and hashing but no ordering (`aclitem` and arrays of it), so that it
/// can only be grouped by hashing.
pub fn is_hash_only(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    // As in `is_orderable`: these are compared as integers here, but PostgreSQL can only hash them.
    if matches!(ty.oid, oids::XID | oids::CID) {
        return Ok(true);
    }
    let mut kind = kind_of(env, ty)?;
    while let Kind::Array(elem) = kind {
        kind = *elem;
    }
    Ok(matches!(kind, Kind::AclItem))
}

/// `seen` holds the composite types already walked: nested types can share their members along exponentially many paths.
fn kind_has_keys(env: &dyn TypeEnv, kind: &Kind, seen: &mut HashSet<Oid>) -> Result<bool> {
    Ok(match kind {
        Kind::Extension(order) => order.has_sort_key(),
        Kind::Array(k) => kind_has_keys(env, k, seen)?,
        Kind::Row(fields) => {
            for field in fields {
                if !kind_has_keys(env, field, seen)? {
                    return Ok(false);
                }
            }
            true
        }
        // The first type without a key ends the whole walk, so one seen before has keys.
        Kind::Composite(oid) if !seen.insert(*oid) => true,
        Kind::Composite(oid) => {
            for f in env.composite_fields(*oid).unwrap_or_default().iter().filter(|f| !f.dropped) {
                if !kind_has_keys(env, &classify(env, f.type_id.oid)?, seen)? {
                    return Ok(false);
                }
            }
            true
        }
        // Ranges and records name the types of their values themselves, so nothing is known of them here.
        _ => true,
    })
}

/// Stable sort that ends at the first comparison error and, unlike `sort_by`, never panics when `cmp`
/// contradicts itself, as a user's comparison function may.
pub fn try_sort_by<T>(items: &mut [T], mut cmp: impl FnMut(&T, &T) -> Result<Ordering>) -> Result<()> {
    let n = items.len();
    // `order[i]` is where the item for position `i` is now.
    let mut order: Vec<usize> = (0..n).collect();
    let mut merged = order.clone();
    let mut width = 1;
    while width < n {
        for start in (0..n).step_by(2 * width) {
            let middle = (start + width).min(n);
            let end = (middle + width).min(n);
            let (mut left, mut right) = (start, middle);
            for slot in &mut merged[start..end] {
                let from_left = right == end
                    || (left < middle && cmp(&items[order[left]], &items[order[right]])? != Ordering::Greater);
                let from = if from_left { &mut left } else { &mut right };
                *slot = order[*from];
                *from += 1;
            }
        }
        std::mem::swap(&mut order, &mut merged);
        width *= 2;
    }
    for first in 0..n {
        let mut at = first;
        while order[at] != first {
            let from = order[at];
            items.swap(at, from);
            order[at] = at;
            at = from;
        }
        order[at] = at;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// PostgreSQL hash functions (src/common/hashfn.c, Bob Jenkins lookup3)
// ---------------------------------------------------------------------------------------------

#[inline]
fn jmix(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    a = a.wrapping_sub(c);
    a ^= c.rotate_left(4);
    c = c.wrapping_add(b);
    b = b.wrapping_sub(a);
    b ^= a.rotate_left(6);
    a = a.wrapping_add(c);
    c = c.wrapping_sub(b);
    c ^= b.rotate_left(8);
    b = b.wrapping_add(a);
    a = a.wrapping_sub(c);
    a ^= c.rotate_left(16);
    c = c.wrapping_add(b);
    b = b.wrapping_sub(a);
    b ^= a.rotate_left(19);
    a = a.wrapping_add(c);
    c = c.wrapping_sub(b);
    c ^= b.rotate_left(4);
    b = b.wrapping_add(a);
    (a, b, c)
}

#[inline]
fn jfinal(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    c ^= b;
    c = c.wrapping_sub(b.rotate_left(14));
    a ^= c;
    a = a.wrapping_sub(c.rotate_left(11));
    b ^= a;
    b = b.wrapping_sub(a.rotate_left(25));
    c ^= b;
    c = c.wrapping_sub(b.rotate_left(16));
    a ^= c;
    a = a.wrapping_sub(c.rotate_left(4));
    b ^= a;
    b = b.wrapping_sub(a.rotate_left(14));
    c ^= b;
    c = c.wrapping_sub(b.rotate_left(24));
    (a, b, c)
}

/// Shared body of `hash_bytes` / `hash_bytes_extended`; returns the final (b, c). Seed 0 = no seed.
fn hash_bytes_core(k: &[u8], seed: u64) -> (u32, u32) {
    let len = k.len() as u32;
    let init = 0x9e37_79b9u32.wrapping_add(len).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        let m = jmix(a, b, c);
        a = m.0;
        b = m.1;
        c = m.2;
    }
    let mut chunks = k.chunks_exact(12);
    for ch in &mut chunks {
        a = a.wrapping_add(u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]));
        b = b.wrapping_add(u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]));
        c = c.wrapping_add(u32::from_le_bytes([ch[8], ch[9], ch[10], ch[11]]));
        let m = jmix(a, b, c);
        a = m.0;
        b = m.1;
        c = m.2;
    }
    // Tail: the lowest byte of c is reserved for the length.
    for (i, &byte) in chunks.remainder().iter().enumerate() {
        let v = byte as u32;
        if i < 4 {
            a = a.wrapping_add(v << (8 * i));
        } else if i < 8 {
            b = b.wrapping_add(v << (8 * (i - 4)));
        } else {
            c = c.wrapping_add(v << (8 * (i - 8) + 8));
        }
    }
    let f = jfinal(a, b, c);
    (f.1, f.2)
}

fn hash_u32_core(v: u32, seed: u64) -> (u32, u32) {
    let init = 0x9e37_79b9u32.wrapping_add(4).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        let m = jmix(a, b, c);
        a = m.0;
        b = m.1;
        c = m.2;
    }
    a = a.wrapping_add(v);
    let f = jfinal(a, b, c);
    (f.1, f.2)
}

pub(crate) fn hash_bytes_u32(k: &[u8]) -> u32 {
    hash_bytes_core(k, 0).1
}

pub(crate) fn hash_bytes_u64(k: &[u8], seed: u64) -> u64 {
    let (b, c) = hash_bytes_core(k, seed);
    ((b as u64) << 32) | c as u64
}

pub(crate) fn hash_u32_raw(v: u32) -> u32 {
    hash_u32_core(v, 0).1
}

pub(crate) fn hash_u32_ext_raw(v: u32, seed: u64) -> u64 {
    let (b, c) = hash_u32_core(v, seed);
    ((b as u64) << 32) | c as u64
}

/// PG `hash_bytes_uint32(v)` (Bob Jenkins lookup3 as in `src/common/hashfn.c`) as i32 bits.
// CONTRACT
pub fn pg_hash_uint32(v: u32) -> Result<u32> {
    Ok(hash_u32_raw(v))
}

/// PG `hash_bytes(k, len)`.
// CONTRACT
pub fn pg_hash_bytes(k: &[u8]) -> Result<u32> {
    Ok(hash_bytes_u32(k))
}

/// PG `hash_bytes_uint32_extended(v, seed)`.
// CONTRACT
pub fn pg_hash_uint32_extended(v: u32, seed: u64) -> Result<u64> {
    Ok(hash_u32_ext_raw(v, seed))
}

/// PG `hash_bytes_extended(k, len, seed)`.
// CONTRACT
pub fn pg_hash_bytes_extended(k: &[u8], seed: u64) -> Result<u64> {
    Ok(hash_bytes_u64(k, seed))
}
