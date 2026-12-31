//! Regression/covariance/correlation accumulators and float8 state array helpers,
//! split from `stats.rs`.
use crate::agg::{same, AggState};
use crate::array::Array;
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::oids;
use pgarbor_common::{PgError, Result};

use super::{bad_argument, float_overflow, FloatStats, RegrFn};

fn float_arg(d: &Datum) -> Result<f64> {
    match d {
        Datum::Float8(v) => Ok(*v),
        Datum::Float4(v) => Ok(f64::from(*v)),
        _ => Err(bad_argument("regression")),
    }
}

/// `regr_count`: rows where both arguments are non-NULL.
pub(super) struct RegrCount {
    pub(super) n: i64,
}

impl AggState for RegrCount {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = same::<Self>(other)?;
        self.n += other.n;
        Ok(())
    }

    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        if args.len() != 2 {
            return Err(PgError::internal("regr_count expects two arguments"));
        }
        if !args[0].is_null() && !args[1].is_null() {
            self.n += 1;
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(Datum::Int8(self.n))
    }
}

/// Regression accumulator: Youngs-Cramer on X, Y and the cross term, as `float8_regr_accum`.
pub(super) struct RegrStats {
    pub(super) f: RegrFn,
    pub(super) n: f64,
    pub(super) sx: f64,
    pub(super) sxx: f64,
    pub(super) sy: f64,
    pub(super) syy: f64,
    pub(super) sxy: f64,
}

impl AggState for RegrStats {
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        if args.len() != 2 {
            return Err(PgError::internal("regression aggregate expects two arguments"));
        }
        // Rows with a NULL in either argument are skipped.
        if args[0].is_null() || args[1].is_null() {
            return Ok(());
        }
        let y = float_arg(&args[0])?;
        let x = float_arg(&args[1])?;
        let old_n = self.n;
        let n = old_n + 1.0;
        let sx = self.sx + x;
        let sy = self.sy + y;
        let mut sxx = self.sxx;
        let mut syy = self.syy;
        let mut sxy = self.sxy;
        if old_n > 0.0 {
            // Fused as in the reference build (see the module docs).
            let tmp_x = x.mul_add(n, -sx);
            let tmp_y = y.mul_add(n, -sy);
            let scale = 1.0 / (n * old_n);
            sxx = (tmp_x * tmp_x).mul_add(scale, sxx);
            syy = (tmp_y * tmp_y).mul_add(scale, syy);
            sxy = (tmp_x * tmp_y).mul_add(scale, sxy);
            if sx.is_infinite() || sxx.is_infinite() || sy.is_infinite() || syy.is_infinite() || sxy.is_infinite() {
                let x_overflow = (sx.is_infinite() || sxx.is_infinite()) && !self.sx.is_infinite() && !x.is_infinite();
                let y_overflow = (sy.is_infinite() || syy.is_infinite()) && !self.sy.is_infinite() && !y.is_infinite();
                let xy_overflow = sxy.is_infinite()
                    && !self.sx.is_infinite()
                    && !x.is_infinite()
                    && !self.sy.is_infinite()
                    && !y.is_infinite();
                if x_overflow || y_overflow || xy_overflow {
                    return Err(float_overflow());
                }
                if sxx.is_infinite() {
                    sxx = f64::NAN;
                }
                if syy.is_infinite() {
                    syy = f64::NAN;
                }
                if sxy.is_infinite() {
                    sxy = f64::NAN;
                }
            }
        } else {
            if x.is_nan() || x.is_infinite() {
                sxx = f64::NAN;
                sxy = f64::NAN;
            }
            if y.is_nan() || y.is_infinite() {
                syy = f64::NAN;
                sxy = f64::NAN;
            }
        }
        self.n = n;
        self.sx = sx;
        self.sxx = sxx;
        self.sy = sy;
        self.syy = syy;
        self.sxy = sxy;
        Ok(())
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        let (n, sx, sxx, sy, syy, sxy) = (self.n, self.sx, self.sxx, self.sy, self.syy, self.sxy);
        let v: Option<f64> = match self.f {
            RegrFn::Sxx => (n >= 1.0).then_some(sxx),
            RegrFn::Syy => (n >= 1.0).then_some(syy),
            RegrFn::Sxy => (n >= 1.0).then_some(sxy),
            RegrFn::AvgX => (n >= 1.0).then(|| sx / n),
            RegrFn::AvgY => (n >= 1.0).then(|| sy / n),
            RegrFn::CovarPop => (n >= 1.0).then(|| sxy / n),
            RegrFn::CovarSamp => (n >= 2.0).then(|| sxy / (n - 1.0)),
            RegrFn::Corr => {
                if n < 1.0 || sxx == 0.0 || syy == 0.0 {
                    None
                } else {
                    Some(sxy / (sxx * syy).sqrt())
                }
            }
            RegrFn::R2 => {
                if n < 1.0 || sxx == 0.0 {
                    None
                } else if syy == 0.0 {
                    Some(1.0)
                } else {
                    let num = sxy * sxy;
                    let denom = sxx * syy;
                    Some(num / denom)
                }
            }
            RegrFn::Slope => (n >= 1.0 && sxx != 0.0).then(|| sxy / sxx),
            RegrFn::Intercept => (n >= 1.0 && sxx != 0.0).then(|| (sy - sx * sxy / sxx) / n),
        };
        Ok(v.map_or(Datum::Null, Datum::Float8))
    }
}

// ---------------------------------------------------------------------------------------------
// The float transition, combine and final functions called by name, over their array states.
// ---------------------------------------------------------------------------------------------

/// The `N` elements of a float8 state array, or PostgreSQL's `check_float8_array` error.
pub(super) fn float_state<const N: usize>(d: &Datum, caller: &str) -> Result<[f64; N]> {
    let wrong = || PgError::internal(format!("{caller}: expected {N}-element float8 array"));
    let Datum::Array(a) = d else { return Err(wrong()) };
    if a.dims.len() != 1 || a.items.len() != N {
        return Err(wrong());
    }
    let mut out = [0.0; N];
    for (slot, item) in out.iter_mut().zip(&a.items) {
        let Datum::Float8(v) = item else { return Err(wrong()) };
        *slot = *v;
    }
    Ok(out)
}

pub(super) fn float_array(values: &[f64]) -> Datum {
    Datum::array(Array::from_vec(oids::FLOAT8, values.iter().map(|v| Datum::Float8(*v)).collect()))
}

pub(super) fn accum(args: &[Datum], ctx: &FuncCtx, caller: &str) -> Result<Datum> {
    let [n, sx, sxx] = float_state::<3>(&args[0], caller)?;
    let mut state = FloatStats { stddev: false, sample: false, n, sx, sxx };
    state.transition(&args[1..], ctx)?;
    Ok(float_array(&[state.n, state.sx, state.sxx]))
}

pub(super) fn regr_accum(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let [n, sx, sxx, sy, syy, sxy] = float_state::<6>(&args[0], "float8_regr_accum")?;
    let mut state = RegrStats { f: RegrFn::Sxx, n, sx, sxx, sy, syy, sxy };
    state.transition(&args[1..], ctx)?;
    Ok(float_array(&[state.n, state.sx, state.sxx, state.sy, state.syy, state.sxy]))
}
