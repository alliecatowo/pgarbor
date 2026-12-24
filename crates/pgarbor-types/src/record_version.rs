//! Composite values read after their row type was altered (PostgreSQL 18.7 `heaptuple.c`
//! `heap_datum_check`, setting `composite_type_mismatch`).
//!
//! PostgreSQL stamps each composite datum with an attribute version and refuses to deform one whose
//! version is stale. PGArbor's field values carry their own representation, so a value is stale when
//! a field no longer has a representation its attribute's type can hold. A change that keeps the
//! representation leaves the value readable.

use pgarbor_common::{Oid, PgError, Result, SqlState};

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

/// Refuses the fields of a value of composite type `type_oid` that its current definition cannot
/// read. Other types (anonymous `record` included) are not checked.
pub fn check_fields(env: &dyn TypeEnv, mode: CompositeMismatch, type_oid: Oid, values: &[Datum]) -> Result<()> {
    if type_oid == oids::RECORD || mode == CompositeMismatch::Disabled {
        return Ok(());
    }
    let Some(fields) = env.composite_fields(type_oid) else {
        return Ok(());
    };
    let live = fields.iter().filter(|f| !f.dropped).count();
    // A value holds either every attribute (dropped ones included, possibly fewer than now after
    // ADD ATTRIBUTE) or only the live ones.
    let live_only = values.len() == live && live != fields.len();
    let held = fields.iter().filter(|f| !(live_only && f.dropped));
    for (field, value) in held.zip(values) {
        if field.dropped {
            continue;
        }
        let Some(held) = value_repr(value) else { continue };
        if type_repr(env, field.type_id.oid).is_some_and(|expected| expected != held) {
            return Err(match mode {
                // Continuing means reading the old bytes as the new type, which typed values cannot.
                CompositeMismatch::Warn => PgError::unimplemented(
                    "TYP-40",
                    "reading an altered composite value with composite_type_mismatch = warn",
                ),
                _ => mismatch_error(),
            });
        }
    }
    Ok(())
}

fn mismatch_error() -> PgError {
    PgError::new(SqlState(*b"22P07"), "row type of datum tuple was altered after the datum's creation")
        .with_hint("See server log for additional details.")
}
