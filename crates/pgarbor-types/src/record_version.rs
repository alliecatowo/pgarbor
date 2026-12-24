//! Composite values read after their row type was altered (PostgreSQL 18.7 `heaptuple.c`
//! `heap_datum_check`, setting `composite_type_mismatch`).
//!
//! PostgreSQL stamps each composite datum with an attribute version and refuses to deform one whose
//! version is stale. PGArbor's field values carry their own representation, so a value is stale when
//! a field no longer has a representation its attribute's type can hold. A change that keeps the
//! representation leaves the value readable.
//!
//! With `composite_type_mismatch = warn` PostgreSQL warns and deforms the old bytes with the current
//! descriptor. That is done here by laying the old fields out as a PostgreSQL tuple does and reading
//! the current types from those bytes. Where PostgreSQL would read past the tuple, follow a bogus
//! pointer or hand out bytes that are not text, there is nothing to reproduce and the read is refused.

use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};

use crate::context::{CompositeMismatch, TypeEnv};
use crate::datum::Datum;
use crate::oids;

/// Representations that can be told apart. `None`: not judged, the value is accepted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repr {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Numeric,
    Text,
    Bytea,
    Record,
}

fn value_repr(d: &Datum) -> Option<Repr> {
    Some(match d {
        Datum::Bool(_) => Repr::Bool,
        Datum::Int2(_) => Repr::Int2,
        Datum::Int4(_) => Repr::Int4,
        Datum::Int8(_) => Repr::Int8,
        Datum::Float4(_) => Repr::Float4,
        Datum::Float8(_) => Repr::Float8,
        Datum::Numeric(_) => Repr::Numeric,
        Datum::Text(_) => Repr::Text,
        Datum::Bytea(_) => Repr::Bytea,
        Datum::Record(_) => Repr::Record,
        _ => return None,
    })
}

fn type_repr(env: &dyn TypeEnv, mut oid: Oid) -> Option<Repr> {
    // A domain holds its base type's representation; domains nest only finitely.
    let info = loop {
        let info = env.type_info(oid)?;
        if info.typtype != b'd' || info.basetype == 0 {
            break info;
        }
        oid = info.basetype;
    };
    Some(match oid {
        oids::BOOL => Repr::Bool,
        oids::INT2 => Repr::Int2,
        oids::INT4 => Repr::Int4,
        oids::INT8 => Repr::Int8,
        oids::FLOAT4 => Repr::Float4,
        oids::FLOAT8 => Repr::Float8,
        oids::NUMERIC => Repr::Numeric,
        oids::TEXT | oids::VARCHAR | oids::BPCHAR | oids::NAME => Repr::Text,
        oids::BYTEA => Repr::Bytea,
        _ if info.typtype == b'c' => Repr::Record,
        _ => return None,
    })
}

/// Takes the fields of a value of composite type `type_oid` as its current definition reads them.
/// `None`: as they are. A value that no longer fits is refused, or under `warn` reported and read
/// again (`Some`). Other types (anonymous `record` included) are not checked.
///
/// A value holds its attributes by position, dropped ones included, possibly fewer than there are
/// now, or the live attributes only (a PL/pgSQL row variable, a trigger's row). The field types tell
/// which, and a value that is not of the full length can be given back filled up to it (`Some`), so
/// that no reader takes it for the other layout. Where both layouts fit, as many fields as there are
/// live attributes are taken for the live ones.
pub fn check_fields(env: &dyn TypeEnv, mode: CompositeMismatch, type_oid: Oid, values: &[Datum]) -> Result<Option<Vec<Datum>>> {
    if type_oid == oids::RECORD {
        return Ok(None);
    }
    let Some(fields) = env.composite_fields(type_oid) else {
        return Ok(None);
    };
    let reprs: Vec<Option<Repr>> = fields.iter().map(|f| if f.dropped { None } else { type_repr(env, f.type_id.oid) }).collect();
    let live: Vec<Option<Repr>> = fields.iter().zip(&reprs).filter(|(f, _)| !f.dropped).map(|(_, r)| *r).collect();
    let fits = |expected: &[Option<Repr>]| {
        !expected
            .iter()
            .zip(values)
            .any(|(expected, value)| matches!((expected, value_repr(value)), (Some(e), Some(held)) if *e != held))
    };
    let dropped = live.len() != fields.len();
    let live_only = dropped && values.len() <= live.len() && fits(&live) && (values.len() == live.len() || !fits(&reprs));
    let expected = if live_only { &live } else { &reprs };
    // Whether the value has to be rewritten to the full length.
    let refill = live_only || (dropped && values.len() == live.len());
    let filled = |read: Vec<Datum>| {
        if !refill {
            return read;
        }
        let mut read = read.into_iter();
        let mut full: Vec<Datum> = fields
            .iter()
            .map(|f| if live_only && f.dropped { Datum::Null } else { read.next().unwrap_or(Datum::Null) })
            .collect();
        full.extend(read);
        full
    };
    if mode == CompositeMismatch::Disabled || fits(expected) {
        return Ok(refill.then(|| filled(values.to_vec())));
    }
    let error = PgError::new(SqlState(*b"22P07"), "row type of datum tuple was altered after the datum's creation")
        .with_hint("See server log for additional details.");
    if mode != CompositeMismatch::Warn {
        return Err(error);
    }
    env.record_shapes().warn(error.with_severity(Severity::Warning));
    match reread(expected, values) {
        Some(read) => Ok(Some(filled(read))),
        None => Err(PgError::unimplemented(
            "TYP-40",
            "this reading of an altered composite value with composite_type_mismatch = warn",
        )),
    }
}

/// `values` laid out as the data of a PostgreSQL tuple and deformed with the `expected` types
/// (`None`: the attribute keeps the value's own type). `None` when that cannot be reproduced.
fn reread(expected: &[Option<Repr>], values: &[Datum]) -> Option<Vec<Datum>> {
    let mut data = Vec::new();
    for value in values {
        if !value.is_null() {
            store(&mut data, value)?;
        }
    }
    let mut at = 0;
    values
        .iter()
        .enumerate()
        .map(|(i, value)| {
            // The null bitmap is the old one, and a NULL takes no room.
            if value.is_null() {
                return Some(Datum::Null);
            }
            let repr = expected.get(i).copied().flatten().or_else(|| value_repr(value))?;
            fetch(&data, &mut at, repr)
        })
        .collect()
}

/// Appends a non-NULL value as `heap_fill_tuple` does.
fn store(data: &mut Vec<u8>, value: &Datum) -> Option<()> {
    fn fixed(data: &mut Vec<u8>, bytes: &[u8]) {
        data.resize(data.len().next_multiple_of(bytes.len()), 0);
        data.extend_from_slice(bytes);
    }
    match value {
        Datum::Bool(v) => fixed(data, &[u8::from(*v)]),
        Datum::Int2(v) => fixed(data, &v.to_le_bytes()),
        Datum::Int4(v) => fixed(data, &v.to_le_bytes()),
        Datum::Int8(v) => fixed(data, &v.to_le_bytes()),
        Datum::Float4(v) => fixed(data, &v.to_le_bytes()),
        Datum::Float8(v) => fixed(data, &v.to_le_bytes()),
        Datum::Text(v) => varlena(data, v.as_bytes())?,
        Datum::Bytea(v) => varlena(data, v)?,
        _ => return None,
    }
    Some(())
}

/// A short header where the value fits one, else an aligned four-byte header.
fn varlena(data: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    if bytes.len() < 127 {
        data.push(u8::try_from((bytes.len() + 1) << 1 | 1).ok()?);
    } else {
        data.resize(data.len().next_multiple_of(4), 0);
        data.extend_from_slice(&u32::try_from((bytes.len() + 4) << 2).ok()?.to_le_bytes());
    }
    data.extend_from_slice(bytes);
    Some(())
}

/// The value of representation `repr` at `at`, which moves past it (`nocachegetattr`).
fn fetch(data: &[u8], at: &mut usize, repr: Repr) -> Option<Datum> {
    fn fixed<const N: usize>(data: &[u8], at: &mut usize) -> Option<[u8; N]> {
        let start = at.next_multiple_of(N);
        let bytes = data.get(start..start + N)?.try_into().ok()?;
        *at = start + N;
        Some(bytes)
    }
    Some(match repr {
        Repr::Bool => Datum::Bool(fixed::<1>(data, at)? != [0]),
        Repr::Int2 => Datum::Int2(i16::from_le_bytes(fixed(data, at)?)),
        Repr::Int4 => Datum::Int4(i32::from_le_bytes(fixed(data, at)?)),
        Repr::Int8 => Datum::Int8(i64::from_le_bytes(fixed(data, at)?)),
        Repr::Float4 => Datum::Float4(f32::from_le_bytes(fixed(data, at)?)),
        Repr::Float8 => Datum::Float8(f64::from_le_bytes(fixed(data, at)?)),
        Repr::Bytea => Datum::Bytea(fetch_varlena(data, at)?.to_vec().into()),
        Repr::Text => {
            // Text goes out as a C string, so it ends at its first zero byte.
            let bytes = fetch_varlena(data, at)?.split(|b| *b == 0).next()?;
            Datum::Text(std::str::from_utf8(bytes).ok()?.into())
        }
        Repr::Numeric | Repr::Record => return None,
    })
}

fn fetch_varlena<'a>(data: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    // A zero byte here is padding before a four-byte header.
    if *data.get(*at)? == 0 {
        *at = at.next_multiple_of(4);
    }
    let first = *data.get(*at)?;
    let (header, total) = if first & 1 == 1 {
        (1, usize::from(first >> 1))
    } else {
        let word = u32::from_le_bytes(data.get(*at..*at + 4)?.try_into().ok()?);
        // The other tag says compressed.
        (4, if word & 3 == 0 { usize::try_from(word >> 2).ok()? } else { return None })
    };
    // `total` below `header` marks an external pointer or garbage.
    let bytes = data.get(*at + header..(*at).checked_add(total)?)?;
    *at += total;
    Some(bytes)
}
