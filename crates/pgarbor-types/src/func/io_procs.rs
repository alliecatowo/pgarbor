//! Type send routines called as SQL functions: `float8send(float8)`, `int4send(int4)`, `textsend(text)`.
//!
//! The generated proc table gives these procs `ImplModule::Unsupported` because type I/O is normally
//! reached through `crate::io`. A proc belongs here when it is the `typsend` routine of its single
//! argument type and returns `bytea`, which is exactly what PostgreSQL's `send` functions are. The
//! implementation is `crate::io::send` on the argument type, so it matches `typsend` by construction.

use super::{FuncImpl, ScalarFn};
use crate::catalog_data::{BuiltinProc, TYPES};
use crate::context::FuncCtx;
use crate::datum::{Datum, TypeId};
use crate::io;
use pgarbor_common::{Oid, PgError, Result};

/// `bytea`, the return type of every `typsend` routine.
const BYTEA: Oid = 17;

/// Matches a proc whose `prosrc` is the `typsend` routine of its one argument type.
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    if proc.ret != BYTEA || proc.nargs != 1 {
        return None;
    }
    let arg = *proc.arg_types.first()?;
    let ty = TYPES.iter().find(|t| t.oid == arg)?;
    // The array, range and record routines serve a pseudo-type argument.
    if ty.send != proc.prosrc && !["array_send", "range_send", "multirange_send"].contains(&proc.prosrc) {
        return None;
    }
    let f: ScalarFn = send;
    Some(FuncImpl::Scalar(f))
}

fn send(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let [d] = args else {
        return Err(PgError::internal("send function called with an unexpected argument count"));
    };
    if d.is_null() {
        return Ok(Datum::Null);
    }
    let ty: TypeId = *ctx
        .arg_types
        .first()
        .ok_or_else(|| PgError::internal("send function called without a resolved argument type"))?;
    let bytes = io::send(&ctx.io_ctx(), ty, d)?;
    Ok(Datum::Bytea(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_data::PROCS;

    #[test]
    fn typsend_routines_resolve_and_other_io_routines_do_not() {
        let send = PROCS.iter().find(|p| p.prosrc == "float8send");
        assert!(send.is_some_and(|p| lookup(p).is_some()));
        let out = PROCS.iter().find(|p| p.prosrc == "float8out");
        assert!(out.is_some_and(|p| lookup(p).is_none()));
    }
}
