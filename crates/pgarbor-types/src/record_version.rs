//! Composite values read after their row type was altered (PostgreSQL 18.7 `heaptuple.c`
//! `heap_datum_check`, setting `composite_type_mismatch`; amendment `pgarbor-types-attribute-versions`).
//!
//! Every attribute of a composite type has a version, which grows when its type or that of an earlier
//! attribute changes. A composite value carries the version its last attribute had when it was made
//! ([`Stamp`]), so one comparison tells whether the current definition can read it.
//!
//! With `composite_type_mismatch = warn` PostgreSQL warns and deforms the old bytes with the current
//! descriptor. That is done here by laying the old fields out as a PostgreSQL tuple does and reading
//! the current types from those bytes. Where PostgreSQL would read past the tuple, follow a bogus
//! pointer or hand out bytes that are not text, there is nothing to reproduce and the read is refused.

use std::borrow::Cow;

use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};

use crate::composite::{Record, Stamp};
use crate::context::{CompositeField, CompositeMismatch, RowTypeVersion, TypeEnv};
use crate::datum::TypeId;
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

/// `fields` as a new value of composite type `type_oid`, or of a domain over one, stamped with the version
/// the type has now. There is one field for each attribute, or one for each live one: the places of dropped
/// attributes are then filled in. Fields of an anonymous row, or that do not fit the type, get no stamp.
pub fn stamped(env: &dyn TypeEnv, type_oid: Oid, fields: Vec<Datum>) -> Record {
    let Some((type_oid, now)) = composite_version(env, type_oid) else {
        return fields.into();
    };
    let desc = if fields.len() == now.natts { None } else { env.composite_fields(type_oid) };
    let fields = match desc {
        Some(desc) if fields.len() == desc.iter().filter(|f| !f.dropped).count() => {
            let mut live = fields.into_iter();
            desc.iter().map(|f| if f.dropped { Datum::Null } else { live.next().unwrap_or(Datum::Null) }).collect()
        }
        _ => fields,
    };
    let stamp = if fields.len() == now.natts { Stamp::new(type_oid, now.version) } else { None };
    Record::with_stamp(fields, stamp)
}

/// `fields`, one for each attribute, as a value of composite type `type_oid` as it was at `version`, when the
/// expression that makes the value was bound. Without one: as it is now ([`stamped`]).
///
/// An anonymous row says which shape it was made as: a column of rows of several shapes is a plain `record`.
pub fn planned(env: &dyn TypeEnv, ty: TypeId, version: Option<u64>, fields: Vec<Datum>) -> Record {
    let type_oid = ty.oid;
    if type_oid == oids::RECORD && ty.typmod >= 0 {
        return Record::from(fields).with_shape(ty.typmod);
    }
    match version {
        Some(version) => Record::with_stamp(fields, Stamp::new(type_oid, version)),
        None => stamped(env, type_oid, fields),
    }
}

/// The composite type `oid` is or, as a domain, is over, and its version. An anonymous row has none.
fn composite_version(env: &dyn TypeEnv, mut oid: Oid) -> Option<(Oid, RowTypeVersion)> {
    loop {
        if oid == oids::RECORD {
            return None;
        }
        if let Some(now) = env.row_version(oid, usize::MAX) {
            return Some((oid, now));
        }
        // Domains nest only finitely.
        oid = env.type_info(oid).filter(|t| t.typtype == b'd')?.basetype;
    }
}

/// Takes the fields of `value`, of composite type `type_oid`, as the type's definition reads them now: one
/// for each attribute, dropped ones included. `None`: as they are. A value the type no longer fits is
/// refused, or under `warn` reported and read again. Anonymous rows are not checked.
///
/// A value with a stamp says itself which type it has (PG `heap_datum_check`). One from a file written
/// before attribute versions is judged by its field types ([`fit_by_types`]).
pub fn check_fields(env: &dyn TypeEnv, mode: CompositeMismatch, type_oid: Oid, value: &Record) -> Result<Option<Vec<Datum>>> {
    let Some(stamp) = value.stamp() else {
        return fit_by_types(env, mode, type_oid, value);
    };
    // Of the last attribute the value has. Attributes added since do not matter.
    let Some(now) = env.row_version(stamp.type_oid(), value.len()) else {
        return Ok(None);
    };
    let filled = |mut read: Vec<Datum>| {
        read.resize(now.natts, Datum::Null);
        read
    };
    if value.is_empty() || (value.len() <= now.natts && now.version == stamp.version) {
        return Ok((value.len() < now.natts).then(|| filled(value.to_vec())));
    }
    let altered = if stamp.version < now.version { ALTERED } else { OUTDATED };
    report(env, mode, altered)?;
    let expected: Vec<Option<Repr>> = match env.composite_fields(stamp.type_oid()) {
        Some(fields) => fields.iter().map(|f| if f.dropped { None } else { type_repr(env, f.type_id.oid) }).collect(),
        None => Vec::new(),
    };
    let values = &value[..value.len().min(now.natts)];
    if fits(&expected, values) {
        return Ok((value.len() != now.natts).then(|| filled(values.to_vec())));
    }
    reread(&expected, values).map(|read| Some(filled(read))).ok_or_else(unreadable)
}

/// `value` with the fields [`check_fields`] gives it, stamped with the version they now have.
pub fn readable<'a>(env: &dyn TypeEnv, mode: CompositeMismatch, type_oid: Oid, value: &'a Record) -> Result<Cow<'a, Record>> {
    Ok(match check_fields(env, mode, type_oid, value)? {
        Some(fields) => Cow::Owned(stamped(env, own_type(type_oid, value), fields)),
        None => Cow::Borrowed(value),
    })
}

/// `value`, of type `type_oid` and without a stamp, saying which type it has, for where that type is no longer
/// known. It is read as [`check_fields`] reads it, with NULL for each attribute added since. A value of no
/// composite type stays as it is.
pub fn named(env: &dyn TypeEnv, mode: CompositeMismatch, type_oid: Oid, value: Record) -> Result<Record> {
    let Some((type_oid, now)) = composite_version(env, type_oid) else {
        return Ok(value);
    };
    let mut fields = match check_fields(env, mode, type_oid, &value)? {
        Some(fields) => fields,
        None => value.into_fields(),
    };
    if fields.len() < now.natts {
        fields.resize(now.natts, Datum::Null);
    }
    Ok(stamped(env, type_oid, fields))
}

/// The type that names the fields of `value`, which an expression of type `type_oid` gave: a value of a
/// named type stays one where it is seen as `record` or as a domain (PG reads the type from the datum).
pub fn own_type(type_oid: Oid, value: &Record) -> Oid {
    value.stamp().map_or(type_oid, |stamp| stamp.type_oid())
}

/// The live attributes of `fields`, the definition of composite type `oid`, by index, with the place of
/// each in `value`. A value made before an attribute was added has no such place, and reads as NULL.
pub fn slots(fields: &[CompositeField], oid: Oid, value: &Record) -> Result<Vec<(usize, usize)>> {
    let live = fields.iter().enumerate().filter(|(_, f)| !f.dropped).map(|(i, _)| i);
    if value.stamp().is_some() || value.len() == fields.len() {
        return Ok(live.map(|i| (i, i)).collect());
    }
    let slots: Vec<(usize, usize)> = live.enumerate().map(|(slot, i)| (i, slot)).collect();
    // Beside a dropped attribute, a value without a stamp that is too short does not say which ones it lacks.
    if value.len() > slots.len() || (value.len() < slots.len() && slots.len() < fields.len()) {
        return Err(PgError::internal(format!(
            "record value has {} fields but composite type {oid} has {} columns",
            value.len(),
            slots.len()
        )));
    }
    Ok(slots)
}

/// The live attributes of composite type `oid` with the field of `value` for each.
pub fn attributes<'v>(env: &dyn TypeEnv, oid: Oid, value: &'v Record) -> Result<Vec<(CompositeField, &'v Datum)>> {
    attributes_as(env, oid, value, CompositeField::clone)
}

/// [`attributes`] with only what `of` takes of each, for what runs once per row.
pub fn attributes_as<'v, T>(
    env: &dyn TypeEnv,
    oid: Oid,
    value: &'v Record,
    of: impl Fn(&CompositeField) -> T,
) -> Result<Vec<(T, &'v Datum)>> {
    static MISSING: Datum = Datum::Null;
    let fields =
        env.composite_fields(oid).ok_or_else(|| PgError::internal(format!("cache lookup failed for composite type {oid}")))?;
    let mut out = Vec::with_capacity(fields.len());
    if value.len() == fields.len() {
        out.extend(fields.iter().zip(value.iter()).filter(|(f, _)| !f.dropped).map(|(f, v)| (of(f), v)));
    } else {
        let slots = slots(&fields, oid, value)?;
        out.extend(slots.into_iter().map(|(i, slot)| (of(&fields[i]), value.get(slot).unwrap_or(&MISSING))));
    }
    Ok(out)
}

const ALTERED: &str = "row type of datum tuple was altered after the datum's creation";
const OUTDATED: &str = "using outdated tuple descriptor when deforming row type";

/// The setting decides whether a value the type no longer fits is an error.
fn report(env: &dyn TypeEnv, mode: CompositeMismatch, message: &str) -> Result<()> {
    let error = PgError::new(SqlState(*b"22P07"), message).with_hint("See server log for additional details.");
    match mode {
        CompositeMismatch::Disabled => {}
        CompositeMismatch::Warn => env.record_shapes().warn(error.with_severity(Severity::Warning)),
        CompositeMismatch::Error => return Err(error),
    }
    Ok(())
}

fn unreadable() -> PgError {
    PgError::unimplemented("TYP-40", "this reading of an altered composite value with composite_type_mismatch = warn or disabled")
}

fn fits(expected: &[Option<Repr>], values: &[Datum]) -> bool {
    !expected
        .iter()
        .zip(values)
        .any(|(expected, value)| matches!((expected, value_repr(value)), (Some(e), Some(held)) if *e != held))
}

/// For a value of a file written before attribute versions. It holds its attributes by position, dropped
/// ones included, possibly fewer than there are now, or the live attributes only (it was stored from a
/// PL/pgSQL row variable or a trigger's row). The field types tell which, and a value that is not of the
/// full length can be given back filled up to it (`Some`), so that no reader takes it for the other
/// layout. Where both layouts fit, as many fields as there are live attributes are taken for the live ones.
fn fit_by_types(env: &dyn TypeEnv, mode: CompositeMismatch, type_oid: Oid, values: &[Datum]) -> Result<Option<Vec<Datum>>> {
    if type_oid == oids::RECORD {
        return Ok(None);
    }
    let Some(fields) = env.composite_fields(type_oid) else {
        return Ok(None);
    };
    let reprs: Vec<Option<Repr>> = fields.iter().map(|f| if f.dropped { None } else { type_repr(env, f.type_id.oid) }).collect();
    let live: Vec<Option<Repr>> = fields.iter().zip(&reprs).filter(|(f, _)| !f.dropped).map(|(_, r)| *r).collect();
    let dropped = live.len() != fields.len();
    let live_only = dropped && values.len() <= live.len() && fits(&live, values) && (values.len() == live.len() || !fits(&reprs, values));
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
    if mode == CompositeMismatch::Disabled || fits(expected, values) {
        return Ok(refill.then(|| filled(values.to_vec())));
    }
    report(env, mode, ALTERED)?;
    reread(expected, values).map(|read| Some(filled(read))).ok_or_else(unreadable)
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
        data.push(u8::try_from(((bytes.len() + 1) << 1) | 1).ok()?);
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
        Repr::Bytea => Datum::Bytea(fetch_varlena(data, at)?.to_vec()),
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
        (4, if word.trailing_zeros() >= 2 { usize::try_from(word >> 2).ok()? } else { return None })
    };
    // `total` below `header` marks an external pointer or garbage.
    let bytes = data.get(*at + header..(*at).checked_add(total)?)?;
    *at += total;
    Some(bytes)
}
