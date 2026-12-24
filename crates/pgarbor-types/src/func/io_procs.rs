//! Type I/O routines called as SQL functions: `int4out(1)`, `int4in('1')`, `textsend(text)`,
//! `numerictypmodin('{10,2}')`, `numerictypmodout(655366)`.
//!
//! The generated proc table gives these procs `ImplModule::Unsupported` because type I/O is normally
//! reached through `crate::io` and `crate::typmod`. A proc belongs here when `pg_type` names its
//! `prosrc` as the input, output or send routine of a type and its signature has that role's shape, or
//! when it is a type's typmod routine. The implementation is the same code the casts use, so it
//! matches by construction. Receive routines take `internal` and cannot be called from SQL.

use super::{FuncImpl, ScalarFn};
use crate::catalog_data::{BuiltinProc, TYPES};
use crate::context::FuncCtx;
use crate::datum::{Datum, TypeId};
use crate::{io, oids, typmod};
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// `bytea`, the return type of every `typsend` routine.
const BYTEA: Oid = 17;
/// `cstring`, the argument of an input routine and the result of an output routine.
const CSTRING: Oid = 2275;

/// The `typmodin` / `typmodout` implementations of one type, keyed by the stem of the routine names.
macro_rules! typmod_routines {
    ($prosrc:expr, $($stem:literal => $oid:path),+) => {
        match $prosrc {
            $(
                concat!($stem, "typmodin") => Some(typmod_input::<{ $oid }> as ScalarFn),
                concat!($stem, "typmodout") => Some(typmod_output::<{ $oid }> as ScalarFn),
            )+
            _ => None,
        }
    };
}

fn typmod_routine(prosrc: &str) -> Option<ScalarFn> {
    typmod_routines!(
        prosrc,
        "bpchar" => oids::BPCHAR,
        "varchar" => oids::VARCHAR,
        "numeric" => oids::NUMERIC,
        "bit" => oids::BIT,
        "varbit" => oids::VARBIT,
        "time" => oids::TIME,
        "timetz" => oids::TIMETZ,
        "timestamp" => oids::TIMESTAMP,
        "timestamptz" => oids::TIMESTAMPTZ,
        "interval" => oids::INTERVAL
    )
}

/// Matches a proc that is the typinput, typoutput, typsend or typmod routine of a type.
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let first = *proc.arg_types.first()?;
    let f: ScalarFn = if proc.nargs == 1 && proc.ret == BYTEA
        // The array, range and record routines serve a pseudo-type argument.
        && TYPES.iter().any(|t| {
            routine_is(t.send, proc)
                || t.oid == first && ["array_send", "range_send", "multirange_send"].contains(&proc.prosrc)
        })
    {
        send
    } else if proc.nargs == 1 && proc.ret == CSTRING && TYPES.iter().any(|t| routine_is(t.output, proc)) {
        output
    } else if proc.prosrc == "array_in" && proc.nargs == 3 && first == CSTRING {
        array_input
    } else if proc.prosrc == "domain_in" && proc.nargs == 3 {
        domain_input
    } else if first == CSTRING
        && matches!(proc.nargs, 1 | 3)
        // A routine shared by many types (`array_in`, `enum_in`, ...) does not name its result type.
        && TYPES.iter().any(|t| t.oid == proc.ret && routine_is(t.input, proc))
    {
        input
    } else {
        typmod_routine(proc.prosrc)?
    };
    Some(FuncImpl::Scalar(f))
}

fn argument<'a>(args: &'a [Datum], ctx: &FuncCtx) -> Result<(&'a Datum, TypeId)> {
    match (args.first(), ctx.arg_types.first()) {
        (Some(d), Some(ty)) => Ok((d, *ty)),
        _ => Err(PgError::internal("type I/O function called without a resolved argument")),
    }
}

/// Whether `routine`, the I/O routine a type names in pg_type, is `proc`. The name is the SQL name
/// of the routine (`txid_snapshot_in`) and the C symbol is `prosrc` (`pg_snapshot_in`): PG aliases
/// share one symbol, so either can be the one the type records.
fn routine_is(routine: &str, proc: &BuiltinProc) -> bool {
    routine == proc.name || routine == proc.prosrc
}

fn send(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (d, ty) = argument(args, ctx)?;
    if d.is_null() {
        return Ok(Datum::Null);
    }
    Ok(Datum::Bytea(io::send(&ctx.io_ctx(), ty, d)?))
}

fn output(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (d, ty) = argument(args, ctx)?;
    if d.is_null() {
        return Ok(Datum::Null);
    }
    Ok(Datum::Text(io::output(&ctx.io_ctx(), ty, d)?))
}

/// `typinput(cstring [, typioparam oid, typmod int4])`.
fn input(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let text = match args.first() {
        Some(Datum::Text(text)) => text,
        Some(Datum::Null) => return Ok(Datum::Null),
        _ => return Err(PgError::internal("type input function expected a cstring argument")),
    };
    let typmod = match args.get(2) {
        Some(Datum::Int4(typmod)) => *typmod,
        Some(Datum::Null) => return Ok(Datum::Null),
        _ => -1,
    };
    if ctx.result_type.oid == oids::RECORD {
        // `record_in(cstring, typioparam, typmod)` names the row type in its second argument.
        let Some(Datum::Oid(row)) = args.get(1) else { return Ok(Datum::Null) };
        // PG `lookup_rowtype_tupdesc`; `record` itself is left to the record input.
        if named_type(ctx, *row)?.typtype != b'c' && *row != oids::RECORD {
            let shown = crate::names::format_type(ctx.io_ctx().env, *row, -1)?;
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("type {shown} is not composite")));
        }
        return io::input(&ctx.io_ctx(), TypeId { oid: *row, typmod }, text);
    }
    io::input(&ctx.io_ctx(), TypeId { oid: ctx.result_type.oid, typmod }, text)
}

/// `array_in(cstring, elemtype oid, typmod int4) returns anyarray` (PG `array_in`): the text is an
/// array of the element type named by the second argument, and the result is that element's array type.
fn array_input(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let text = match args.first() {
        Some(Datum::Text(text)) => text,
        Some(Datum::Null) => return Ok(Datum::Null),
        _ => return Err(PgError::internal("array_in expected a cstring argument")),
    };
    let Some(Datum::Oid(elem)) = args.get(1) else { return Ok(Datum::Null) };
    let typmod = match args.get(2) {
        Some(Datum::Int4(typmod)) => *typmod,
        _ => -1,
    };
    let env = ctx.io_ctx().env;
    // PG reads the element type's catalog row first (get_type_io_data): a missing one is an internal error.
    if env.type_info(*elem).is_none() {
        return Err(PgError::internal(format!("cache lookup failed for type {elem}")));
    }
    let array = crate::registry::array_type_of(env, *elem).ok_or_else(|| {
        let shown = crate::names::format_type(env, *elem, -1).unwrap_or_default();
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("could not find array type for data type {shown}"))
    })?;
    io::input(&ctx.io_ctx(), TypeId { oid: array, typmod }, text)
}

/// The catalog entry of a type named by an OID argument (PG `lookup_type_cache`: 42704 for an OID
/// that names no type, which includes 0).
fn named_type(ctx: &FuncCtx, oid: Oid) -> Result<crate::registry::TypeInfo> {
    ctx.io_ctx().env.type_info(oid).ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("type with OID {oid} does not exist"))
    })
}

/// `domain_in(cstring, domainType oid, typmod int4)`. The argument checks follow PG's `domain_in`;
/// the input of a real domain (base type input plus its constraints) is not implemented yet.
fn domain_input(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let Some(Datum::Oid(domain)) = args.get(1) else { return Ok(Datum::Null) };
    let info = named_type(ctx, *domain)?;
    if info.typtype != b'd' {
        let shown = crate::names::format_type(ctx.io_ctx().env, *domain, -1)?;
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("type {shown} is not a domain")));
    }
    Err(PgError::unimplemented("TYP-42", format!("domain_in for domain {}", info.name)))
}

fn typmod_input<const OID: Oid>(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let array = match args.first() {
        Some(Datum::Array(array)) => array,
        Some(Datum::Null) => return Ok(Datum::Null),
        _ => return Err(PgError::internal("typmodin function expected a cstring array")),
    };
    if array.dims.len() > 1 {
        return Err(PgError::new(SqlState(*b"2202E"), "typmod array must be one-dimensional"));
    }
    let mut mods = Vec::with_capacity(array.items.len());
    for elem in &array.items {
        let Datum::Text(text) = elem else {
            return Err(PgError::new(SqlState(*b"22004"), "typmod array must not contain nulls"));
        };
        match io::input(&ctx.io_ctx(), TypeId::of(oids::INT4), text)? {
            Datum::Int4(v) => mods.push(v),
            _ => return Err(PgError::internal("int4 input returned another type")),
        }
    }
    let (typmod, warnings) = typmod::typmod_in(OID, &mods)?;
    for warning in warnings {
        ctx.session.notice(warning);
    }
    Ok(Datum::Int4(typmod))
}

fn typmod_output<const OID: Oid>(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match args.first() {
        Some(Datum::Int4(v)) => Ok(Datum::Text(typmod::typmod_out(OID, *v)?)),
        Some(Datum::Null) => Ok(Datum::Null),
        _ => Err(PgError::internal("typmodout function expected an int4 argument")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_data::PROCS;

    #[test]
    fn io_routines_resolve_by_role_and_signature() {
        let found = |src: &str| PROCS.iter().find(|p| p.prosrc == src).is_some_and(|p| lookup(p).is_some());
        for src in ["float8send", "float8out", "int4in", "varcharin", "textout", "record_out", "numerictypmodin"] {
            assert!(found(src), "{src}");
        }
        // Receive routines take `internal`, so they have no input routine here.
        assert!(!found("float8recv"));
        // `array_in` names its result type from its element-type argument (`array_input`), so it resolves.
        assert!(found("array_in"));
    }
}
