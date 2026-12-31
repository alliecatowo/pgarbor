//! Function implementations for `ImplModule::OidTypes`.
use super::*;

macro_rules! cmp_fn {
    ($name:ident, $get:ident, $op:tt) => {
        fn $name(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
            Ok(Datum::Bool($get(args, 0)? $op $get(args, 1)?))
        }
    };
}

cmp_fn!(oid_eq, arg_u32, ==);
cmp_fn!(oid_ne, arg_u32, !=);
cmp_fn!(oid_lt, arg_u32, <);
cmp_fn!(oid_le, arg_u32, <=);
cmp_fn!(oid_gt, arg_u32, >);
cmp_fn!(oid_ge, arg_u32, >=);
cmp_fn!(xid8_eq, arg_u64, ==);
cmp_fn!(xid8_ne, arg_u64, !=);
cmp_fn!(xid8_lt, arg_u64, <);
cmp_fn!(xid8_le, arg_u64, <=);
cmp_fn!(xid8_gt, arg_u64, >);
cmp_fn!(xid8_ge, arg_u64, >=);

macro_rules! vec_cmp_fn {
    ($name:ident, $op:tt) => {
        fn $name(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
            let c = vector_cmp(arg_vec(args, 0)?, arg_vec(args, 1)?)?;
            Ok(Datum::Bool(c $op 0))
        }
    };
}

vec_cmp_fn!(oidvector_ne, !=);
vec_cmp_fn!(oidvector_lt, <);
vec_cmp_fn!(oidvector_le, <=);
vec_cmp_fn!(oidvector_eq, ==);
vec_cmp_fn!(oidvector_ge, >=);
vec_cmp_fn!(oidvector_gt, >);

fn btoidcmp(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int4(ord_i32(arg_u32(args, 0)?, arg_u32(args, 1)?)))
}

fn xid8cmp(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int4(ord_i32(arg_u64(args, 0)?, arg_u64(args, 1)?)))
}

fn btoidvectorcmp(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int4(vector_cmp(arg_vec(args, 0)?, arg_vec(args, 1)?)?))
}

fn oidlarger(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Oid(arg_u32(args, 0)?.max(arg_u32(args, 1)?)))
}

fn oidsmaller(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Oid(arg_u32(args, 0)?.min(arg_u32(args, 1)?)))
}

fn xid8_larger(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int8(arg_u64(args, 0)?.max(arg_u64(args, 1)?) as i64))
}

fn xid8_smaller(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int8(arg_u64(args, 0)?.min(arg_u64(args, 1)?) as i64))
}

/// `i8tooid`: int8 → oid, only for values in [0, 2^32).
fn i8tooid(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    let v = arg_u64(args, 0)? as i64;
    if v < 0 || v > i64::from(u32::MAX) {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "OID out of range"));
    }
    Ok(Datum::Oid(v as u32))
}

fn oidtoi8(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int8(i64::from(arg_u32(args, 0)?)))
}

/// `xid8toxid`: the low 32 bits of the full transaction id.
fn xid8toxid(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Oid(arg_u64(args, 0)? as u32))
}

fn hash_oid(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int4(hash_uint32(arg_u32(args, 0)?) as i32))
}

fn hash_oid_ext(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int8(hash_uint32_ext(arg_u32(args, 0)?, arg_u64(args, 1)?) as i64))
}

fn hash_oidvector(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    let bytes = oidvector_bytes(arg_vec(args, 0)?)?;
    Ok(Datum::Int4(hash_bytes(&bytes) as i32))
}

fn hash_oidvector_ext(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    let bytes = oidvector_bytes(arg_vec(args, 0)?)?;
    Ok(Datum::Int8(hash_bytes_ext(&bytes, arg_u64(args, 1)?) as i64))
}

fn hash_xid8(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int4(hash_int8(arg_u64(args, 0)? as i64) as i32))
}

fn hash_xid8_ext(args: &[Datum], _ctx: &FuncCtx<'_>) -> Result<Datum> {
    Ok(Datum::Int8(hash_int8_ext(arg_u64(args, 0)? as i64, arg_u64(args, 1)?) as i64))
}

/// Function registry hook (see `crate::func`). Every OidTypes proc is matched by its C symbol.
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "xideq" | "cideq" | "oideq" => oid_eq,
        "xidneq" | "oidne" => oid_ne,
        "oidlt" => oid_lt,
        "oidle" => oid_le,
        "oidgt" => oid_gt,
        "oidge" => oid_ge,
        "btoidcmp" => btoidcmp,
        "btoidvectorcmp" => btoidvectorcmp,
        "oidvectorne" => oidvector_ne,
        "oidvectorlt" => oidvector_lt,
        "oidvectorle" => oidvector_le,
        "oidvectoreq" => oidvector_eq,
        "oidvectorge" => oidvector_ge,
        "oidvectorgt" => oidvector_gt,
        "hashoid" | "hashxid" | "hashcid" => hash_oid,
        "hashoidextended" | "hashxidextended" | "hashcidextended" => hash_oid_ext,
        "hashoidvector" => hash_oidvector,
        "hashoidvectorextended" => hash_oidvector_ext,
        "i8tooid" => i8tooid,
        "oidtoi8" => oidtoi8,
        "oidlarger" => oidlarger,
        "oidsmaller" => oidsmaller,
        "xid8toxid" => xid8toxid,
        "xid8eq" => xid8_eq,
        "xid8ne" => xid8_ne,
        "xid8lt" => xid8_lt,
        "xid8le" => xid8_le,
        "xid8gt" => xid8_gt,
        "xid8ge" => xid8_ge,
        "xid8cmp" => xid8cmp,
        "xid8_larger" => xid8_larger,
        "xid8_smaller" => xid8_smaller,
        "hashxid8" => hash_xid8,
        "hashxid8extended" => hash_xid8_ext,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for an OidTypes-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-08", format!("function {}", proc.name))
}
