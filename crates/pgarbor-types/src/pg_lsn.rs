//! `pg_lsn` operators and numeric arithmetic (PostgreSQL `pg_lsn.c`). Values are `Datum::Int8`
//! holding the u64 position; text and binary I/O live in `crate::scalar::oid_types`.
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{Datum, type_mismatch};
use crate::func::{FuncImpl, ScalarFn};
use crate::numeric::{Numeric, arith};
use crate::scalar::oid_types::{hash_int8, hash_int8_ext};
use pgarbor_common::{PgError, Result, SqlState};

fn lsn(args: &[Datum], i: usize) -> Result<u64> {
    match args.get(i) {
        Some(Datum::Int8(v)) => Ok(*v as u64),
        Some(other) => Err(type_mismatch("pg_lsn", other)),
        None => Err(PgError::internal("missing pg_lsn argument")),
    }
}

fn numeric(args: &[Datum], i: usize) -> Result<&Numeric> {
    match args.get(i) {
        Some(Datum::Numeric(n)) => Ok(n),
        Some(other) => Err(type_mismatch("numeric", other)),
        None => Err(PgError::internal("missing numeric argument")),
    }
}

fn datum(v: u64) -> Datum {
    Datum::Int8(v as i64)
}

fn from_numeric(n: &Numeric) -> Result<Datum> {
    if n.is_nan() || n.is_infinite() {
        let what = if n.is_nan() { "NaN" } else { "infinity" };
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot convert {what} to pg_lsn"),
        ));
    }
    let rounded = arith::round(n, 0)?;
    let text = rounded.as_decimal().map(|d| d.with_scale(0).to_string());
    text.and_then(|t| t.parse::<u64>().ok()).map(datum).ok_or_else(|| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, "pg_lsn out of range")
    })
}

/// `lsn + n` / `lsn - n` through numeric, as PostgreSQL does it.
fn offset(position: u64, n: &Numeric, subtract: bool) -> Result<Datum> {
    if n.is_nan() {
        let message = if subtract { "cannot subtract NaN from pg_lsn" } else { "cannot add NaN to pg_lsn" };
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
    }
    let position = Numeric::from_i128(i128::from(position));
    let result = if subtract { arith::sub(&position, n)? } else { arith::add(&position, n)? };
    from_numeric(&result)
}

fn difference(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let diff = i128::from(lsn(args, 0)?) - i128::from(lsn(args, 1)?);
    Ok(Datum::Numeric(Numeric::from_i128(diff)))
}

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "pg_lsn_eq" => |a, _| Ok(Datum::Bool(lsn(a, 0)? == lsn(a, 1)?)),
        "pg_lsn_ne" => |a, _| Ok(Datum::Bool(lsn(a, 0)? != lsn(a, 1)?)),
        "pg_lsn_lt" => |a, _| Ok(Datum::Bool(lsn(a, 0)? < lsn(a, 1)?)),
        "pg_lsn_le" => |a, _| Ok(Datum::Bool(lsn(a, 0)? <= lsn(a, 1)?)),
        "pg_lsn_gt" => |a, _| Ok(Datum::Bool(lsn(a, 0)? > lsn(a, 1)?)),
        "pg_lsn_ge" => |a, _| Ok(Datum::Bool(lsn(a, 0)? >= lsn(a, 1)?)),
        "pg_lsn_cmp" => |a, _| Ok(Datum::Int4(lsn(a, 0)?.cmp(&lsn(a, 1)?) as i32)),
        "pg_lsn_larger" => |a, _| Ok(datum(lsn(a, 0)?.max(lsn(a, 1)?))),
        "pg_lsn_smaller" => |a, _| Ok(datum(lsn(a, 0)?.min(lsn(a, 1)?))),
        "pg_lsn_hash" => |a, _| Ok(Datum::Int4(hash_int8(lsn(a, 0)? as i64) as i32)),
        "pg_lsn_hash_extended" => |a, _| match a.get(1) {
            Some(Datum::Int8(seed)) => {
                Ok(Datum::Int8(hash_int8_ext(lsn(a, 0)? as i64, *seed as u64) as i64))
            }
            _ => Err(PgError::internal("pg_lsn_hash_extended needs a seed")),
        },
        "pg_lsn_mi" | "pg_wal_lsn_diff" => difference,
        "pg_lsn_pli" => |a, _| offset(lsn(a, 0)?, numeric(a, 1)?, false),
        "pg_lsn_mii" => |a, _| offset(lsn(a, 0)?, numeric(a, 1)?, true),
        "numeric_pg_lsn" => |a, _| from_numeric(numeric(a, 0)?),
        // numeric + pg_lsn is a SQL-language wrapper (empty prosrc).
        "" if proc.oid == 5023 => |a, _| offset(lsn(a, 1)?, numeric(a, 0)?, false),
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}
