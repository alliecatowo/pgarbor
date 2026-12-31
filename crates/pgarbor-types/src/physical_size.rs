//! Value payload and tuple-header size calculations (part of [`super`]).

use super::{align_up, max_align, shape, tuple_size_untoasted, MAX_SHORT, TUPLE_HEADER};
use crate::anon_record::infer_field_type;
use crate::context::TypeEnv;
use crate::datum::{Datum, TypeId};
use crate::geometry::Geo;
use crate::json::Jsonb;
use crate::numeric::Numeric;
use crate::oids;
use crate::range::Range;
use crate::tsearch::query::Node;
use pgarbor_common::{Oid, PgError, Result};

/// Bytes of a varlena value without its length header.
fn payload(env: &dyn TypeEnv, ty: TypeId, d: &Datum) -> Result<usize> {
    Ok(match d {
        Datum::Null => 0,
        Datum::Text(s) | Datum::Json(s) => s.len(),
        Datum::Bytea(b) => b.len(),
        Datum::Bits(b) => 4 + (b.len() as usize).div_ceil(8),
        Datum::Numeric(n) => numeric_payload(n),
        Datum::Jsonb(j) => jsonb_payload(j),
        Datum::Array(a) => {
            let elem = shape(env, a.elem)?;
            let nulls = a.items.iter().any(Datum::is_null);
            let bitmap = if nulls { a.items.len().div_ceil(8) } else { 0 };
            // ArrayType: length word, ndim, data offset, element type, then dimensions and bounds.
            let mut size = max_align(16 + 8 * a.dims.len() + bitmap);
            if a.items.is_empty() {
                size = 16;
            }
            for item in a.items.iter().filter(|i| !i.is_null()) {
                size = align_up(size + value_size(env, a.elem, item)?, elem.align);
            }
            size - 4
        }
        Datum::Record(fields) => {
            // A domain over a composite type has the fields of that type.
            let mut base = ty.oid;
            while let Some(info) = env.type_info(base).filter(|i| i.basetype != 0) {
                base = info.basetype;
            }
            let declared = if base == oids::RECORD {
                crate::anon_record::field_types(env, ty).map(|ts| ts.to_vec())
            } else {
                env.composite_fields(base).map(|f| f.iter().map(|c| c.type_id).collect())
            };
            // A value stored before ALTER TYPE .. ADD ATTRIBUTE has fewer fields than its type;
            // anonymous records without a descriptor infer each field's type from its datum.
            let types: Vec<TypeId> = match declared {
                Some(ts) if ts.len() >= fields.len() && base != oids::RECORD => ts[..fields.len()].to_vec(),
                Some(ts) => fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| ts.get(i).copied().filter(|t| t.oid != oids::UNKNOWN).unwrap_or_else(|| infer_field_type(env, f)))
                    .collect(),
                None => fields.iter().map(|f| infer_field_type(env, f)).collect(),
            };
            tuple_size_untoasted(env, &types, fields)? - 4
        }
        // RangeType: length word, range type, the finite bounds, one flag byte.
        Datum::Range(r) => {
            let sub = range_subtype(env, r.type_oid)?;
            bounds_end(env, sub, r, RANGE_HEADER)? + 1 - 4
        }
        // MultirangeType: length word, type and count, then an offset for every range but the
        // first and a flag byte for each, then each range's bounds aligned to the subtype.
        Datum::Multirange(m) => {
            let range = env.range_of_multirange(m.type_oid)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for multirange type {}", m.type_oid)))?;
            let sub = range_subtype(env, range)?;
            let align = shape(env, sub)?.align;
            let n = m.ranges.len();
            let mut size = align_up(12 + 4 * n.saturating_sub(1) + n, align);
            for r in &m.ranges {
                size += align_up(bounds_end(env, sub, r, RANGE_HEADER)? - RANGE_HEADER, align);
            }
            size - 4
        }
        // inet_struct: family, prefix length and the address bytes.
        Datum::Inet(a) => 2 + if a.v6 { 16 } else { 4 },
        // Entry count and a 4-byte entry per lexeme; positions are a 2-byte aligned count and array.
        Datum::TsVector(v) => {
            let data = v.lexemes().iter().fold(0, |at, l| match l.positions.len() {
                0 => at + l.word.len(),
                n => align_up(at + l.word.len(), 2) + 2 + 2 * n,
            });
            4 + 4 * v.lexemes().len() + data
        }
        Datum::TsQuery(q) => 4 + q.root.as_ref().map_or(0, query_size),
        Datum::Geo(g) => match g.as_ref() {
            Geo::Path { points, .. } => 12 + 16 * points.len(),
            Geo::Polygon(points) => 36 + 16 * points.len(),
            _ => return Err(PgError::internal("fixed-width geometric value of a varlena type")),
        },
        // A fixed-width variant under a varlena type cannot occur (datum.rs table).
        other => return Err(PgError::internal(format!("{} value of a varlena type", other.variant_name()))),
    })
}

/// `sizeof(RangeType)`: the length word and the range type OID.
const RANGE_HEADER: usize = 8;

fn range_subtype(env: &dyn TypeEnv, range: Oid) -> Result<Oid> {
    env.range_info(range).map(|i| i.subtype).ok_or_else(|| PgError::internal(format!("cache lookup failed for range type {range}")))
}

/// End offset after writing the finite bounds of `r` at offset `at` (`range_serialize`): a short
/// varlena is not aligned.
fn bounds_end(env: &dyn TypeEnv, sub: Oid, r: &Range, mut at: usize) -> Result<usize> {
    let s = shape(env, sub)?;
    let Some((lower, upper)) = &r.bounds else { return Ok(at) };
    for value in [&lower.value, &upper.value].into_iter().flatten() {
        let size = stored_size(env, sub, value)?;
        let packed = s.len == -1 && size <= MAX_SHORT + 1 && s.storage != b'p';
        at = (if packed { at } else { align_up(at, s.align) }) + size;
    }
    Ok(at)
}

/// A `QueryItem` (12 bytes) per node, and each operand's text with its terminator.
fn query_size(node: &Node) -> usize {
    12 + match node {
        Node::Val(v) => v.word.len() + 1,
        Node::Not(a) => query_size(a),
        Node::And(a, b) | Node::Or(a, b) | Node::Phrase(a, b, _) => query_size(a) + query_size(b),
    }
}

/// Size of a value on its own: `typlen`, or the varlena size with a full 4-byte header
/// (`pg_column_size` of a computed value).
pub fn value_size(env: &dyn TypeEnv, ty: Oid, d: &Datum) -> Result<usize> {
    let s = shape(env, ty)?;
    match s.len {
        n if n > 0 => Ok(n as usize),
        // cstring: the text and its terminator.
        -2 => Ok(d.as_str().map_or(0, str::len) + 1),
        _ => Ok(4 + payload(env, TypeId::of(ty), d)?),
    }
}

/// Size of a value inside a stored row (`VARSIZE_ANY`): short varlenas have a 1-byte header.
pub fn stored_size(env: &dyn TypeEnv, ty: Oid, d: &Datum) -> Result<usize> {
    stored_size_of(env, TypeId::of(ty), d)
}

pub(super) fn stored_size_of(env: &dyn TypeEnv, ty: TypeId, d: &Datum) -> Result<usize> {
    let s = shape(env, ty.oid)?;
    if s.len >= 0 || s.len == -2 {
        return value_size(env, ty.oid, d);
    }
    let n = payload(env, ty, d)?;
    Ok(if n <= MAX_SHORT && s.storage != b'p' { n + 1 } else { n + 4 })
}

/// `NumericShort` (2-byte header) or `NumericLong` (4-byte) plus the base-10000 digits.
fn numeric_payload(n: &Numeric) -> usize {
    let Some(d) = n.as_decimal() else { return 2 };
    let (groups, weight) = crate::numeric::funcs::nbase_groups(d);
    let short = n.dscale() <= 63 && (-64..=63).contains(&weight);
    (if short { 2 } else { 4 }) + 2 * groups.len()
}

/// The jsonb container format (`jsonb_util.c`): a scalar is stored as a one-element array.
fn jsonb_payload(j: &Jsonb) -> usize {
    match j {
        Jsonb::Array(_) | Jsonb::Object(_) => jsonb_append(j, 0),
        scalar => jsonb_append(scalar, 8),
    }
}

/// End offset after writing `j` at offset `at`: containers and numerics are 4-byte aligned.
fn jsonb_append(j: &Jsonb, at: usize) -> usize {
    match j {
        Jsonb::Null | Jsonb::Bool(_) => at,
        Jsonb::String(s) => at + s.len(),
        Jsonb::Number(n) => align_up(at, 4) + 4 + numeric_payload(n),
        Jsonb::Array(items) => {
            let start = align_up(at, 4) + 4 + 4 * items.len();
            items.iter().fold(start, |at, v| jsonb_append(v, at))
        }
        Jsonb::Object(pairs) => {
            let start = align_up(at, 4) + 4 + 8 * pairs.len();
            let keys = pairs.iter().fold(start, |at, (k, _)| at + k.len());
            pairs.iter().fold(keys, |at, (_, v)| jsonb_append(v, at))
        }
    }
}

/// `t_hoff`: the tuple header with the null bitmap, aligned.
pub(super) fn header_size(row: &[Datum]) -> usize {
    let bitmap = if row.iter().any(Datum::is_null) { row.len().div_ceil(8) } else { 0 };
    max_align(TUPLE_HEADER + bitmap)
}
