//! Float casts, rounding, math wrappers, PRNG, hashing, `width_bucket`, and `in_range`.
use super::trig::{
    c_dacos, c_dacosd, c_dacosh, c_dasin, c_dasind, c_dasinh, c_datan, c_datan2, c_datan2d, c_datand,
    c_datanh, c_dcos, c_dcosd, c_dcosh, c_dcot, c_dcotd, c_derf, c_derfc, c_dgamma, c_dlgamma,
    c_dsin, c_dsind, c_dsinh, c_dtan, c_dtand, c_dtanh,
};
use super::{
    arg_bool, arg_f4, arg_f4w, arg_f8, arg_i2, arg_i4, arg_i8, c_dpow, div, err, log_negative,
    log_zero, mul, overflow, underflow, M_PI, RADIANS_PER_DEGREE,
};
use crate::compare;
use crate::context::FuncCtx;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};

/// One-argument function returning a float through a fallible core.
macro_rules! un_pub {
    ($($name:ident : $g:ident => $var:ident = $core:ident;)*) => {
        $(
            pub(super) fn $name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
                Ok(Datum::$var($core($g(a, 0)?)?))
            }
        )*
    };
}

macro_rules! bin_pub {
    ($($name:ident : $g0:ident, $g1:ident => $var:ident = $core:ident;)*) => {
        $(
            pub(super) fn $name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
                Ok(Datum::$var($core($g0(a, 0)?, $g1(a, 1)?)?))
            }
        )*
    };
}

// ---------------------------------------------------------------------------------------------
// Casts
// ---------------------------------------------------------------------------------------------

pub(super) fn ftod(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(f64::from(arg_f4(a, 0)?)))
}

/// PG `dtof`: float8 → float4 with overflow and underflow checks.
fn c_dtof(num: f64) -> Result<f32> {
    let result = num as f32;
    if result.is_infinite() && !num.is_infinite() {
        return Err(overflow());
    }
    if result == 0.0 && num != 0.0 {
        return Err(underflow());
    }
    Ok(result)
}

pub(super) fn dtof(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(c_dtof(arg_f8(a, 0)?)?))
}

pub(super) fn i2tod(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(f64::from(arg_i2(a, 0)?)))
}

pub(super) fn i4tod(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(f64::from(arg_i4(a, 0)?)))
}

pub(super) fn i8tod(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(arg_i8(a, 0)? as f64))
}

pub(super) fn i2tof(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(f32::from(arg_i2(a, 0)?)))
}

pub(super) fn i4tof(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(arg_i4(a, 0)? as f32))
}

pub(super) fn i8tof(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(arg_i8(a, 0)? as f32))
}

/// PG `FLOAT8_FITS_IN_INT16` after `rint`: `[-32768, 32768)`, NaN never fits.
fn to_i16(x: f64) -> Result<i16> {
    let r = x.round_ties_even();
    if !(-32768.0..32768.0).contains(&r) {
        return Err(err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "smallint out of range"));
    }
    Ok(r as i16)
}

/// PG `FLOAT8_FITS_IN_INT32` after `rint`.
fn to_i32(x: f64) -> Result<i32> {
    let r = x.round_ties_even();
    if !(-2147483648.0..2147483648.0).contains(&r) {
        return Err(err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"));
    }
    Ok(r as i32)
}

/// PG `FLOAT8_FITS_IN_INT64` after `rint`.
fn to_i64(x: f64) -> Result<i64> {
    let r = x.round_ties_even();
    if !(-9_223_372_036_854_776_000.0..9_223_372_036_854_776_000.0).contains(&r) {
        return Err(err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"));
    }
    Ok(r as i64)
}

pub(super) fn dtoi2(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int2(to_i16(arg_f8(a, 0)?)?))
}

pub(super) fn dtoi4(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(to_i32(arg_f8(a, 0)?)?))
}

pub(super) fn dtoi8(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int8(to_i64(arg_f8(a, 0)?)?))
}

pub(super) fn ftoi2(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int2(to_i16(arg_f4w(a, 0)?)?))
}

pub(super) fn ftoi4(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(to_i32(arg_f4w(a, 0)?)?))
}

pub(super) fn ftoi8(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int8(to_i64(arg_f4w(a, 0)?)?))
}

// ---------------------------------------------------------------------------------------------
// Rounding and simple math
// ---------------------------------------------------------------------------------------------

fn c_dround(x: f64) -> Result<f64> {
    Ok(x.round_ties_even())
}

fn c_dtrunc(x: f64) -> Result<f64> {
    // PG: floor for x >= 0, otherwise -floor(-x) (keeps the sign of zero as in C).
    if x >= 0.0 { Ok(x.floor()) } else { Ok(-((-x).floor())) }
}

fn c_dceil(x: f64) -> Result<f64> {
    Ok(x.ceil())
}

fn c_dfloor(x: f64) -> Result<f64> {
    Ok(x.floor())
}

fn c_dsign(x: f64) -> Result<f64> {
    Ok(if x > 0.0 {
        1.0
    } else if x < 0.0 {
        -1.0
    } else {
        0.0
    })
}

fn c_dsqrt(x: f64) -> Result<f64> {
    if x < 0.0 {
        return Err(err(
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "cannot take square root of a negative number",
        ));
    }
    let r = x.sqrt();
    if r.is_infinite() && !x.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && x != 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

fn c_dcbrt(x: f64) -> Result<f64> {
    let r = x.cbrt();
    if r.is_infinite() && !x.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && x != 0.0 {
        return Err(underflow());
    }
    Ok(r)
}



fn c_dexp(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(x);
    }
    if x.is_infinite() {
        // POSIX: exp(+Inf) = +Inf, exp(-Inf) = 0.
        return Ok(if x > 0.0 { x } else { 0.0 });
    }
    let r = x.exp();
    if r.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

fn c_dlog1(x: f64) -> Result<f64> {
    if x == 0.0 {
        return Err(log_zero());
    }
    if x < 0.0 {
        return Err(log_negative());
    }
    let r = x.ln();
    if r.is_infinite() && !x.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && x != 1.0 {
        return Err(underflow());
    }
    Ok(r)
}

fn c_dlog10(x: f64) -> Result<f64> {
    if x == 0.0 {
        return Err(log_zero());
    }
    if x < 0.0 {
        return Err(log_negative());
    }
    let r = x.log10();
    if r.is_infinite() && !x.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && x != 1.0 {
        return Err(underflow());
    }
    Ok(r)
}

fn c_degrees(x: f64) -> Result<f64> {
    div(x, RADIANS_PER_DEGREE)
}

fn c_radians(x: f64) -> Result<f64> {
    mul(x, RADIANS_PER_DEGREE)
}


// ---------------------------------------------------------------------------------------------
// Unary and binary wrappers for the math functions
// ---------------------------------------------------------------------------------------------

un_pub! {
    dround: arg_f8 => Float8 = c_dround;
    dtrunc: arg_f8 => Float8 = c_dtrunc;
    dceil: arg_f8 => Float8 = c_dceil;
    dfloor: arg_f8 => Float8 = c_dfloor;
    dsign: arg_f8 => Float8 = c_dsign;
    dsqrt: arg_f8 => Float8 = c_dsqrt;
    dcbrt: arg_f8 => Float8 = c_dcbrt;
    dexp: arg_f8 => Float8 = c_dexp;
    dlog1: arg_f8 => Float8 = c_dlog1;
    dlog10: arg_f8 => Float8 = c_dlog10;
    degrees: arg_f8 => Float8 = c_degrees;
    radians: arg_f8 => Float8 = c_radians;
    dacos: arg_f8 => Float8 = c_dacos;
    dasin: arg_f8 => Float8 = c_dasin;
    datan: arg_f8 => Float8 = c_datan;
    dcos: arg_f8 => Float8 = c_dcos;
    dsin: arg_f8 => Float8 = c_dsin;
    dtan: arg_f8 => Float8 = c_dtan;
    dcot: arg_f8 => Float8 = c_dcot;
    dacosd: arg_f8 => Float8 = c_dacosd;
    dasind: arg_f8 => Float8 = c_dasind;
    datand: arg_f8 => Float8 = c_datand;
    dcosd: arg_f8 => Float8 = c_dcosd;
    dsind: arg_f8 => Float8 = c_dsind;
    dtand: arg_f8 => Float8 = c_dtand;
    dcotd: arg_f8 => Float8 = c_dcotd;
    dsinh: arg_f8 => Float8 = c_dsinh;
    dcosh: arg_f8 => Float8 = c_dcosh;
    dtanh: arg_f8 => Float8 = c_dtanh;
    dasinh: arg_f8 => Float8 = c_dasinh;
    dacosh: arg_f8 => Float8 = c_dacosh;
    datanh: arg_f8 => Float8 = c_datanh;
    derf: arg_f8 => Float8 = c_derf;
    derfc: arg_f8 => Float8 = c_derfc;
    dgamma: arg_f8 => Float8 = c_dgamma;
    dlgamma: arg_f8 => Float8 = c_dlgamma;
}

bin_pub! {
    dpow: arg_f8, arg_f8 => Float8 = c_dpow;
    datan2: arg_f8, arg_f8 => Float8 = c_datan2;
    datan2d: arg_f8, arg_f8 => Float8 = c_datan2d;
}

pub(super) fn dpi(_a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(M_PI))
}


// ---------------------------------------------------------------------------------------------
// Random numbers (session PRNG; see `SessionContext`)
// ---------------------------------------------------------------------------------------------

pub(super) fn drandom(_a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(ctx.session.random_f64()))
}

/// PG `drandom_normal(mean, stddev)`: Box-Muller from two uniform draws in (0, 1].
pub(super) fn drandom_normal(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let mean = arg_f8(a, 0)?;
    let stddev = arg_f8(a, 1)?;
    let u1 = 1.0 - ctx.session.random_f64();
    let u2 = 1.0 - ctx.session.random_f64();
    let z = (-2.0 * u1.ln()).sqrt() * (2.0 * M_PI * u2).sin();
    Ok(Datum::Float8((stddev * z) + mean))
}

pub(super) fn setseed(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let seed = arg_f8(a, 0)?;
    if !(-1.0..=1.0).contains(&seed) || seed.is_nan() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("setseed parameter {} is out of allowed range [-1,1]", fmt_g(seed)),
        ));
    }
    ctx.session.set_seed(seed);
    // `void` is never SQL NULL: its output is the empty string (see `session_fns::void_result`).
    Ok(Datum::Text(String::new()))
}

/// C `printf("%g", v)` with the default precision of 6.
pub(super) fn fmt_g(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-Infinity".into() } else { "Infinity".into() };
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let sci = format!("{:.5e}", v);
    let Some((mant, exp)) = sci.split_once('e') else {
        return format!("{v}");
    };
    let x: i32 = exp.parse().unwrap_or(0);
    if (-4..6).contains(&x) {
        let decimals = (5 - x) as usize;
        trim_fraction_zeros(&format!("{:.*}", decimals, v))
    } else {
        let sign = if x < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", trim_fraction_zeros(mant), sign, x.unsigned_abs())
    }
}

fn trim_fraction_zeros(s: &str) -> String {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s.to_string()
    }
}


// ---------------------------------------------------------------------------------------------
// Hashing (PG hashfunc.c): equal values hash equal, -0 and 0 hash as 0, all NaNs hash as NaN
// ---------------------------------------------------------------------------------------------

pub(super) fn hashfloat4(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let key = arg_f4(a, 0)?;
    if key == 0.0 {
        return Ok(Datum::Int4(0));
    }
    // Widen to float8 so cross-type hashing matches hashfloat8.
    let mut key8 = f64::from(key);
    if key8.is_nan() {
        key8 = f64::NAN;
    }
    Ok(Datum::Int4(compare::pg_hash_bytes(&key8.to_ne_bytes())? as i32))
}

pub(super) fn hashfloat4extended(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let key = arg_f4(a, 0)?;
    let seed = arg_i8(a, 1)? as u64;
    if key == 0.0 {
        return Ok(Datum::Int8(seed as i64));
    }
    let mut key8 = f64::from(key);
    if key8.is_nan() {
        key8 = f64::NAN;
    }
    Ok(Datum::Int8(compare::pg_hash_bytes_extended(&key8.to_ne_bytes(), seed)? as i64))
}

pub(super) fn hashfloat8(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let mut key = arg_f8(a, 0)?;
    if key == 0.0 {
        return Ok(Datum::Int4(0));
    }
    if key.is_nan() {
        key = f64::NAN;
    }
    Ok(Datum::Int4(compare::pg_hash_bytes(&key.to_ne_bytes())? as i32))
}

pub(super) fn hashfloat8extended(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let mut key = arg_f8(a, 0)?;
    let seed = arg_i8(a, 1)? as u64;
    if key == 0.0 {
        return Ok(Datum::Int8(seed as i64));
    }
    if key.is_nan() {
        key = f64::NAN;
    }
    Ok(Datum::Int8(compare::pg_hash_bytes_extended(&key.to_ne_bytes(), seed)? as i64))
}


// ---------------------------------------------------------------------------------------------
// width_bucket and in_range (window frame offsets)
// ---------------------------------------------------------------------------------------------

fn bucket_err(msg: &'static str) -> PgError {
    err(SqlState(*b"2201G"), msg)
}

fn bucket_overflow() -> PgError {
    err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")
}

/// PG `width_bucket_float8`.
pub(super) fn c_width_bucket(operand: f64, bound1: f64, bound2: f64, count: i32) -> Result<i32> {
    if count <= 0 {
        return Err(bucket_err("count must be greater than zero"));
    }
    if operand.is_nan() || bound1.is_nan() || bound2.is_nan() {
        return Err(bucket_err("operand, lower bound, and upper bound cannot be NaN"));
    }
    // An infinite operand is allowed; the bounds must be finite.
    if bound1.is_infinite() || bound2.is_infinite() {
        return Err(bucket_err("lower and upper bounds must be finite"));
    }
    if bound1 < bound2 {
        if operand < bound1 {
            return Ok(0);
        }
        if operand >= bound2 {
            return count.checked_add(1).ok_or_else(bucket_overflow);
        }
        let q = if !(bound2 - bound1).is_infinite() {
            f64::from(count) * ((operand - bound1) / (bound2 - bound1))
        } else {
            f64::from(count) * ((operand / 2.0 - bound1 / 2.0) / (bound2 / 2.0 - bound1 / 2.0))
        };
        let mut result = q as i32;
        if result >= count {
            result = count - 1;
        }
        Ok(result + 1)
    } else if bound1 > bound2 {
        if operand > bound1 {
            return Ok(0);
        }
        if operand <= bound2 {
            return count.checked_add(1).ok_or_else(bucket_overflow);
        }
        let q = if !(bound1 - bound2).is_infinite() {
            f64::from(count) * ((bound1 - operand) / (bound1 - bound2))
        } else {
            f64::from(count) * ((bound1 / 2.0 - operand / 2.0) / (bound1 / 2.0 - bound2 / 2.0))
        };
        let mut result = q as i32;
        if result >= count {
            result = count - 1;
        }
        Ok(result + 1)
    } else {
        Err(bucket_err("lower bound cannot equal upper bound"))
    }
}

pub(super) fn width_bucket_float8(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let operand = arg_f8(a, 0)?;
    let bound1 = arg_f8(a, 1)?;
    let bound2 = arg_f8(a, 2)?;
    let count = arg_i4(a, 3)?;
    Ok(Datum::Int4(c_width_bucket(operand, bound1, bound2, count)?))
}

/// PG `in_range_float8_float8` / `in_range_float4_float8` (both widen to float8 first).
pub(super) fn c_in_range(val: f64, base: f64, offset: f64, sub: bool, less: bool) -> Result<bool> {
    if offset.is_nan() || offset < 0.0 {
        return Err(err(
            SqlState(*b"22013"),
            "invalid preceding or following size in window function",
        ));
    }
    if val.is_nan() {
        // NaN = NaN, and NaN is greater than any non-NaN.
        return Ok(if base.is_nan() { true } else { !less });
    } else if base.is_nan() {
        return Ok(less);
    }
    if offset.is_infinite() && base.is_infinite() && (if sub { base > 0.0 } else { base < 0.0 }) {
        return Ok(true);
    }
    let sum = if sub { base - offset } else { base + offset };
    Ok(if less { val <= sum } else { val >= sum })
}

pub(super) fn in_range_float8_float8(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let r = c_in_range(arg_f8(a, 0)?, arg_f8(a, 1)?, arg_f8(a, 2)?, arg_bool(a, 3)?, arg_bool(a, 4)?)?;
    Ok(Datum::Bool(r))
}

pub(super) fn in_range_float4_float8(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let r = c_in_range(arg_f4w(a, 0)?, arg_f4w(a, 1)?, arg_f8(a, 2)?, arg_bool(a, 3)?, arg_bool(a, 4)?)?;
    Ok(Datum::Bool(r))
}
