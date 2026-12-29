//! The functions over composite values.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

use pgarbor_common::{PgError, Result};
use pgarbor_exec::native::NativeCall;
use pgarbor_types::composite::{Record, Stamp};
use pgarbor_types::context::CompositeField;
use pgarbor_types::{Datum, TypeEnv};

use crate::values::{arg, int4};

type ExpandedSnapshot = (Arc<[CompositeField]>, Record);

thread_local! {
    /// Snapshots captured by `expanded_record_identity` so later `expanded_record_field_text`
    /// reads with the descriptor that existed when the expanded record was formed.
    static EXPANDED_SNAPSHOTS: RefCell<HashMap<i32, ExpandedSnapshot>> = RefCell::new(HashMap::new());
    static NEXT_EXPANDED_TOKEN: Cell<i32> = const { Cell::new(i32::MAX) };
}

fn row<'a>(call: &'a NativeCall) -> Result<&'a Record> {
    match arg(call, 0)? {
        Datum::Record(r) => Ok(r),
        _ => Err(PgError::internal("argument must be of a composite type")),
    }
}

fn type_of(call: &NativeCall) -> u32 {
    call.arg_types.first().map_or(0, |t| t.oid)
}

/// PostgreSQL rebuilds the row with its long values behind in-memory pointers, which nothing but the
/// storage code can tell from the values. PGArbor's values are whole in memory, so this is the row.
pub(crate) fn make_tuple_indirect(call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Record(row(call)?.clone()))
}

/// The row as made before its type had attribute versions: with version 0.
pub(crate) fn make_tuple_unversioned(call: &mut NativeCall) -> Result<Datum> {
    let row = row(call)?;
    let Some(stamp) = row.stamp() else {
        return Err(PgError::internal("composite datum is not versioned"));
    };
    Ok(Datum::Record(Record::with_stamp(row.clone().into_fields(), Stamp::new(stamp.type_oid(), 0))))
}

// PostgreSQL's "expanded record" captures the row's current tuple descriptor before any later DDL.
pub(crate) fn expanded_record_identity(call: &mut NativeCall) -> Result<Datum> {
    let r = row(call)?.clone();
    if let Some(fields) = call.cx.se.env.composite_fields(type_of(call)) {
        let token = NEXT_EXPANDED_TOKEN.with(|c| {
            let t = c.get();
            c.set(t.saturating_sub(1));
            t
        });
        EXPANDED_SNAPSHOTS.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() >= 1024 {
                m.clear();
            }
            m.insert(token, (fields, r.clone()));
        });
        return Ok(Datum::Record(r.with_shape(token)));
    }
    Ok(Datum::Record(r))
}

pub(crate) fn expanded_record_info(call: &mut NativeCall) -> Result<Datum> {
    let ty = call.arg_types.first().copied().unwrap_or(pgarbor_types::TypeId::of(0));
    let natts = call.cx.se.env.composite_fields(ty.oid).map_or_else(|| row(call).map(|r| r.len()), |f| Ok(f.len()))?;
    let name = pgarbor_types::names::format_type(&call.cx.se.env, ty.oid, -1)?;
    // A named rowtype keeps typmod -1; an anonymous RECORD carries a blessed typmod.
    let is_default = if ty.typmod == -1 && ty.oid != pgarbor_types::oids::RECORD { "yes" } else { "no" };
    Ok(Datum::Text(format!("type {name}, typmod is default: {is_default}, natts {natts}")))
}

pub(crate) fn expanded_record_field_text(call: &mut NativeCall) -> Result<Datum> {
    let number = int4(call, 1)?;
    let input = row(call)?;
    let snapped = input.shape().and_then(|token| EXPANDED_SNAPSHOTS.with(|m| m.borrow().get(&token).cloned()));
    let (fields, row) = match snapped {
        Some((fields, snap_row)) => (Some(fields), snap_row),
        None => {
            let fields = call.cx.se.env.composite_fields(type_of(call));
            // PostgreSQL deforms the row with the type's current descriptor, which refuses a value it no longer fits.
            let io = call.cx.se.io_ctx();
            let row = pgarbor_types::record_version::readable(io.env, io.config.composite_mismatch, type_of(call), input)?.into_owned();
            (fields, row)
        }
    };
    let at = usize::try_from(number).ok().and_then(|n| n.checked_sub(1)).filter(|at| *at < row.len());
    let (Some(at), Some(value)) = (at, at.and_then(|at| row.get(at))) else {
        return Err(PgError::internal(format!("field number {number} out of range")));
    };
    if value.is_null() {
        return Ok(Datum::Null);
    }
    let Some(field) = fields.as_deref().and_then(|f| f.get(at)) else {
        return Err(PgError::unimplemented("SQL-37", "a field of an anonymous record"));
    };
    let (ty, value) = (field.type_id, value.clone());
    pgarbor_types::io::output(&call.cx.se.io_ctx(), ty, &value).map(Datum::Text)
}
