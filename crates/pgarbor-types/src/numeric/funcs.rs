//! numeric SQL functions, comparisons and conversions (TYPE-05, TYPE-14). Lease TYP-12.
//!
//! PG18 reference: `src/backend/utils/adt/numeric.c`.
//! Owned procs (ImplModule::Numeric; `grep 'module: ImplModule::Numeric' src/catalog_data/procs.rs`):
//! `numeric_add numeric_sub numeric_mul numeric_div numeric_div_trunc numeric_mod numeric_uminus
//! numeric_uplus numeric_abs numeric_sign numeric_round numeric_trunc numeric_ceil numeric_floor
//! numeric_sqrt numeric_exp numeric_ln numeric_log numeric_power numeric_fac (factorial(int8))
//! numeric_gcd numeric_lcm numeric_scale numeric_min_scale numeric_trim_scale numeric_inc
//! numeric_larger numeric_smaller numeric_eq/ne/lt/le/gt/ge numeric_cmp hash_numeric(+extended)
//! numeric_random (random(min numeric, max numeric)) width_bucket_numeric in_range_numeric_numeric
//! int2_numeric int4_numeric int8_numeric float4_numeric float8_numeric numeric_int2 numeric_int4
//! numeric_int8 numeric_float4 numeric_float8`, and the SQL-language builtins (match by `proc.oid`):
//! `round(numeric)` (1708) = round(x, 0), `trunc(numeric)` (1710), `log(numeric)` (1741) = log10,
//! `log10(numeric)` (1481).
//!
//! Wrappers delegate to `arith` / `transcendental`. Semantics (oracle-verified):
//! - numeric → int2/int4/int8 rounds half away from zero (2.5 → 3, -2.5 → -3); out of range →
//!   22003 `smallint out of range` / `integer out of range` / `bigint out of range`;
//!   NaN → 0A000 `cannot convert NaN to smallint|integer|bigint`; ±Inf → 0A000
//!   `cannot convert infinity to smallint|integer|bigint`.
//! - float8 → numeric: NaN → NaN, ±inf → ±Infinity, finite → text of `%.15g` (DBL_DIG) parsed as
//!   numeric: `0.1::float8::numeric` = 0.1, `(1/3::float8)::numeric` = 0.333333333333333,
//!   `1e20::float8::numeric` = 100000000000000000000, `1.23456789e-7` → 0.000000123456789.
//!   float4 → numeric uses `%.6g` (FLT_DIG): `1.1::float4::numeric` = 1.1.
//! - numeric → float8/float4: correctly rounded parse of the decimal text; NaN/Inf map to IEEE;
//!   overflow → 22003 `value out of range: overflow`.
//! - `scale(1.50)` = 2 (NULL for NaN/Inf); `min_scale(1.500)` = 1; `trim_scale(1.500)` = 1.5.
//! - `factorial(n)`: n < 0 → 22003 `factorial of a negative number is undefined`;
//!   `factorial(20)` = 2432902008176640000. gcd/lcm per numeric.c (`gcd(12.5, 7.5)` = 2.5,
//!   `lcm(1.5, 2.5)` = 7.5; result dscale = max of input dscales).
//! - `width_bucket(5.35, 0.024, 10.06, 5)` = 3; count <= 0 → 2201G
//!   `count must be greater than zero`; bounds equal → 2201G `lower bound cannot equal upper bound`;
//!   NaN operand → 2201G `operand, lower bound, and upper bound cannot be NaN`.
use super::io::format_numeric;
use super::{arith, transcendental, Numeric};
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::func::{FuncImpl, ScalarFn};
use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive, Zero};
use num_bigint::{BigInt, Sign};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;
use std::str::FromStr;

const NUMERIC_VALUE_OUT_OF_RANGE: SqlState = SqlState(*b"22003");
const FEATURE_NOT_SUPPORTED: SqlState = SqlState(*b"0A000");
const INVALID_PARAMETER_VALUE: SqlState = SqlState(*b"22023");
const INVALID_PRECEDING_OR_FOLLOWING_SIZE: SqlState = SqlState(*b"22013");
const INVALID_ARGUMENT_FOR_WIDTH_BUCKET: SqlState = SqlState(*b"2201G");

/// Largest n with a representable `factorial(n)` (PG `numeric_fac` limit).
const FACTORIAL_MAX: i64 = 32177;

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

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    // SQL-language builtins have no C symbol: they are matched by OID.
    let f: ScalarFn = match proc.oid {
        1708 => f_round_sql,
        1710 => f_trunc_sql,
        1481 => f_log10_sql_named,
        1741 => f_log_sql_named,
        _ => match proc.prosrc {
            "hash_numeric" => f_hash_numeric,
            "hash_numeric_extended" => f_hash_numeric_extended,
            "numeric_fac" => f_factorial,
            "numeric_abs" => f_abs,
            "numeric_inc" => f_inc,
            "numeric_sign" => f_sign,
            "numeric_round" => f_round,
            "numeric_trunc" => f_trunc,
            "numeric_ceil" => f_ceil,
            "numeric_floor" => f_floor,
            "numeric_eq" => f_eq,
            "numeric_ne" => f_ne,
            "numeric_gt" => f_gt,
            "numeric_ge" => f_ge,
            "numeric_lt" => f_lt,
            "numeric_le" => f_le,
            "numeric_add" => f_add,
            "numeric_sub" => f_sub,
            "numeric_mul" => f_mul,
            "numeric_div" => f_div,
            "numeric_mod" => f_mod,
            "numeric_div_trunc" => f_div_trunc,
            "numeric_uminus" => f_uminus,
            "numeric_uplus" => f_uplus,
            "numeric_sqrt" => f_sqrt,
            "numeric_exp" => f_exp,
            "numeric_ln" => f_ln,
            "numeric_log" => f_log,
            "numeric_power" => f_power,
            "numeric_smaller" => f_smaller,
            "numeric_larger" => f_larger,
            "numeric_cmp" => f_cmp,
            "int2_numeric" => f_int2_numeric,
            "int4_numeric" => f_int4_numeric,
            "int8_numeric" => f_int8_numeric,
            "float4_numeric" => f_float4_numeric,
            "float8_numeric" => f_float8_numeric,
            "numeric_int2" => f_numeric_int2,
            "numeric_int4" => f_numeric_int4,
            "numeric_int8" => f_numeric_int8,
            "numeric_float4" => f_numeric_float4,
            "numeric_float8" => f_numeric_float8,
            "width_bucket_numeric" => f_width_bucket,
            "numeric_scale" => f_scale,
            "numeric_min_scale" => f_min_scale,
            "numeric_trim_scale" => f_trim_scale,
            "in_range_numeric_numeric" => f_in_range,
            "numeric_gcd" => f_gcd,
            "numeric_lcm" => f_lcm,
            "numeric_random" => f_random,
            _ => return None,
        },
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a Numeric-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-12", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument access helpers. Arguments arrive already coerced to the declared types, so a mismatch
// is an internal error (XX000), never a panic.
// ---------------------------------------------------------------------------------------------

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    match args.get(i) {
        Some(d) => Ok(d),
        None => Err(PgError::internal(format!("numeric function: missing argument {i}"))),
    }
}

fn bad_arg(expected: &str, got: &Datum) -> PgError {
    PgError::internal(format!("numeric function: expected {expected} argument, got {got:?}"))
}

fn nm(d: &Datum) -> Result<&Numeric> {
    match d {
        Datum::Numeric(n) => Ok(n),
        other => Err(bad_arg("numeric", other)),
    }
}

fn i16_of(d: &Datum) -> Result<i16> {
    match d {
        Datum::Int2(v) => Ok(*v),
        other => Err(bad_arg("smallint", other)),
    }
}

fn i32_of(d: &Datum) -> Result<i32> {
    match d {
        Datum::Int4(v) => Ok(*v),
        other => Err(bad_arg("integer", other)),
    }
}

fn i64_of(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        other => Err(bad_arg("bigint", other)),
    }
}

fn f32_of(d: &Datum) -> Result<f32> {
    match d {
        Datum::Float4(v) => Ok(*v),
        other => Err(bad_arg("real", other)),
    }
}

fn f64_of(d: &Datum) -> Result<f64> {
    match d {
        Datum::Float8(v) => Ok(*v),
        other => Err(bad_arg("double precision", other)),
    }
}

fn bool_of(d: &Datum) -> Result<bool> {
    match d {
        Datum::Bool(v) => Ok(*v),
        other => Err(bad_arg("boolean", other)),
    }
}

macro_rules! num_binary {
    ($name:ident, $op:path) => {
        fn $name(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
            let a = nm(arg(args, 0)?)?;
            let b = nm(arg(args, 1)?)?;
            Ok(Datum::Numeric($op(a, b)?))
        }
    };
}

macro_rules! num_unary {
    ($name:ident, $op:path) => {
        fn $name(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
            let a = nm(arg(args, 0)?)?;
            Ok(Datum::Numeric($op(a)?))
        }
    };
}

macro_rules! num_compare {
    ($name:ident, $pred:expr) => {
        fn $name(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
            let a = nm(arg(args, 0)?)?;
            let b = nm(arg(args, 1)?)?;
            let pred: fn(Ordering) -> bool = $pred;
            Ok(Datum::Bool(pred(a.pg_cmp(b))))
        }
    };
}

num_binary!(f_add, arith::add);
num_binary!(f_sub, arith::sub);
num_binary!(f_mul, arith::mul);
num_binary!(f_div, arith::div);
num_binary!(f_mod, arith::modulo);
num_binary!(f_div_trunc, arith::div_trunc);
num_binary!(f_power, transcendental::power);
num_binary!(f_log, transcendental::log);

num_unary!(f_uminus, arith::neg);
num_unary!(f_abs, arith::abs);

/// `numeric_inc(x)`: `x + 1` through `add_var`, so the result keeps the scale of `x`; NaN and the
/// infinities pass through `add` unchanged.
fn f_inc(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    Ok(Datum::Numeric(arith::add(a, &Numeric::from_i64(1))?))
}
num_unary!(f_sign, arith::sign);
num_unary!(f_ceil, arith::ceil);
num_unary!(f_floor, arith::floor);
num_unary!(f_sqrt, transcendental::sqrt);
num_unary!(f_exp, transcendental::exp);
num_unary!(f_ln, transcendental::ln);
num_unary!(f_log10, transcendental::log10);

num_compare!(f_eq, |o: Ordering| o == Ordering::Equal);
num_compare!(f_ne, |o: Ordering| o != Ordering::Equal);
num_compare!(f_gt, |o: Ordering| o == Ordering::Greater);
num_compare!(f_ge, |o: Ordering| o != Ordering::Less);
num_compare!(f_lt, |o: Ordering| o == Ordering::Less);
num_compare!(f_le, |o: Ordering| o != Ordering::Greater);

fn f_uplus(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(nm(arg(args, 0)?)?.clone()))
}

fn f_round(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    let s = i32_of(arg(args, 1)?)?;
    Ok(Datum::Numeric(arith::round(a, s)?))
}

fn f_trunc(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    let s = i32_of(arg(args, 1)?)?;
    Ok(Datum::Numeric(arith::trunc(a, s)?))
}

/// SQL-language `round(numeric)` = round(x, 0).
fn f_round_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    Ok(Datum::Numeric(arith::round(a, 0)?))
}

/// SQL-language `log(numeric)` and `log10(numeric)` are `log(10, $1)` in PG's system_functions.sql,
/// so an error they raise carries the CONTEXT line of that SQL function.
fn f_log_sql_named(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    f_log10(args, ctx).map_err(|e| e.with_context_line("SQL function \"log\" statement 1"))
}

fn f_log10_sql_named(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    f_log10(args, ctx).map_err(|e| e.with_context_line("SQL function \"log10\" statement 1"))
}

/// SQL-language `trunc(numeric)` = trunc(x, 0).
fn f_trunc_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    Ok(Datum::Numeric(arith::trunc(a, 0)?))
}

fn f_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    let b = nm(arg(args, 1)?)?;
    Ok(Datum::Numeric(if a.pg_cmp(b) == Ordering::Less { a.clone() } else { b.clone() }))
}

fn f_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    let b = nm(arg(args, 1)?)?;
    Ok(Datum::Numeric(if a.pg_cmp(b) == Ordering::Greater { a.clone() } else { b.clone() }))
}

fn f_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = nm(arg(args, 0)?)?;
    let b = nm(arg(args, 1)?)?;
    let v = match a.pg_cmp(b) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(v))
}

// ---------------------------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------------------------

fn f_int2_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(Numeric::from_i64(i64::from(i16_of(arg(args, 0)?)?))))
}

fn f_int4_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(Numeric::from_i64(i64::from(i32_of(arg(args, 0)?)?))))
}

fn f_int8_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(Numeric::from_i64(i64_of(arg(args, 0)?)?)))
}

fn f_float4_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(from_f32(f32_of(arg(args, 0)?)?)?))
}

fn f_float8_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Numeric(from_f64(f64_of(arg(args, 0)?)?)?))
}

fn f_numeric_int2(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int2(to_i16(nm(arg(args, 0)?)?)?))
}

fn f_numeric_int4(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(to_i32(nm(arg(args, 0)?)?)?))
}

fn f_numeric_int8(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int8(to_i64(nm(arg(args, 0)?)?)?))
}

fn f_numeric_float4(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(to_f32(nm(arg(args, 0)?)?)?))
}

fn f_numeric_float8(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(to_f64(nm(arg(args, 0)?)?)?))
}

/// numeric → f32 (`numeric_float4`): correctly rounded parse of the decimal text, as `float4in`.
fn to_f32(n: &Numeric) -> Result<f32> {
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

// ---------------------------------------------------------------------------------------------
// Scale functions
// ---------------------------------------------------------------------------------------------

/// Display scale (dscale) of a finite value.
fn dscale_of(d: &BigDecimal) -> i64 {
    d.as_bigint_and_exponent().1.max(0)
}

/// `get_min_scale`: the fewest fractional digits that represent the value exactly.
fn min_scale_of(d: &BigDecimal) -> i64 {
    let (digits, scale) = d.as_bigint_and_exponent();
    if digits.sign() == Sign::NoSign {
        return 0;
    }
    let text = digits.magnitude().to_string();
    let trailing_zeros = text.bytes().rev().take_while(|&b| b == b'0').count() as i64;
    (scale - trailing_zeros).max(0)
}

fn f_scale(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match nm(arg(args, 0)?)? {
        Numeric::Finite(d) => Ok(Datum::Int4(dscale_of(d) as i32)),
        _ => Ok(Datum::Null),
    }
}

fn f_min_scale(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match nm(arg(args, 0)?)? {
        Numeric::Finite(d) => Ok(Datum::Int4(min_scale_of(d) as i32)),
        _ => Ok(Datum::Null),
    }
}

fn f_trim_scale(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match nm(arg(args, 0)?)? {
        Numeric::Finite(d) => {
            // Every removed fractional digit is zero, so this truncation is exact.
            let scale = min_scale_of(d);
            Ok(Datum::Numeric(Numeric::Finite(d.with_scale(scale))))
        }
        other => Ok(Datum::Numeric(other.clone())),
    }
}

// ---------------------------------------------------------------------------------------------
// factorial, gcd, lcm
// ---------------------------------------------------------------------------------------------

fn f_factorial(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let n = i64_of(arg(args, 0)?)?;
    if n < 0 {
        return Err(PgError::new(NUMERIC_VALUE_OUT_OF_RANGE, "factorial of a negative number is undefined"));
    }
    if n <= 1 {
        return Ok(Datum::Numeric(Numeric::from_i64(1)));
    }
    if n > FACTORIAL_MAX {
        return Err(PgError::new(NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format"));
    }
    let mut acc = BigInt::from(1);
    for k in 2..=n {
        acc *= BigInt::from(k);
    }
    Ok(Datum::Numeric(Numeric::from_decimal(BigDecimal::from(acc))))
}

/// Align two decimals to their common scale and return the unscaled integers.
fn align(a: &BigDecimal, b: &BigDecimal) -> (BigInt, BigInt, i64) {
    let s = dscale_of(a).max(dscale_of(b));
    let ai = a.with_scale(s).into_bigint_and_exponent().0;
    let bi = b.with_scale(s).into_bigint_and_exponent().0;
    (ai, bi, s)
}

/// Exact remainder `a mod b` of non-negative finite decimals (`b` nonzero).
fn exact_rem(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    let (ai, bi, s) = align(a, b);
    BigDecimal::new(ai % bi, s)
}

/// `gcd_var`: Euclid on absolute values; result dscale = max of the input dscales.
fn gcd_dec(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    let res_scale = dscale_of(a).max(dscale_of(b));
    let mut x = a.abs();
    let mut y = b.abs();
    if x < y {
        std::mem::swap(&mut x, &mut y);
    }
    // Here x >= y.
    let g = if y.is_zero() {
        x
    } else {
        loop {
            let r = exact_rem(&x, &y);
            if r.is_zero() {
                break y;
            }
            x = y;
            y = r;
        }
    };
    g.with_scale(res_scale)
}

fn f_gcd(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match (nm(arg(args, 0)?)?, nm(arg(args, 1)?)?) {
        (Numeric::Finite(x), Numeric::Finite(y)) => Ok(Datum::Numeric(Numeric::Finite(gcd_dec(x, y)))),
        _ => Ok(Datum::Numeric(Numeric::NaN)),
    }
}

fn f_lcm(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match (nm(arg(args, 0)?)?, nm(arg(args, 1)?)?) {
        (Numeric::Finite(x), Numeric::Finite(y)) => {
            let res_scale = dscale_of(x).max(dscale_of(y));
            if x.is_zero() || y.is_zero() {
                return Ok(Datum::Numeric(Numeric::Finite(BigDecimal::from(0i64).with_scale(res_scale))));
            }
            // lcm(x, y) = |y * (x / gcd(x, y))|; x / gcd is an exact integer.
            let g = gcd_dec(x, y);
            let (xi, gi, _) = align(x, &g);
            let q = xi / gi;
            let (yi, sy) = y.as_bigint_and_exponent();
            let prod = BigDecimal::new(yi, sy) * BigDecimal::new(q, 0);
            // The product is stored like any other result: past the digit limit it overflows
            // (`lcm(9999 * 10^131068 + (10^131068 - 1), 2)` in PostgreSQL's numeric test).
            let res = Numeric::Finite(prod.abs().with_scale(res_scale));
            Ok(Datum::Numeric(arith::check_range(res)?))
        }
        _ => Ok(Datum::Numeric(Numeric::NaN)),
    }
}


#[path = "funcs_range_hash.rs"]
mod range_hash;
#[cfg(test)]
#[path = "funcs_tests.rs"]
mod tests;

pub use self::range_hash::nbase_groups;
pub(crate) use self::range_hash::hash_value;
use self::range_hash::{f_hash_numeric, f_hash_numeric_extended, f_in_range, f_random, f_width_bucket};
#[cfg(test)]
use self::range_hash::in_range;
