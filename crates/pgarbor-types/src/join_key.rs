//! The one type in which a hash or merge join compares the keys of two types of one operator family (PG `integer_ops`,
//! `float_ops`). Widening the narrower value is exact, so equal keys are exactly the pairs the cross-type `=` accepts.
use crate::{oids, Datum, TypeId};

fn rank(ty: TypeId) -> Option<(u8, u8)> {
    match ty.oid {
        oids::INT2 => Some((0, 2)),
        oids::INT4 => Some((0, 4)),
        oids::INT8 => Some((0, 8)),
        oids::FLOAT4 => Some((1, 4)),
        oids::FLOAT8 => Some((1, 8)),
        _ => None,
    }
}

/// The type of the keys for operands of the types `a` and `b`: `None` if they cannot be keys of one join condition.
pub fn join_key_type(a: TypeId, b: TypeId) -> Option<TypeId> {
    if a.oid == b.oid {
        return Some(a);
    }
    match (rank(a), rank(b)) {
        (Some(x), Some(y)) if x.0 == y.0 => Some(if x.1 > y.1 { a } else { b }),
        _ => None,
    }
}

/// `value` as a key of the type `to`, which `join_key_type` chose for it.
pub fn widen_join_key(value: Datum, to: TypeId) -> Datum {
    match (value, to.oid) {
        (Datum::Int2(v), oids::INT4) => Datum::Int4(v.into()),
        (Datum::Int2(v), oids::INT8) => Datum::Int8(v.into()),
        (Datum::Int4(v), oids::INT8) => Datum::Int8(v.into()),
        (Datum::Float4(v), oids::FLOAT8) => Datum::Float8(v.into()),
        (value, _) => value,
    }
}
