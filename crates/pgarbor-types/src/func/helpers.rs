//! Support functions of PostgreSQL's own machinery that SQL can call by name: the `sum` transition
//! functions of the integer types, `xml(text)` and the btree `equalimage` routines.

use super::{FuncImpl, ScalarFn};
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{Datum, TypeId};
use crate::numeric::Numeric;
use crate::{io, oids};
use pgarbor_common::{PgError, Result, SqlState};

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "int2_sum" | "int4_sum" => small_int_sum,
        "int8_sum" => int8_sum,
        "texttoxml" => text_to_xml,
        "btequalimage" => always_equal_image,
        "btvarstrequalimage" => collated_equal_image,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

fn bad_argument() -> PgError {
    PgError::internal("support function called with an unexpected argument")
}

/// `int2_sum` / `int4_sum` (not strict): a NULL state starts from the value, a NULL value keeps the
/// state.
fn small_int_sum(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let [state, value] = args else { return Err(bad_argument()) };
    let value = match value {
        Datum::Null => return Ok(state.clone()),
        Datum::Int2(v) => i64::from(*v),
        Datum::Int4(v) => i64::from(*v),
        _ => return Err(bad_argument()),
    };
    match state {
        Datum::Null => Ok(Datum::Int8(value)),
        Datum::Int8(state) => Ok(Datum::Int8(state.wrapping_add(value))),
        _ => Err(bad_argument()),
    }
}

/// `int8_sum` (not strict): as above, with a `numeric` state.
fn int8_sum(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let [state, value] = args else { return Err(bad_argument()) };
    let value = match value {
        Datum::Null => return Ok(state.clone()),
        Datum::Int8(v) => Numeric::from_i64(*v),
        _ => return Err(bad_argument()),
    };
    match state {
        Datum::Null => Ok(Datum::Numeric(value)),
        Datum::Numeric(state) => Ok(Datum::Numeric(crate::numeric::arith::add(state, &value)?)),
        _ => Err(bad_argument()),
    }
}

fn text_to_xml(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    match args.first() {
        Some(Datum::Text(text)) => io::input(&ctx.io_ctx(), TypeId::of(oids::XML), text),
        Some(Datum::Null) => Ok(Datum::Null),
        _ => Err(bad_argument()),
    }
}

fn always_equal_image(_: &[Datum], _: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(true))
}

/// The answer depends on the input collation, which a call over an `oid` cannot have.
fn collated_equal_image(_: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    if ctx.collation == 0 {
        return Err(PgError::new(
            SqlState(*b"42P22"),
            "could not determine which collation to use for string comparison",
        )
        .with_hint("Use the COLLATE clause to set the collation explicitly."));
    }
    Ok(Datum::Bool(true))
}
