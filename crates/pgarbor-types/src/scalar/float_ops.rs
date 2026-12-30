//! Float operators, casts and math functions (TYPE-14). Lease TYP-07.
//!
//! PG18 reference: `src/backend/utils/adt/float.c`, `src/include/utils/float.h`.
//! Owned procs (ImplModule::FloatOps; `grep 'module: ImplModule::FloatOps' src/catalog_data/procs.rs`):
//! - arithmetic `float{4,8}{pl,mi,mul,div}`, mixed `float48*`/`float84*`, `float{4,8}{um,up,abs}`,
//!   `float{4,8}{larger,smaller}`; comparison `float{4,8}{eq,ne,lt,le,gt,ge}`, `float48eq`...,
//!   `btfloat{4,8}cmp`, `btfloat48cmp`, `btfloat84cmp`; `hashfloat4/8(+extended)`;
//! - casts `ftod dtof i2tod i4tod i8tod i2tof i4tof i8tof dtoi2 dtoi4 dtoi8 ftoi2 ftoi4 ftoi8`;
//! - math `dround dtrunc dceil dfloor dsign dsqrt dcbrt dpow dexp dlog1 (ln) dlog10 dpi radians degrees`,
//!   trig `dsin dcos dtan dcot dasin dacos datan datan2` + degree variants `dsind dcosd dtand dcotd dasind dacosd datand datan2d`,
//!   hyperbolic `dsinh dcosh dtanh dasinh dacosh datanh`, `derf derfc dgamma dlgamma`;
//! - `drandom` (`random()` = `ctx.session.random_f64()`), `drandom_normal(mean, stddev)` (Box-Muller from
//!   two `random_f64` draws), `setseed` (arg outside [-1,1] → 22023
//!   `setseed parameter %g is out of allowed range [-1,1]`; else `ctx.session.set_seed`, returns void = empty text, not NULL);
//! - `width_bucket_float8`, `in_range_float{4,8}_float8`.
//!
//! Semantics (oracle-verified, PG `float_overflow_error` etc.):
//! - Comparison treats NaN as EQUAL to NaN and GREATER than every other value (including +Infinity);
//!   `-0 = 0`. (`'NaN'::float8 > 'Infinity'` is true.)
//! - Overflow: a finite-inputs operation producing ±inf → 22003 `value out of range: overflow`;
//!   a nonzero-inputs result of exactly 0 → 22003 `value out of range: underflow`
//!   (`1e-300::float8 * 1e-300`). Subnormal results are allowed (`1e-308 * 1e-10` → `1e-318`).
//! - Division by zero (`/`): 22012 `division by zero`, including `0.0/0`; but `'NaN'::float8 / 0` = NaN
//!   (PG `float8_div`: error only when `val2 == 0.0 && !isnan(val1)`).
//! - float → int casts round half to EVEN (`rint`): 1.5→2, 2.5→2, -2.5→-2; NaN or out of range →
//!   22003 `integer out of range` / `smallint out of range` / `bigint out of range`.
//! - `round(float8)` = rint (half even; `round(-0.5::float8)` = `-0`). `trunc`/`ceil`/`floor` as C.
//! - `sqrt` of negative → 2201F `cannot take square root of a negative number`; `ln`/`log10` of 0 →
//!   2201E `cannot take logarithm of zero`, of negative → 2201E `cannot take logarithm of a negative number`.
//! - `power`: `0 ^ negative` → 2201F `zero raised to a negative power is undefined`; negative base with
//!   non-integer exponent → 2201F `a negative number raised to a non-integer power yields a complex result`;
//!   PG18 also special-cases NaN/inf inputs per POSIX `pow` (see `dpow`).
//! - Trig input out of domain (`asin(2)`) → 22003 `input is out of range`.
//! - Known libm difference: glibc `cbrt(27)` prints `3.0000000000000004` in the oracle; Rust's `cbrt`
//!   returns exactly 3. Use `f64::cbrt` anyway and record the mismatch in the assumption ledger.
//!
//! Implementation notes (TYP-07):
//! - Transcendental and special functions use the platform libm, which is what PostgreSQL calls on the
//!   oracle host. `erf`, `erfc`, `tgamma` and `lgamma` are not in Rust's `std`, so they are declared
//!   from libm (see `libm_special`). Errno-based checks in PG (`ERANGE`/`EDOM`) are not observable
//!   here; the same conditions are detected from the result (inf, NaN, or 0 for nonzero input).
//! - Hashing uses `compare::pg_hash_bytes` / `pg_hash_bytes_extended` (PG `hash_any`), over the
//!   native-endian bytes of the widened value, exactly as `hashfunc.c` does.

use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum};
use crate::func::{FuncImpl, ScalarFn};
use pgarbor_common::{PgError, Result, SqlState};
use std::ops::{Add, Div, Mul, Neg, Sub};

/// Radians per degree, PG `RADIANS_PER_DEGREE` (`float.h`).
const RADIANS_PER_DEGREE: f64 = 0.017_453_292_519_943_295;
/// PG `M_PI`.
const M_PI: f64 = std::f64::consts::PI;

// ---------------------------------------------------------------------------------------------
// Registry hook
// ---------------------------------------------------------------------------------------------

/// Function registry hook: map `proc.prosrc` to an implementation (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "float4pl" => float4pl,
        "float4mi" => float4mi,
        "float4mul" => float4mul,
        "float4div" => float4div,
        "float4um" => float4um,
        "float4abs" => float4abs,
        "float4up" => float4up,
        "float4larger" => float4larger,
        "float4smaller" => float4smaller,
        "float4eq" => float4eq,
        "float4ne" => float4ne,
        "float4lt" => float4lt,
        "float4le" => float4le,
        "float4gt" => float4gt,
        "float4ge" => float4ge,
        "btfloat4cmp" => btfloat4cmp,
        "float8pl" => float8pl,
        "float8mi" => float8mi,
        "float8mul" => float8mul,
        "float8div" => float8div,
        "float8um" => float8um,
        "float8abs" => float8abs,
        "float8up" => float8up,
        "float8larger" => float8larger,
        "float8smaller" => float8smaller,
        "float8eq" => float8eq,
        "float8ne" => float8ne,
        "float8lt" => float8lt,
        "float8le" => float8le,
        "float8gt" => float8gt,
        "float8ge" => float8ge,
        "btfloat8cmp" => btfloat8cmp,
        "float48pl" => float48pl,
        "float48mi" => float48mi,
        "float48mul" => float48mul,
        "float48div" => float48div,
        "float84pl" => float84pl,
        "float84mi" => float84mi,
        "float84mul" => float84mul,
        "float84div" => float84div,
        "float48eq" => float48eq,
        "float48ne" => float48ne,
        "float48lt" => float48lt,
        "float48le" => float48le,
        "float48gt" => float48gt,
        "float48ge" => float48ge,
        "float84eq" => float84eq,
        "float84ne" => float84ne,
        "float84lt" => float84lt,
        "float84le" => float84le,
        "float84gt" => float84gt,
        "float84ge" => float84ge,
        "btfloat48cmp" => btfloat48cmp,
        "btfloat84cmp" => btfloat84cmp,
        "ftod" => ftod,
        "dtof" => dtof,
        "i2tod" => i2tod,
        "i4tod" => i4tod,
        "i8tod" => i8tod,
        "i2tof" => i2tof,
        "i4tof" => i4tof,
        "i8tof" => i8tof,
        "dtoi2" => dtoi2,
        "dtoi4" => dtoi4,
        "dtoi8" => dtoi8,
        "ftoi2" => ftoi2,
        "ftoi4" => ftoi4,
        "ftoi8" => ftoi8,
        "dround" => dround,
        "dtrunc" => dtrunc,
        "dceil" => dceil,
        "dfloor" => dfloor,
        "dsign" => dsign,
        "dsqrt" => dsqrt,
        "dcbrt" => dcbrt,
        "dpow" => dpow,
        "dexp" => dexp,
        "dlog1" => dlog1,
        "dlog10" => dlog10,
        "dacos" => dacos,
        "dasin" => dasin,
        "datan" => datan,
        "datan2" => datan2,
        "dcos" => dcos,
        "dcot" => dcot,
        "dsin" => dsin,
        "dtan" => dtan,
        "dsind" => dsind,
        "dcosd" => dcosd,
        "dtand" => dtand,
        "dcotd" => dcotd,
        "dasind" => dasind,
        "dacosd" => dacosd,
        "datand" => datand,
        "datan2d" => datan2d,
        "degrees" => degrees,
        "radians" => radians,
        "dpi" => dpi,
        "dsinh" => dsinh,
        "dcosh" => dcosh,
        "dtanh" => dtanh,
        "dasinh" => dasinh,
        "dacosh" => dacosh,
        "datanh" => datanh,
        "derf" => derf,
        "derfc" => derfc,
        "dgamma" => dgamma,
        "dlgamma" => dlgamma,
        "drandom" => drandom,
        "drandom_normal" => drandom_normal,
        "setseed" => setseed,
        "width_bucket_float8" => width_bucket_float8,
        "in_range_float8_float8" => in_range_float8_float8,
        "in_range_float4_float8" => in_range_float4_float8,
        "hashfloat4" => hashfloat4,
        "hashfloat8" => hashfloat8,
        "hashfloat4extended" => hashfloat4extended,
        "hashfloat8extended" => hashfloat8extended,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a FloatOps-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-07", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument access and error helpers
// ---------------------------------------------------------------------------------------------

fn missing_arg(i: usize) -> PgError {
    PgError::internal(format!("float function: missing argument {i}"))
}

macro_rules! getter {
    ($name:ident, $variant:ident, $t:ty, $label:literal) => {
        fn $name(args: &[Datum], i: usize) -> Result<$t> {
            match args.get(i) {
                Some(Datum::$variant(v)) => Ok(*v),
                Some(other) => Err(type_mismatch($label, other)),
                None => Err(missing_arg(i)),
            }
        }
    };
}

getter!(arg_f4, Float4, f32, "float4");
getter!(arg_f8, Float8, f64, "float8");
getter!(arg_i2, Int2, i16, "int2");
getter!(arg_i4, Int4, i32, "int4");
getter!(arg_i8, Int8, i64, "int8");
getter!(arg_bool, Bool, bool, "bool");

/// A float4 argument widened to float8 (exact).
fn arg_f4w(args: &[Datum], i: usize) -> Result<f64> {
    Ok(f64::from(arg_f4(args, i)?))
}

fn err(state: SqlState, msg: &'static str) -> PgError {
    PgError::new(state, msg)
}

fn overflow() -> PgError {
    err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow")
}

fn underflow() -> PgError {
    err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: underflow")
}

fn zero_divide() -> PgError {
    err(SqlState::DIVISION_BY_ZERO, "division by zero")
}

fn input_out_of_range() -> PgError {
    err(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "input is out of range")
}

fn log_zero() -> PgError {
    err(SqlState::INVALID_ARGUMENT_FOR_LOGARITHM, "cannot take logarithm of zero")
}

fn log_negative() -> PgError {
    err(SqlState::INVALID_ARGUMENT_FOR_LOGARITHM, "cannot take logarithm of a negative number")
}

// ---------------------------------------------------------------------------------------------
// Generic core: PG float.h inline helpers, for float4 (f32) and float8 (f64)
// ---------------------------------------------------------------------------------------------

trait Flt:
    Copy
    + PartialEq
    + PartialOrd
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Div<Output = Self>
    + Neg<Output = Self>
{
    const ZERO: Self;
    fn isnan(self) -> bool;
    fn isinf(self) -> bool;
}

impl Flt for f64 {
    const ZERO: f64 = 0.0;
    fn isnan(self) -> bool {
        f64::is_nan(self)
    }
    fn isinf(self) -> bool {
        f64::is_infinite(self)
    }
}

impl Flt for f32 {
    const ZERO: f32 = 0.0;
    fn isnan(self) -> bool {
        f32::is_nan(self)
    }
    fn isinf(self) -> bool {
        f32::is_infinite(self)
    }
}

/// PG `float8_pl` / `float4_pl`.
fn pl<T: Flt>(a: T, b: T) -> Result<T> {
    let r = a + b;
    if r.isinf() && !a.isinf() && !b.isinf() {
        return Err(overflow());
    }
    Ok(r)
}

/// PG `float8_mi` / `float4_mi`.
fn mi<T: Flt>(a: T, b: T) -> Result<T> {
    let r = a - b;
    if r.isinf() && !a.isinf() && !b.isinf() {
        return Err(overflow());
    }
    Ok(r)
}

/// PG `float8_mul` / `float4_mul`.
fn mul<T: Flt>(a: T, b: T) -> Result<T> {
    let r = a * b;
    if r.isinf() && !a.isinf() && !b.isinf() {
        return Err(overflow());
    }
    if r == T::ZERO && a != T::ZERO && b != T::ZERO {
        return Err(underflow());
    }
    Ok(r)
}

/// PG `float8_div` / `float4_div`: division by zero is an error unless the dividend is NaN.
fn div<T: Flt>(a: T, b: T) -> Result<T> {
    if b == T::ZERO && !a.isnan() {
        return Err(zero_divide());
    }
    let r = a / b;
    if r.isinf() && !a.isinf() {
        return Err(overflow());
    }
    if r == T::ZERO && a != T::ZERO && !b.isinf() {
        return Err(underflow());
    }
    Ok(r)
}

/// NaN-aware `=` (NaN equals NaN).
fn f_eq<T: Flt>(a: T, b: T) -> bool {
    if a.isnan() { b.isnan() } else { !b.isnan() && a == b }
}

/// NaN-aware `<>`.
fn f_ne<T: Flt>(a: T, b: T) -> bool {
    if a.isnan() { !b.isnan() } else { b.isnan() || a != b }
}

/// NaN-aware `<` (NaN is greater than everything).
fn f_lt<T: Flt>(a: T, b: T) -> bool {
    !a.isnan() && (b.isnan() || a < b)
}

/// NaN-aware `<=`.
fn f_le<T: Flt>(a: T, b: T) -> bool {
    b.isnan() || (!a.isnan() && a <= b)
}

/// NaN-aware `>`.
fn f_gt<T: Flt>(a: T, b: T) -> bool {
    !b.isnan() && (a.isnan() || a > b)
}

/// NaN-aware `>=`.
fn f_ge<T: Flt>(a: T, b: T) -> bool {
    a.isnan() || (!b.isnan() && a >= b)
}

/// PG `float8_cmp_internal`.
fn f_cmp<T: Flt>(a: T, b: T) -> i32 {
    if f_gt(a, b) {
        1
    } else if f_lt(a, b) {
        -1
    } else {
        0
    }
}

/// PG `float8larger` / `float4larger`.
fn f_larger<T: Flt>(a: T, b: T) -> Result<T> {
    Ok(if f_gt(a, b) { a } else { b })
}

/// PG `float8smaller` / `float4smaller`.
fn f_smaller<T: Flt>(a: T, b: T) -> Result<T> {
    Ok(if f_lt(a, b) { a } else { b })
}

// ---------------------------------------------------------------------------------------------
// Datum wrappers
// ---------------------------------------------------------------------------------------------

/// Two-argument function returning a float value through a fallible generic core.
macro_rules! bin {
    ($($name:ident : $g0:ident, $g1:ident => $var:ident = $core:ident;)*) => {
        $(
            fn $name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
                Ok(Datum::$var($core($g0(a, 0)?, $g1(a, 1)?)?))
            }
        )*
    };
}

/// Two-argument function returning a boolean from a pure core.
macro_rules! bin_bool {
    ($($name:ident : $g0:ident, $g1:ident => $core:ident;)*) => {
        $(
            fn $name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
                Ok(Datum::Bool($core($g0(a, 0)?, $g1(a, 1)?)))
            }
        )*
    };
}

/// Two-argument function returning an int4 from a pure core.
macro_rules! bin_int4 {
    ($($name:ident : $g0:ident, $g1:ident => $core:ident;)*) => {
        $(
            fn $name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
                Ok(Datum::Int4($core($g0(a, 0)?, $g1(a, 1)?)))
            }
        )*
    };
}

// Arithmetic and comparison, same-width float4.
bin! {
    float4pl: arg_f4, arg_f4 => Float4 = pl;
    float4mi: arg_f4, arg_f4 => Float4 = mi;
    float4mul: arg_f4, arg_f4 => Float4 = mul;
    float4div: arg_f4, arg_f4 => Float4 = div;
    float4larger: arg_f4, arg_f4 => Float4 = f_larger;
    float4smaller: arg_f4, arg_f4 => Float4 = f_smaller;
    float8pl: arg_f8, arg_f8 => Float8 = pl;
    float8mi: arg_f8, arg_f8 => Float8 = mi;
    float8mul: arg_f8, arg_f8 => Float8 = mul;
    float8div: arg_f8, arg_f8 => Float8 = div;
    float8larger: arg_f8, arg_f8 => Float8 = f_larger;
    float8smaller: arg_f8, arg_f8 => Float8 = f_smaller;
    // Mixed width: float4 widened to float8 first (PG casts the float4 operand).
    float48pl: arg_f4w, arg_f8 => Float8 = pl;
    float48mi: arg_f4w, arg_f8 => Float8 = mi;
    float48mul: arg_f4w, arg_f8 => Float8 = mul;
    float48div: arg_f4w, arg_f8 => Float8 = div;
    float84pl: arg_f8, arg_f4w => Float8 = pl;
    float84mi: arg_f8, arg_f4w => Float8 = mi;
    float84mul: arg_f8, arg_f4w => Float8 = mul;
    float84div: arg_f8, arg_f4w => Float8 = div;
}

bin_bool! {
    float4eq: arg_f4, arg_f4 => f_eq;
    float4ne: arg_f4, arg_f4 => f_ne;
    float4lt: arg_f4, arg_f4 => f_lt;
    float4le: arg_f4, arg_f4 => f_le;
    float4gt: arg_f4, arg_f4 => f_gt;
    float4ge: arg_f4, arg_f4 => f_ge;
    float8eq: arg_f8, arg_f8 => f_eq;
    float8ne: arg_f8, arg_f8 => f_ne;
    float8lt: arg_f8, arg_f8 => f_lt;
    float8le: arg_f8, arg_f8 => f_le;
    float8gt: arg_f8, arg_f8 => f_gt;
    float8ge: arg_f8, arg_f8 => f_ge;
    float48eq: arg_f4w, arg_f8 => f_eq;
    float48ne: arg_f4w, arg_f8 => f_ne;
    float48lt: arg_f4w, arg_f8 => f_lt;
    float48le: arg_f4w, arg_f8 => f_le;
    float48gt: arg_f4w, arg_f8 => f_gt;
    float48ge: arg_f4w, arg_f8 => f_ge;
    float84eq: arg_f8, arg_f4w => f_eq;
    float84ne: arg_f8, arg_f4w => f_ne;
    float84lt: arg_f8, arg_f4w => f_lt;
    float84le: arg_f8, arg_f4w => f_le;
    float84gt: arg_f8, arg_f4w => f_gt;
    float84ge: arg_f8, arg_f4w => f_ge;
}

bin_int4! {
    btfloat4cmp: arg_f4, arg_f4 => f_cmp;
    btfloat8cmp: arg_f8, arg_f8 => f_cmp;
    btfloat48cmp: arg_f4w, arg_f8 => f_cmp;
    btfloat84cmp: arg_f8, arg_f4w => f_cmp;
}

fn float4um(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(-arg_f4(a, 0)?))
}

fn float4abs(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(arg_f4(a, 0)?.abs()))
}

fn float4up(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float4(arg_f4(a, 0)?))
}

fn float8um(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(-arg_f8(a, 0)?))
}

fn float8abs(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(arg_f8(a, 0)?.abs()))
}

fn float8up(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Float8(arg_f8(a, 0)?))
}


/// PG `dpow`, including its POSIX special cases for NaN and infinite operands.
fn c_dpow(x: f64, y: f64) -> Result<f64> {
    if x.is_nan() {
        if y.is_nan() || y != 0.0 {
            return Ok(f64::NAN);
        }
        return Ok(1.0);
    }
    if y.is_nan() {
        if x != 1.0 {
            return Ok(f64::NAN);
        }
        return Ok(1.0);
    }
    if x == 0.0 && y < 0.0 {
        return Err(err(
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "zero raised to a negative power is undefined",
        ));
    }
    if x < 0.0 && y.floor() != y {
        return Err(err(
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "a negative number raised to a non-integer power yields a complex result",
        ));
    }
    // The infinite exponent is handled first so that an infinite base does not matter.
    if y.is_infinite() {
        let absx = x.abs();
        return Ok(if absx == 1.0 {
            1.0
        } else if y > 0.0 {
            if absx > 1.0 { y } else { 0.0 }
        } else if absx > 1.0 {
            0.0
        } else {
            -y
        });
    }
    if x.is_infinite() {
        if y == 0.0 {
            return Ok(1.0);
        }
        if x > 0.0 {
            return Ok(if y > 0.0 { x } else { 0.0 });
        }
        // x = -Inf, and x < 0 with y an integer here. Odd integer y keeps the sign of x.
        let halfy = y / 2.0;
        let yisoddinteger = halfy.floor() != halfy;
        return Ok(if y > 0.0 {
            if yisoddinteger { x } else { -x }
        } else if yisoddinteger {
            -0.0
        } else {
            0.0
        });
    }
    let r = x.powf(y);
    if r.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && x != 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

#[path = "float_ops_math.rs"]
mod math;
#[path = "float_ops_trig.rs"]
mod trig;
#[cfg(test)]
#[path = "float_ops_tests.rs"]
mod tests;

use self::math::{
    dacos, dacosd, dacosh, dasin, dasind, dasinh, datan, datan2, datan2d, datand, datanh, dcbrt, dceil,
    dcos, dcosd, dcosh, dcot, dcotd, degrees, derf, derfc, dexp, dfloor, dgamma, dlgamma, dlog1,
    dlog10, dpi, dpow, drandom, drandom_normal, dround, dsign, dsin, dsind, dsinh, dsqrt, dtan,
    dtand, dtanh, dtof, dtoi2, dtoi4, dtoi8, dtrunc, ftod, ftoi2, ftoi4, ftoi8, hashfloat4,
    hashfloat4extended, hashfloat8, hashfloat8extended, i2tod, i2tof, i4tod, i4tof, i8tod, i8tof,
    in_range_float4_float8, in_range_float8_float8, radians, setseed, width_bucket_float8,
};
#[cfg(test)]
use self::math::{c_in_range, c_width_bucket, fmt_g};
