//! Where the executor takes a composite value apart, it first makes sure the value can still be
//! read with the current definition of its type (`pgarbor_types::record_version`).

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;

/// `value` as composite type `type_oid` now reads it; anything but a record passes.
pub(crate) fn readable(cx: &ExecContext, type_oid: Oid, value: Datum) -> Result<Datum> {
    let Datum::Record(fields) = value else {
        return Ok(value);
    };
    let io = cx.se.io_ctx();
    let reread = pgarbor_types::record_version::check_fields(io.env, io.config.composite_mismatch, type_oid, &fields)?;
    Ok(Datum::Record(reread.unwrap_or(fields)))
}

/// `value`, of composite type `type_oid`, without the places of dropped attributes. A value with as
/// many fields as there are live attributes has none.
pub(crate) fn live_values(cx: &ExecContext, type_oid: Oid, value: Datum) -> Datum {
    match (value, cx.se.env.composite_fields(type_oid)) {
        (Datum::Record(values), Some(fields)) if values.len() != fields.iter().filter(|f| !f.dropped).count() => {
            let dropped = fields.iter().map(|f| f.dropped).chain(std::iter::repeat(false));
            Datum::Record(values.into_iter().zip(dropped).filter(|(_, dropped)| !dropped).map(|(v, _)| v).collect())
        }
        (value, _) => value,
    }
}

/// `value`, of type `ty`, for a place where only the value itself says what it holds: an anonymous
/// record that leaves a function. A composite value anywhere in it keeps no place for a dropped
/// attribute, or it would be printed as an empty field.
pub(crate) fn without_dropped(cx: &ExecContext, ty: TypeId, value: Datum) -> Datum {
    let env = &cx.se.env;
    let oid = pgarbor_types::registry::base_type(env, ty.oid);
    let (value, types): (Datum, Vec<TypeId>) = match env.composite_fields(oid) {
        Some(fields) => (live_values(cx, oid, value), fields.iter().filter(|f| !f.dropped).map(|f| f.type_id).collect()),
        None => match pgarbor_types::anon_record::field_types(env, ty) {
            Some(types) => (value, types.to_vec()),
            None => return value,
        },
    };
    match value {
        Datum::Record(values) if values.len() == types.len() => {
            Datum::Record(values.into_iter().zip(types).map(|(v, t)| without_dropped(cx, t, v)).collect())
        }
        value => value,
    }
}

/// A field selection was planned with the attribute's type of then (PG `ExecEvalFieldSelect`).
pub(crate) fn check_field_type(cx: &ExecContext, type_oid: Oid, field: usize, expected: TypeId) -> Result<()> {
    let env = &cx.se.env;
    let Some(fields) = env.composite_fields(type_oid) else {
        return Ok(());
    };
    match fields.get(field) {
        Some(f) if !f.dropped && f.type_id.oid != expected.oid => Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("attribute {} has wrong type", field + 1),
        )
        .with_detail(format!(
            "Table has type {}, but query expects {}.",
            pgarbor_types::names::format_type(env, f.type_id.oid, -1)?,
            pgarbor_types::names::format_type(env, expected.oid, -1)?,
        ))),
        _ => Ok(()),
    }
}
