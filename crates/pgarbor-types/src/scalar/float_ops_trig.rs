//! Trigonometric, degree-trigonometric, hyperbolic, and libm special functions for `float_ops`.
use super::{input_out_of_range, overflow, underflow, RADIANS_PER_DEGREE};
use pgarbor_common::Result;
use std::sync::OnceLock;

// Special functions that Rust's `std` does not provide. These resolve to the platform libm, the
// same library PostgreSQL calls.
#[cfg(not(target_arch = "wasm32"))]
unsafe extern "C" {
    safe fn erf(x: f64) -> f64;
    safe fn erfc(x: f64) -> f64;
    safe fn tgamma(x: f64) -> f64;
    safe fn lgamma(x: f64) -> f64;
}

/// wasm32 has no platform libm: use the pure-Rust `libm` crate (results may differ from glibc in the
/// last ulp; the oracle comparison is only authoritative for native builds).
#[cfg(target_arch = "wasm32")]
fn erf(x: f64) -> f64 {
    libm::erf(x)
}
#[cfg(target_arch = "wasm32")]
fn erfc(x: f64) -> f64 {
    libm::erfc(x)
}
#[cfg(target_arch = "wasm32")]
fn tgamma(x: f64) -> f64 {
    libm::tgamma(x)
}
#[cfg(target_arch = "wasm32")]
fn lgamma(x: f64) -> f64 {
    libm::lgamma(x)
}

// ---------------------------------------------------------------------------------------------
// Radian trigonometry
// ---------------------------------------------------------------------------------------------

pub(super) fn c_dacos(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if !(-1.0..=1.0).contains(&x) {
        return Err(input_out_of_range());
    }
    let r = x.acos();
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dasin(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if !(-1.0..=1.0).contains(&x) {
        return Err(input_out_of_range());
    }
    let r = x.asin();
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_datan(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    let r = x.atan();
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_datan2(y: f64, x: f64) -> Result<f64> {
    if y.is_nan() || x.is_nan() {
        return Ok(f64::NAN);
    }
    let r = y.atan2(x);
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dcos(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    Ok(x.cos())
}

pub(super) fn c_dsin(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    Ok(x.sin())
}

pub(super) fn c_dtan(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    Ok(x.tan())
}

pub(super) fn c_dcot(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    // cot(0) = Inf is not an error here (PG does not check overflow).
    Ok(1.0 / x.tan())
}


// ---------------------------------------------------------------------------------------------
// Degree trigonometry (PG `float.c`): values at multiples of 30/45/90 degrees come out exact
// because every result is a ratio of the same sine or cosine computed the same way.
// ---------------------------------------------------------------------------------------------

/// Scaling constants PG caches in `init_degree_constants` (sin_30 etc.).
struct DegConsts {
    sin_30: f64,
    one_minus_cos_60: f64,
    asin_0_5: f64,
    acos_0_5: f64,
    atan_1_0: f64,
    tan_45: f64,
    cot_45: f64,
}

fn deg_consts() -> &'static DegConsts {
    static CONSTS: OnceLock<DegConsts> = OnceLock::new();
    CONSTS.get_or_init(init_deg_consts)
}

fn init_deg_consts() -> DegConsts {
    let base = DegConsts {
        sin_30: (30.0 * RADIANS_PER_DEGREE).sin(),
        one_minus_cos_60: 1.0 - (60.0 * RADIANS_PER_DEGREE).cos(),
        asin_0_5: 0.5f64.asin(),
        acos_0_5: 0.5f64.acos(),
        // PG hides this input from constant folding so the scaling constant
        // uses the same runtime libm as atan/atan2 on the argument.
        atan_1_0: std::hint::black_box(1.0f64).atan(),
        tan_45: 0.0,
        cot_45: 0.0,
    };
    let s45 = sind_q1(45.0, &base);
    let c45 = cosd_q1(45.0, &base);
    DegConsts { tan_45: s45 / c45, cot_45: c45 / s45, ..base }
}

fn sind_0_to_30(x: f64, k: &DegConsts) -> f64 {
    let sin_x = (x * RADIANS_PER_DEGREE).sin();
    (sin_x / k.sin_30) / 2.0
}

fn cosd_0_to_60(x: f64, k: &DegConsts) -> f64 {
    let one_minus_cos_x = 1.0 - (x * RADIANS_PER_DEGREE).cos();
    1.0 - (one_minus_cos_x / k.one_minus_cos_60) / 2.0
}

fn sind_q1(x: f64, k: &DegConsts) -> f64 {
    if x <= 30.0 { sind_0_to_30(x, k) } else { cosd_0_to_60(90.0 - x, k) }
}

fn cosd_q1(x: f64, k: &DegConsts) -> f64 {
    if x <= 60.0 { cosd_0_to_60(x, k) } else { sind_0_to_30(90.0 - x, k) }
}

fn asind_q1(x: f64, k: &DegConsts) -> f64 {
    if x <= 0.5 {
        (x.asin() / k.asin_0_5) * 30.0
    } else {
        90.0 - (x.acos() / k.acos_0_5) * 60.0
    }
}

fn acosd_q1(x: f64, k: &DegConsts) -> f64 {
    if x <= 0.5 {
        90.0 - (x.asin() / k.asin_0_5) * 30.0
    } else {
        (x.acos() / k.acos_0_5) * 60.0
    }
}

pub(super) fn c_dacosd(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    let k = deg_consts();
    if !(-1.0..=1.0).contains(&x) {
        return Err(input_out_of_range());
    }
    let r = if x >= 0.0 { acosd_q1(x, k) } else { 90.0 + asind_q1(-x, k) };
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dasind(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    let k = deg_consts();
    if !(-1.0..=1.0).contains(&x) {
        return Err(input_out_of_range());
    }
    let r = if x >= 0.0 { asind_q1(x, k) } else { -asind_q1(-x, k) };
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_datand(x: f64) -> Result<f64> {
    // Apple's atan can round a radian one ulp above glibc's, which PG's
    // degree scaling amplifies. The angle of (1, x) uses Apple's separate
    // atan2 implementation and preserves signed zero and both infinities.
    if cfg!(target_vendor = "apple") {
        return c_datan2d(x, 1.0);
    }
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    let k = deg_consts();
    // PG divides first, then multiplies: changing the order changes rounding.
    let r = (x.atan() / k.atan_1_0) * 45.0;
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_datan2d(y: f64, x: f64) -> Result<f64> {
    if y.is_nan() || x.is_nan() {
        return Ok(f64::NAN);
    }
    let k = deg_consts();
    let r = (y.atan2(x) / k.atan_1_0) * 45.0;
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

// The reductions below follow PG's branch structure exactly. sin/tan/cot flip the sign for a negative
// angle and for an angle past 180; cos does neither (cos(-a) = cos(a), cos(360-a) = cos(a)). Every
// variant flips the sign when the reduced angle is past 90, because the quadrant mirror changes it.

pub(super) fn c_dsind(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    let k = deg_consts();
    let mut a = x % 360.0;
    let mut sign = 1.0;
    if a < 0.0 {
        a = -a;
        sign = -sign;
    }
    if a > 180.0 {
        a = 360.0 - a;
        sign = -sign;
    }
    if a > 90.0 {
        a = 180.0 - a;
    }
    let r = sign * sind_q1(a, k);
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dcosd(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    let k = deg_consts();
    let mut a = x % 360.0;
    let mut sign = 1.0;
    if a < 0.0 {
        a = -a;
    }
    if a > 180.0 {
        a = 360.0 - a;
    }
    if a > 90.0 {
        a = 180.0 - a;
        sign = -sign;
    }
    let r = sign * cosd_q1(a, k);
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dtand(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    let k = deg_consts();
    let mut a = x % 360.0;
    let mut sign = 1.0;
    if a < 0.0 {
        a = -a;
        sign = -sign;
    }
    if a > 180.0 {
        a = 360.0 - a;
        sign = -sign;
    }
    if a > 90.0 {
        a = 180.0 - a;
        sign = -sign;
    }
    let tan_a = sind_q1(a, k) / cosd_q1(a, k);
    let r = sign * (tan_a / k.tan_45);
    Ok(if r == 0.0 { 0.0 } else { r })
}

pub(super) fn c_dcotd(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Err(input_out_of_range());
    }
    let k = deg_consts();
    let mut a = x % 360.0;
    let mut sign = 1.0;
    if a < 0.0 {
        a = -a;
        sign = -sign;
    }
    if a > 180.0 {
        a = 360.0 - a;
        sign = -sign;
    }
    if a > 90.0 {
        a = 180.0 - a;
        sign = -sign;
    }
    let cot_a = cosd_q1(a, k) / sind_q1(a, k);
    let r = sign * (cot_a / k.cot_45);
    Ok(if r == 0.0 { 0.0 } else { r })
}


// ---------------------------------------------------------------------------------------------
// Hyperbolic functions and special functions
// ---------------------------------------------------------------------------------------------

pub(super) fn c_dsinh(x: f64) -> Result<f64> {
    // ERANGE in PG maps to +/-Infinity, which is what Rust's sinh already returns.
    Ok(x.sinh())
}

pub(super) fn c_dcosh(x: f64) -> Result<f64> {
    let r = x.cosh();
    if r == 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

pub(super) fn c_dtanh(x: f64) -> Result<f64> {
    let r = x.tanh();
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dasinh(x: f64) -> Result<f64> {
    Ok(x.asinh())
}

pub(super) fn c_dacosh(x: f64) -> Result<f64> {
    if x < 1.0 {
        return Err(input_out_of_range());
    }
    Ok(x.acosh())
}

pub(super) fn c_datanh(x: f64) -> Result<f64> {
    // NaN passes PG's `< -1 || > 1` test and yields NaN.
    if !x.is_nan() && !(-1.0..=1.0).contains(&x) {
        return Err(input_out_of_range());
    }
    if x == -1.0 {
        return Ok(f64::NEG_INFINITY);
    }
    if x == 1.0 {
        return Ok(f64::INFINITY);
    }
    Ok(x.atanh())
}

pub(super) fn c_derf(x: f64) -> Result<f64> {
    let r = erf(x);
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_derfc(x: f64) -> Result<f64> {
    let r = erfc(x);
    if r.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}

pub(super) fn c_dgamma(x: f64) -> Result<f64> {
    if x.is_nan() {
        return Ok(x);
    }
    if x.is_infinite() {
        if x < 0.0 {
            return Err(overflow());
        }
        return Ok(x);
    }
    let r = tgamma(x);
    if r.is_infinite() || r.is_nan() {
        return Err(overflow());
    }
    if r == 0.0 {
        return Err(underflow());
    }
    Ok(r)
}

pub(super) fn c_dlgamma(x: f64) -> Result<f64> {
    let r = lgamma(x);
    if r.is_infinite() && !x.is_infinite() {
        return Err(overflow());
    }
    Ok(r)
}
