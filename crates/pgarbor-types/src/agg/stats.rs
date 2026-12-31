//! Statistical aggregates: stddev/variance families, covariance, correlation, regression (TYPE-12).
//! Lease TYP-47.
//!
//! PG18 reference: `utils/adt/float.c` (`float8_accum` uses the Youngs-Cramer algorithm,
//! `float8_var_samp`, `float8_regr_accum`, `float8_corr`, ...), `numeric.c` (`numeric_accum`,
//! `numeric_var_samp`, `numeric_stddev_*`, `int8_accum`, `numeric_poly_*`).
//! Aggregates (module AggStats): `variance`/`var_samp`, `var_pop`, `stddev`/`stddev_samp`, `stddev_pop`
//! over int2/int4/int8/numeric (→ numeric, computed EXACTLY then rounded per PG's scale rules in
//! `numeric_stddev_internal`: rscale = max(dscale of sumX² ..., ...)) and float4/float8 (→ float8,
//! Youngs-Cramer); `covar_pop covar_samp corr regr_count regr_sxx regr_syy regr_sxy regr_avgx regr_avgy
//! regr_r2 regr_slope regr_intercept` (float8 args, rows with any NULL skipped).
//! Oracle (values 1,2,4): `stddev(x)` = `1.5275252316519467`, `variance(x)` = `2.3333333333333333`,
//! `stddev_pop(x::float8)` = `1.247219128924647`, `corr(x, x*2)` = `1`, `regr_slope(x*2, x)` = `2`.
//! Fewer than 2 rows for samp variants → NULL; zero rows → NULL.
//!
//! Numeric family (`numeric_stddev_internal`): the accumulator keeps exact N, sumX and sumX² (BigDecimal,
//! with PG's dscale: max input dscale for sumX, twice that for sumX²) plus NaN/±Inf counts. The
//! numerator `N*sumX2 - sumX*sumX` and the denominator `N*(N-1)` (samp) or `N*N` (pop) are exact;
//! the quotient is rounded half-up at `select_div_scale(numerator, denominator)` digits, and stddev
//! takes `sqrt_var` of that rounded quotient, rounded half-up at the same scale. Any NaN or infinite
//! input gives NaN (once the count rule for NULL has been applied). The int2/int4 `numeric_poly_*`
//! variants compute the same values (their sums are integers, dscale 0).
//!
//! Float family (`float8_accum`/`float4_accum`): Youngs-Cramer updates in f64, in the same operation
//! order as float.c so results match bit for bit. The pinned PostgreSQL build (aarch64) contracts
//! `a * b + c` into one fused operation, so those steps use `mul_add`.
//!
//! Regression family (`float8_regr_accum`): Youngs-Cramer on X, Y and the cross term; the first argument
//! is Y and the second is X, as in `regr_slope(y, x)`.
//!
//! `retract` (moving-window inverse) is not provided: the default `Ok(false)` makes the executor
//! recompute frames from scratch, which gives the same results.
use crate::func::ScalarFn;
use super::{AggSpec, AggState};
use crate::catalog_data::BuiltinAggregate;
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::numeric::{arith, Numeric};
use bigdecimal::BigDecimal;
use num_bigint::{BigInt, Sign};
use pgarbor_common::{PgError, Result, SqlState};

#[path = "stats_regr.rs"]
mod stats_regr;

use stats_regr::{accum, float_array, float_state, regr_accum, RegrCount, RegrStats};

/// Instantiate a statistical aggregate.
pub(crate) fn make(agg: &BuiltinAggregate, _spec: &AggSpec, _ctx: &FuncCtx) -> Result<Box<dyn AggState>> {
    match classify(agg)? {
        Family::Numeric { stddev, sample } => Ok(Box::new(NumericStats {
            stddev,
            sample,
            n: 0,
            nan: 0,
            pinf: 0,
            ninf: 0,
            sum_x: BigDecimal::from(0i64),
            sum_x2: BigDecimal::from(0i64),
        })),
        Family::Float { stddev, sample } => Ok(Box::new(FloatStats { stddev, sample, n: 0.0, sx: 0.0, sxx: 0.0 })),
        Family::RegrCount => Ok(Box::new(RegrCount { n: 0 })),
        Family::Regr(f) => Ok(Box::new(RegrStats { f, n: 0.0, sx: 0.0, sxx: 0.0, sy: 0.0, syy: 0.0, sxy: 0.0 })),
    }
}

/// Which accumulator and finalizer an aggregate uses, decided from its `pg_aggregate` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    /// Exact numeric accumulator (`int2/int4/int8/numeric_accum` with `numeric[_poly]_*` finalizers).
    Numeric { stddev: bool, sample: bool },
    /// Youngs-Cramer f64 accumulator (`float4/float8_accum` with `float8_*` finalizers).
    Float { stddev: bool, sample: bool },
    /// `regr_count` (`int8inc_float8_float8`).
    RegrCount,
    /// `float8_regr_accum` with one of the regression/covariance/correlation finalizers.
    Regr(RegrFn),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegrFn {
    Sxx,
    Syy,
    Sxy,
    AvgX,
    AvgY,
    CovarPop,
    CovarSamp,
    Corr,
    R2,
    Slope,
    Intercept,
}

fn classify(agg: &BuiltinAggregate) -> Result<Family> {
    if agg.transfn == "int8inc_float8_float8" {
        return Ok(Family::RegrCount);
    }
    let regr = match agg.finalfn {
        "float8_regr_sxx" => Some(RegrFn::Sxx),
        "float8_regr_syy" => Some(RegrFn::Syy),
        "float8_regr_sxy" => Some(RegrFn::Sxy),
        "float8_regr_avgx" => Some(RegrFn::AvgX),
        "float8_regr_avgy" => Some(RegrFn::AvgY),
        "float8_covar_pop" => Some(RegrFn::CovarPop),
        "float8_covar_samp" => Some(RegrFn::CovarSamp),
        "float8_corr" => Some(RegrFn::Corr),
        "float8_regr_r2" => Some(RegrFn::R2),
        "float8_regr_slope" => Some(RegrFn::Slope),
        "float8_regr_intercept" => Some(RegrFn::Intercept),
        _ => None,
    };
    if let Some(f) = regr {
        return Ok(Family::Regr(f));
    }
    // (stddev, sample)
    let (stddev, sample) = match agg.finalfn {
        "numeric_var_samp" | "numeric_poly_var_samp" | "float8_var_samp" => (false, true),
        "numeric_var_pop" | "numeric_poly_var_pop" | "float8_var_pop" => (false, false),
        "numeric_stddev_samp" | "numeric_poly_stddev_samp" | "float8_stddev_samp" => (true, true),
        "numeric_stddev_pop" | "numeric_poly_stddev_pop" | "float8_stddev_pop" => (true, false),
        other => {
            return Err(PgError::internal(format!(
                "aggregate {} has unexpected final function {}",
                agg.name, other
            )))
        }
    };
    if agg.finalfn.starts_with("float8_") {
        Ok(Family::Float { stddev, sample })
    } else {
        Ok(Family::Numeric { stddev, sample })
    }
}

fn float_overflow() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow")
}

fn bad_argument(agg: &str) -> PgError {
    PgError::internal(format!("unexpected argument type for aggregate {}", agg))
}

/// `a + b` with the display scale `max(scale(a), scale(b))`, as PG's `accum_sum_final` keeps it.
fn add_keep_scale(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    let s = a.fractional_digit_count().max(b.fractional_digit_count());
    a.with_scale(s) + b.with_scale(s)
}

/// `a - b` with the display scale `max(scale(a), scale(b))`.
fn sub_keep_scale(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    let s = a.fractional_digit_count().max(b.fractional_digit_count());
    a.with_scale(s) - b.with_scale(s)
}

fn pow10(e: i64) -> BigInt {
    BigInt::from(10u32).pow(e.max(0) as u32)
}

/// `sqrt_var(arg, rscale)`: the square root of a non-negative finite value, rounded half-up to `rscale`
/// fractional digits with dscale = `rscale`. PG's Newton iteration gives the floor of the root at a
/// precision of at least `rscale + 1` digits, so a half-up decision on the first discarded digit of the
/// floor equals the exact rounding used here.
fn sqrt_numeric(v: &Numeric, rscale: i64) -> Result<Numeric> {
    let d = match v {
        Numeric::Finite(d) => d,
        other => return Ok(other.clone()),
    };
    let (u, s) = d.as_bigint_and_exponent();
    match u.sign() {
        Sign::Minus => Err(PgError::new(
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "cannot take square root of a negative number",
        )),
        Sign::NoSign => Ok(Numeric::Finite(BigDecimal::new(BigInt::from(0u32), rscale))),
        Sign::Plus => {
            // Choose h with 2h >= s and h >= rscale + 1, so that sqrt(x) * 10^h = sqrt(u * 10^(2h - s)).
            let h = (rscale + 1).max((s + 1).div_euclid(2));
            let k = 2 * h - s;
            let t = (u * pow10(k)).sqrt();
            let drop = h - rscale;
            let ten = BigInt::from(10u32);
            let r = &t / pow10(drop);
            let first_discarded = (&t / pow10(drop - 1)) % &ten;
            let r = if first_discarded >= BigInt::from(5u32) { r + BigInt::from(1u32) } else { r };
            Ok(Numeric::Finite(BigDecimal::new(r, rscale)))
        }
    }
}

/// Numeric accumulator: PG's `NumericAggState` (N, sumX, sumX², NaN/±Inf counts).
struct NumericStats {
    stddev: bool,
    sample: bool,
    /// Finite inputs (`N`).
    n: i64,
    nan: i64,
    pinf: i64,
    ninf: i64,
    sum_x: BigDecimal,
    sum_x2: BigDecimal,
}

impl NumericStats {
    fn add_finite(&mut self, d: &BigDecimal) {
        self.n += 1;
        self.sum_x = add_keep_scale(&self.sum_x, d);
        let sq = d * d;
        self.sum_x2 = add_keep_scale(&self.sum_x2, &sq);
    }
}

impl AggState for NumericStats {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::same::<Self>(other)?;
        self.n += other.n;
        self.nan += other.nan;
        self.pinf += other.pinf;
        self.ninf += other.ninf;
        self.sum_x = add_keep_scale(&self.sum_x, &other.sum_x);
        self.sum_x2 = add_keep_scale(&self.sum_x2, &other.sum_x2);
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        if args.len() != 1 {
            return Err(PgError::internal("variance-family aggregate expects one argument"));
        }
        match &args[0] {
            Datum::Null => Ok(()),
            Datum::Int2(v) => {
                self.add_finite(&BigDecimal::from(i64::from(*v)));
                Ok(())
            }
            Datum::Int4(v) => {
                self.add_finite(&BigDecimal::from(i64::from(*v)));
                Ok(())
            }
            Datum::Int8(v) => {
                self.add_finite(&BigDecimal::from(*v));
                Ok(())
            }
            Datum::Numeric(Numeric::Finite(d)) => {
                self.add_finite(d);
                Ok(())
            }
            Datum::Numeric(Numeric::NaN) => {
                self.nan += 1;
                Ok(())
            }
            Datum::Numeric(Numeric::PosInf) => {
                self.pinf += 1;
                Ok(())
            }
            Datum::Numeric(Numeric::NegInf) => {
                self.ninf += 1;
                Ok(())
            }
            _ => Err(bad_argument("variance/stddev")),
        }
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        // NULL when N = 0, or N <= 1 for the sample forms (NaN and infinities count as inputs).
        let total = self.n + self.nan + self.pinf + self.ninf;
        if total == 0 || (self.sample && total <= 1) {
            return Ok(Datum::Null);
        }
        if self.nan + self.pinf + self.ninf > 0 {
            return Ok(Datum::Numeric(Numeric::NaN));
        }
        let n = BigDecimal::from(self.n);
        let num = sub_keep_scale(&(&n * &self.sum_x2), &(&self.sum_x * &self.sum_x));
        let zero = BigDecimal::from(0i64);
        if num <= zero {
            // Roundoff guard in PG: a non-positive numerator gives 0 with dscale 0.
            return Ok(Datum::Numeric(Numeric::zero()));
        }
        let den = if self.sample {
            &n * &BigDecimal::from(self.n - 1)
        } else {
            &n * &n
        };
        let num_n = Numeric::Finite(num);
        let den_n = Numeric::from_decimal(den);
        let rscale = arith::select_div_scale(&num_n, &den_n)?;
        let var = arith::div_scale(&num_n, &den_n, rscale)?;
        if !self.stddev {
            return Ok(Datum::Numeric(var));
        }
        Ok(Datum::Numeric(sqrt_numeric(&var, rscale)?))
    }
}

/// Float accumulator: Youngs-Cramer (N, Sx, Sxx), as `float8_accum` / `float4_accum`.
struct FloatStats {
    stddev: bool,
    sample: bool,
    n: f64,
    sx: f64,
    sxx: f64,
}

impl AggState for FloatStats {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::same::<Self>(other)?;
        if other.n == 0.0 {
            return Ok(());
        }
        if self.n == 0.0 {
            (self.n, self.sx, self.sxx) = (other.n, other.sx, other.sxx);
            return Ok(());
        }
        let n = self.n + other.n;
        let sx = self.sx + other.sx;
        if sx.is_infinite() && !self.sx.is_infinite() && !other.sx.is_infinite() {
            return Err(pgarbor_common::PgError::new(pgarbor_common::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
        }
        let tmp = self.sx / self.n - other.sx / other.n;
        self.sxx += other.sxx + self.n * other.n * tmp * tmp / n;
        self.n = n;
        self.sx = sx;
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        if args.len() != 1 {
            return Err(PgError::internal("variance-family aggregate expects one argument"));
        }
        let newval = match &args[0] {
            Datum::Null => return Ok(()),
            Datum::Float4(v) => f64::from(*v),
            Datum::Float8(v) => *v,
            _ => return Err(bad_argument("variance/stddev")),
        };
        let old_n = self.n;
        let n = old_n + 1.0;
        let sx = self.sx + newval;
        let mut sxx = self.sxx;
        if old_n > 0.0 {
            let tmp = newval.mul_add(n, -sx);
            let denom = n * old_n;
            sxx += tmp * tmp / denom;
            if sx.is_infinite() || sxx.is_infinite() {
                if !self.sx.is_infinite() && !newval.is_infinite() {
                    return Err(float_overflow());
                }
                sxx = f64::NAN;
            }
        } else if newval.is_nan() || newval.is_infinite() {
            sxx = f64::NAN;
        }
        self.n = n;
        self.sx = sx;
        self.sxx = sxx;
        Ok(())
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        let var = if self.sample {
            if self.n <= 1.0 {
                return Ok(Datum::Null);
            }
            self.sxx / (self.n - 1.0)
        } else {
            if self.n == 0.0 {
                return Ok(Datum::Null);
            }
            self.sxx / self.n
        };
        Ok(Datum::Float8(if self.stddev { var.sqrt() } else { var }))
    }
}

/// `float8_pl`: a sum of finite values must stay finite.
fn sum(a: f64, b: f64) -> Result<f64> {
    let total = a + b;
    if total.is_infinite() && !a.is_infinite() && !b.is_infinite() {
        return Err(float_overflow());
    }
    Ok(total)
}

fn combine(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let [n1, sx1, sxx1] = float_state::<3>(&args[0], "float8_combine")?;
    let [n2, sx2, sxx2] = float_state::<3>(&args[1], "float8_combine")?;
    if n1 == 0.0 {
        return Ok(float_array(&[n2, sx2, sxx2]));
    }
    if n2 == 0.0 {
        return Ok(float_array(&[n1, sx1, sxx1]));
    }
    let n = n1 + n2;
    let sx = sum(sx1, sx2)?;
    let tmp = sx1 / n1 - sx2 / n2;
    let sxx = sxx1 + sxx2 + n1 * n2 * tmp * tmp / n;
    if sxx.is_infinite() && !sxx1.is_infinite() && !sxx2.is_infinite() {
        return Err(float_overflow());
    }
    Ok(float_array(&[n, sx, sxx]))
}

fn regr_combine(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let first = float_state::<6>(&args[0], "float8_regr_combine")?;
    let second = float_state::<6>(&args[1], "float8_regr_combine")?;
    let [n1, sx1, sxx1, sy1, syy1, sxy1] = first;
    let [n2, sx2, sxx2, sy2, syy2, sxy2] = second;
    if n1 == 0.0 {
        return Ok(float_array(&second));
    }
    if n2 == 0.0 {
        return Ok(float_array(&first));
    }
    let n = n1 + n2;
    let (sx, sy) = (sum(sx1, sx2)?, sum(sy1, sy2)?);
    let (dx, dy) = (sx1 / n1 - sx2 / n2, sy1 / n1 - sy2 / n2);
    let cross = |a: f64, b: f64, x: f64, y: f64| {
        let total = a + b + n1 * n2 * x * y / n;
        if total.is_infinite() && !a.is_infinite() && !b.is_infinite() {
            return Err(float_overflow());
        }
        Ok(total)
    };
    let (sxx, syy, sxy) = (cross(sxx1, sxx2, dx, dx)?, cross(syy1, syy2, dy, dy)?, cross(sxy1, sxy2, dx, dy)?);
    Ok(float_array(&[n, sx, sxx, sy, syy, sxy]))
}

fn variance(args: &[Datum], ctx: &FuncCtx, caller: &str, stddev: bool, sample: bool) -> Result<Datum> {
    let [n, sx, sxx] = float_state::<3>(&args[0], caller)?;
    FloatStats { stddev, sample, n, sx, sxx }.finalize(ctx)
}

fn average(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let [n, sx, _] = float_state::<3>(&args[0], "float8_avg")?;
    Ok(if n == 0.0 { Datum::Null } else { Datum::Float8(sx / n) })
}

fn regression(args: &[Datum], ctx: &FuncCtx, caller: &str, f: RegrFn) -> Result<Datum> {
    let [n, sx, sxx, sy, syy, sxy] = float_state::<6>(&args[0], caller)?;
    RegrStats { f, n, sx, sxx, sy, syy, sxy }.finalize(ctx)
}

pub(crate) fn support_lookup(prosrc: &str) -> Option<ScalarFn> {
    Some(match prosrc {
        "float4_accum" => |a, c| accum(a, c, "float4_accum"),
        "float8_accum" => |a, c| accum(a, c, "float8_accum"),
        "float8_regr_accum" => regr_accum,
        "float8_combine" => combine,
        "float8_regr_combine" => regr_combine,
        "float8_avg" => average,
        "float8_var_pop" => |a, c| variance(a, c, "float8_var_pop", false, false),
        "float8_var_samp" => |a, c| variance(a, c, "float8_var_samp", false, true),
        "float8_stddev_pop" => |a, c| variance(a, c, "float8_stddev_pop", true, false),
        "float8_stddev_samp" => |a, c| variance(a, c, "float8_stddev_samp", true, true),
        "float8_regr_sxx" => |a, c| regression(a, c, "float8_regr_sxx", RegrFn::Sxx),
        "float8_regr_syy" => |a, c| regression(a, c, "float8_regr_syy", RegrFn::Syy),
        "float8_regr_sxy" => |a, c| regression(a, c, "float8_regr_sxy", RegrFn::Sxy),
        "float8_regr_avgx" => |a, c| regression(a, c, "float8_regr_avgx", RegrFn::AvgX),
        "float8_regr_avgy" => |a, c| regression(a, c, "float8_regr_avgy", RegrFn::AvgY),
        "float8_covar_pop" => |a, c| regression(a, c, "float8_covar_pop", RegrFn::CovarPop),
        "float8_covar_samp" => |a, c| regression(a, c, "float8_covar_samp", RegrFn::CovarSamp),
        "float8_corr" => |a, c| regression(a, c, "float8_corr", RegrFn::Corr),
        "float8_regr_r2" => |a, c| regression(a, c, "float8_regr_r2", RegrFn::R2),
        "float8_regr_slope" => |a, c| regression(a, c, "float8_regr_slope", RegrFn::Slope),
        "float8_regr_intercept" => |a, c| regression(a, c, "float8_regr_intercept", RegrFn::Intercept),
        _ => return None,
    })
}

#[cfg(test)]
#[path = "stats_tests.rs"]
mod tests;
