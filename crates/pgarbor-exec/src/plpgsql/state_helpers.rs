//! Pure lookup, resolution, and error helpers for PL/pgSQL interpreter state.

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::datum::Record;
use pgarbor_types::{oids, Datum, TypeId};

use super::{Scope, Var, VarRef};

/// Field `f` of a row/record variable.
pub fn field_of(v: &Var, f: &str) -> Result<(Datum, TypeId)> {
    let fields = match &v.rec_fields {
        Some(fl) => fl,
        None => return Err(not_assigned(&v.name)),
    };
    let pos = fields.iter().position(|(n, _)| n == f).ok_or_else(|| no_field(&v.name, f))?;
    let ty = fields[pos].1;
    let val = match &v.value {
        Datum::Record(vals) => vals.get(pos).cloned().unwrap_or(Datum::Null),
        _ => Datum::Null,
    };
    Ok((val, ty))
}

/// `lo:hi` at bracket depth 0 of a subscript text.
pub(super) fn split_slice(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    let b = text.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b':' if depth == 0 => {
                if b.get(i + 1) == Some(&b':') || (i > 0 && b[i - 1] == b':') {
                    continue;
                }
                return Some((&text[..i], &text[i + 1..]));
            }
            _ => {}
        }
    }
    None
}

/// Field names/types of an anonymous record value (`f1`, `f2`, ... with types read from the values).
pub fn record_fields_of(values: &Record, ty: TypeId) -> Option<Vec<(String, TypeId)>> {
    let _ = ty;
    Some(values.iter().enumerate().map(|(i, v)| (format!("f{}", i + 1), TypeId::of(datum_type(v)))).collect())
}

/// A plausible type for a bare datum (anonymous record fields).
pub fn datum_type(v: &Datum) -> Oid {
    match v {
        Datum::Bool(_) => oids::BOOL,
        Datum::Int2(_) => oids::INT2,
        Datum::Int4(_) => oids::INT4,
        Datum::Int8(_) => oids::INT8,
        Datum::Float4(_) => oids::FLOAT4,
        Datum::Float8(_) => oids::FLOAT8,
        Datum::Numeric(_) => oids::NUMERIC,
        Datum::Date(_) => oids::DATE,
        Datum::Timestamp(_) => oids::TIMESTAMP,
        Datum::TimestampTz(_) => oids::TIMESTAMPTZ,
        Datum::Interval(_) => oids::INTERVAL,
        Datum::Jsonb(_) => oids::JSONB,
        Datum::Json(_) => oids::JSON,
        Datum::Bytea(_) => oids::BYTEA,
        Datum::Uuid(_) => oids::UUID,
        Datum::Record(_) => oids::RECORD,
        _ => oids::TEXT,
    }
}

pub fn lookup_in(scopes: &[Scope], name: &str) -> Option<usize> {
    for s in scopes.iter().rev() {
        for (n, idx) in s.names.iter().rev() {
            if n == name {
                return Some(*idx);
            }
        }
    }
    None
}

fn lookup_label<'s>(scopes: &'s [Scope], label: &str) -> Option<&'s Scope> {
    scopes.iter().rev().find(|s| s.label.as_deref() == Some(label))
}

fn in_scope(s: &Scope, name: &str) -> Option<usize> {
    s.names.iter().rev().find(|(n, _)| n == name).map(|(_, i)| *i)
}

fn is_composite_var(v: &Var) -> bool {
    v.is_record() || v.rec_fields.is_some()
}

/// Resolve `a`, `a.b`, `a.b.c` (module docs of [`super::Interp::resolve`]).
pub fn resolve_parts(scopes: &[Scope], vars: &[Var], parts: &[String]) -> Option<VarRef> {
    match parts {
        [a] => lookup_in(scopes, a).map(VarRef::Var),
        [a, b] => {
            if let Some(s) = lookup_label(scopes, a)
                && let Some(i) = in_scope(s, b)
            {
                return Some(VarRef::Var(i));
            }
            let i = lookup_in(scopes, a)?;
            if vars.get(i).is_some_and(is_composite_var) {
                return Some(VarRef::Field(i, b.clone()));
            }
            None
        }
        [a, b, c] => {
            let s = lookup_label(scopes, a)?;
            let i = in_scope(s, b)?;
            if vars.get(i).is_some_and(is_composite_var) {
                return Some(VarRef::Field(i, c.clone()));
            }
            None
        }
        _ => None,
    }
}

pub fn not_assigned(name: &str) -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("record \"{name}\" is not assigned yet"))
        .with_detail("The tuple structure of a not-yet-assigned record is indeterminate.")
}

pub fn no_field(rec: &str, field: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("record \"{rec}\" has no field \"{field}\""))
}

pub fn not_a_variable(text: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("\"{text}\" is not a known variable"))
}
