//! Numeric <-> integer/float conversions for `numeric::funcs`.
use super::super::io::format_numeric;
use super::{
    arg, f32_of, f64_of, i16_of, i32_of, i64_of, nm, Numeric, NUMERIC_VALUE_OUT_OF_RANGE,
};
use crate::context::FuncCtx;
use crate::datum::Datum;
use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive, Zero};
use num_bigint::BigInt;
use pgarbor_common::{PgError, Result, SqlState};
use std::str::FromStr;

const FEATURE_NOT_SUPPORTED: SqlState = SqlState(*b"0A000");

/// numeric → i64 (half away from zero), PG errors per module docs.
// CONTRACT
pub fn to_i64(n: &Numeric) -> Result<i64> {
    let v = int_from_numeric(n, "bigint")?;
    v.to_i64().ok_or_else(|| PgError::new(NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
}

/// numeric → i32.
// CONTRACT
pub fn to_i32(n: &Numeric) -> Result<i32> {
    let v = int_from_numeric(n, "integer")?;
    v.to_i32().ok_or_else(|| PgError::new(NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
}

/// numeric → i16.
// CONTRACT
pub fn to_i16(n: &Numeric) -> Result<i16> {
    let v = int_from_numeric(n, "smallint")?;
    v.to_i16().ok_or_else(|| PgError::new(NUMERIC_VALUE_OUT_OF_RANGE, "smallint out of range"))
}

/// numeric → f64 (`numeric_float8`).
// CONTRACT
pub fn to_f64(n: &Numeric) -> Result<f64> {
    match n {
        Numeric::NaN => Ok(f64::NAN),
        Numeric::PosInf => Ok(f64::INFINITY),
        Numeric::NegInf => Ok(f64::NEG_INFINITY),
        Numeric::Finite(d) => {
            let text = format_numeric(n)?;
            let v = text
                .parse::<f64>()
                .map_err(|_| PgError::internal(format!("cannot parse numeric text {text} as double precision")))?;
            // float8in_internal: an infinite result, or a zero from a nonzero input, is out of range.
            if v.is_infinite() || (v == 0.0 && !d.is_zero()) {
                return Err(PgError::new(
                    NUMERIC_VALUE_OUT_OF_RANGE,
                    format!("\"{text}\" is out of range for type double precision"),
                ));
            }
            Ok(v)
        }
    }
}

/// f64 → numeric (`float8_numeric`, 15 significant digits).
// CONTRACT
pub fn from_f64(v: f64) -> Result<Numeric> {
    if v.is_nan() {
        return Ok(Numeric::NaN);
    }
    if v.is_infinite() {
        return Ok(if v < 0.0 { Numeric::NegInf } else { Numeric::PosInf });
    }
    numeric_from_g(v, 15)
}

/// f32 → numeric (`float4_numeric`, 6 significant digits).
// CONTRACT
pub fn from_f32(v: f32) -> Result<Numeric> {
    if v.is_nan() {
        return Ok(Numeric::NaN);
    }
    if v.is_infinite() {
        return Ok(if v < 0.0 { Numeric::NegInf } else { Numeric::PosInf });
    }
    numeric_from_g(f64::from(v), 6)
}

// ---------------------------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------------------------

pub(super) fn f_int2_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(Numeric::from_i64(i64::from(i16_of(arg(args, 0)?)?))))
}

pub(super) fn f_int4_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(Numeric::from_i64(i64::from(i32_of(arg(args, 0)?)?))))
}

pub(super) fn f_int8_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(Numeric::from_i64(i64_of(arg(args, 0)?)?)))
}

pub(super) fn f_float4_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(from_f32(f32_of(arg(args, 0)?)?)?))
}

pub(super) fn f_float8_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(from_f64(f64_of(arg(args, 0)?)?)?))
}

pub(super) fn f_numeric_int2(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int2(to_i16(nm(arg(args, 0)?)?)?))
}

pub(super) fn f_numeric_int4(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(to_i32(nm(arg(args, 0)?)?)?))
}

pub(super) fn f_numeric_int8(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int8(to_i64(nm(arg(args, 0)?)?)?))
}

pub(super) fn f_numeric_float4(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(to_f32(nm(arg(args, 0)?)?)?))
}

pub(super) fn f_numeric_float8(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(to_f64(nm(arg(args, 0)?)?)?))
}

/// numeric → f32 (`numeric_float4`): correctly rounded parse of the decimal text, as `float4in`.
pub(super) fn to_f32(n: &Numeric) -> Result<f32> {
    match n {
        Numeric::NaN => Ok(f32::NAN),
        Numeric::PosInf => Ok(f32::INFINITY),
        Numeric::NegInf => Ok(f32::NEG_INFINITY),
        Numeric::Finite(d) => {
            let text = format_numeric(n)?;
            let v = text
                .parse::<f32>()
                .map_err(|_| PgError::internal(format!("cannot parse numeric text {text} as real")))?;
            if v.is_infinite() || (v == 0.0 && !d.is_zero()) {
                return Err(PgError::new(
                    NUMERIC_VALUE_OUT_OF_RANGE,
                    format!("\"{text}\" is out of range for type real"),
                ));
            }
            Ok(v)
        }
    }
}

/// numeric → integer of the given width: round half away from zero, then the caller range-checks.
/// NaN / infinity → 0A000 `cannot convert NaN to <type>` / `cannot convert infinity to <type>`.
fn int_from_numeric(n: &Numeric, type_name: &str) -> Result<BigInt> {
    match n {
        Numeric::NaN => Err(PgError::new(FEATURE_NOT_SUPPORTED, format!("cannot convert NaN to {type_name}"))),
        Numeric::PosInf | Numeric::NegInf => Err(PgError::new(
            FEATURE_NOT_SUPPORTED,
            format!("cannot convert infinity to {type_name}"),
        )),
        Numeric::Finite(d) => Ok(d.with_scale_round(0, RoundingMode::HalfUp).into_bigint_and_exponent().0),
    }
}

/// C `%.{prec}g` formatting of a finite double: `prec` significant digits, trailing zeros removed.
fn format_g(v: f64, prec: usize) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() { "-0".to_string() } else { "0".to_string() };
    }
    let prec = prec.max(1);
    let sci = format!("{:.*e}", prec - 1, v.abs());
    let (mantissa, exp_text) = match sci.split_once('e') {
        Some(parts) => parts,
        None => (sci.as_str(), "0"),
    };
    let exp: i32 = exp_text.parse().unwrap_or(0);
    let all_digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let trimmed = all_digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };

    let body = if exp < -4 || exp >= prec as i32 {
        let mut s = String::with_capacity(digits.len() + 6);
        s.push_str(&digits[..1]);
        if digits.len() > 1 {
            s.push('.');
            s.push_str(&digits[1..]);
        }
        s.push('e');
        s.push(if exp < 0 { '-' } else { '+' });
        s.push_str(&format!("{:02}", exp.unsigned_abs()));
        s
    } else if exp >= 0 {
        let int_len = (exp + 1) as usize;
        if digits.len() <= int_len {
            let mut s = digits.to_string();
            s.extend(std::iter::repeat_n('0', int_len - digits.len()));
            s
        } else {
            format!("{}.{}", &digits[..int_len], &digits[int_len..])
        }
    } else {
        format!("0.{}{}", "0".repeat((-exp - 1) as usize), digits)
    };
    if v < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

/// Numeric value of `%.{prec}g` text (`float8_numeric` / `float4_numeric`).
fn numeric_from_g(v: f64, prec: usize) -> Result<Numeric> {
    let text = format_g(v, prec);
    let d = BigDecimal::from_str(&text)
        .map_err(|_| PgError::internal(format!("cannot convert {text} to numeric")))?;
    Ok(Numeric::from_decimal(d))
}
