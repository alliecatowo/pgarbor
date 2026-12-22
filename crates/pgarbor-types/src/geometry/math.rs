//! Checked float8 arithmetic and the fuzzy comparisons of PG's `utils/geo_decls.h`.
use pgarbor_common::{PgError, Result, SqlState};

const EPSILON: f64 = 1.0E-06;

pub fn overflow() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow")
}

pub fn underflow() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: underflow")
}

pub fn pl(a: f64, b: f64) -> Result<f64> {
    let r = a + b;
    if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub fn mi(a: f64, b: f64) -> Result<f64> {
    pl(a, -b)
}

pub fn mul(a: f64, b: f64) -> Result<f64> {
    let r = a * b;
    if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && a != 0.0 && b != 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

pub fn div(a: f64, b: f64) -> Result<f64> {
    if b == 0.0 && !a.is_nan() {
        return Err(PgError::new(SqlState::DIVISION_BY_ZERO, "division by zero"));
    }
    let r = a / b;
    if r.is_infinite() && !a.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 && a != 0.0 && !b.is_infinite() {
        return Err(underflow());
    }
    Ok(r)
}

/// Distance as PostgreSQL computes it (`x * sqrt(1 + (y/x)^2)`), which can differ from libm's
/// `hypot` in the last digit. The reference build fuses the multiply and the add.
pub fn hypot(a: f64, b: f64) -> Result<f64> {
    if a.is_infinite() || b.is_infinite() {
        return Ok(f64::INFINITY);
    }
    if a.is_nan() || b.is_nan() {
        return Ok(f64::NAN);
    }
    let (mut x, mut y) = (a.abs(), b.abs());
    if x < y {
        std::mem::swap(&mut x, &mut y);
    }
    if y == 0.0 {
        return Ok(x);
    }
    let ratio = y / x;
    let r = x * ratio.mul_add(ratio, 1.0).sqrt();
    if r.is_infinite() {
        return Err(overflow());
    }
    if r == 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

/// float8 ordering: NaN sorts above every number and equals itself.
pub fn lt(a: f64, b: f64) -> bool {
    !a.is_nan() && (b.is_nan() || a < b)
}

pub fn exact_eq(a: f64, b: f64) -> bool {
    if a.is_nan() { b.is_nan() } else { a == b }
}

pub fn max(a: f64, b: f64) -> f64 {
    if lt(b, a) { a } else { b }
}

pub fn min(a: f64, b: f64) -> f64 {
    if lt(a, b) { a } else { b }
}

pub fn fzero(a: f64) -> bool {
    a.abs() <= EPSILON
}

pub fn feq(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= EPSILON
}

pub fn fne(a: f64, b: f64) -> bool {
    a != b && (a - b).abs() > EPSILON
}

pub fn flt(a: f64, b: f64) -> bool {
    a + EPSILON < b
}

pub fn fle(a: f64, b: f64) -> bool {
    a <= b + EPSILON
}

pub fn fgt(a: f64, b: f64) -> bool {
    a > b + EPSILON
}

pub fn fge(a: f64, b: f64) -> bool {
    a + EPSILON >= b
}
