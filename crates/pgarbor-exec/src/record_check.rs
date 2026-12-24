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
