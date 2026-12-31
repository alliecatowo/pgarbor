//! numeric `power` (`a ^ b`). Split out of [`super`] (`transcendental.rs`).
use super::{
    clamp_rscale, dec_scale, dec_sign, div_round, err_complex, err_div_zero, err_overflow,
    err_zero_neg_power, estimate_ln_dweight, exp_dec, is_integral, ln_dec, nbase, numeric_sign,
    pow10, round_to, to_f64, weight_of, zero_at, LOG10_E, MAX_RESULT_SCALE, WEIGHT_MAX,
};
use crate::numeric::{Numeric, NUMERIC_MAX_DISPLAY_SCALE, NUMERIC_MIN_DISPLAY_SCALE, NUMERIC_MIN_SIG_DIGITS};
use bigdecimal::{BigDecimal, RoundingMode};
use num_bigint::{BigInt, Sign};
use pgarbor_common::Result;

/// Parity of an integral value.
fn is_odd(d: &BigDecimal) -> bool {
    let i = d.with_scale_round(0, RoundingMode::Down).as_bigint_and_exponent().0;
    let two = BigInt::from(2u32);
    (i % two).sign() != Sign::NoSign
}

/// `power_var_int`.
fn power_var_int(base: &BigDecimal, exp: i32, exp_dscale: i64) -> Result<BigDecimal> {
    let nb = nbase(base);
    let f: f64 = match &nb {
        Some(nb) => {
            let mut f = nb.digits[0] as f64;
            let mut p = nb.weight * 4;
            let mut i = 1usize;
            while i < nb.digits.len() && i * 4 < 16 {
                f = f * 10000.0 + nb.digits[i] as f64;
                p -= 4;
                i += 1;
            }
            (exp as f64) * (f.log10() + p as f64)
        }
        None => 0.0,
    };
    if f > ((WEIGHT_MAX + 1) * 4) as f64 {
        return Err(err_overflow());
    }
    if f + 1.0 < -(NUMERIC_MAX_DISPLAY_SCALE as f64) {
        return Ok(zero_at(NUMERIC_MAX_DISPLAY_SCALE));
    }
    let rscale = clamp_rscale((NUMERIC_MIN_SIG_DIGITS - (f as i64)).max(dec_scale(base)).max(exp_dscale));

    match exp {
        0 => return Ok(BigDecimal::new(pow10(rscale), rscale)),
        1 => return Ok(round_to(base, rscale)),
        -1 => return div_round(&BigDecimal::from(1i32), base, rscale),
        2 => return Ok(round_to(&(base * base), rscale)),
        _ => {}
    }
    if nb.is_none() {
        if exp < 0 {
            return Err(err_div_zero());
        }
        return Ok(zero_at(rscale));
    }

    let sig_digits = 1 + rscale + (f as i64) + ((exp as f64).abs().ln() as i64) + 8;
    let mut neg = exp < 0;
    let mut mask: u32 = exp.unsigned_abs();
    let mut base_prod = base.clone();
    let mut result = if mask & 1 == 1 { base.clone() } else { BigDecimal::from(1i32) };
    loop {
        mask >>= 1;
        if mask == 0 {
            break;
        }
        let mut local = sig_digits - 2 * weight_of(&base_prod) * 4;
        local = local.min(2 * dec_scale(&base_prod)).max(NUMERIC_MIN_DISPLAY_SCALE);
        base_prod = round_to(&(&base_prod * &base_prod), local);
        if mask & 1 == 1 {
            let mut l2 = sig_digits - (weight_of(&base_prod) + weight_of(&result)) * 4;
            l2 = l2.min(dec_scale(&base_prod) + dec_scale(&result)).max(NUMERIC_MIN_DISPLAY_SCALE);
            result = round_to(&(&base_prod * &result), l2);
        }
        if weight_of(&base_prod) > WEIGHT_MAX || weight_of(&result) > WEIGHT_MAX {
            if !neg {
                return Err(err_overflow());
            }
            result = BigDecimal::from(0i32);
            neg = false;
            break;
        }
    }
    if neg {
        div_round(&BigDecimal::from(1i32), &result, rscale)
    } else {
        Ok(round_to(&result, rscale))
    }
}

/// `power_var`.
fn power_var(base: &BigDecimal, exp: &BigDecimal) -> Result<BigDecimal> {
    if is_integral(exp) {
        let i = exp.with_scale_round(0, RoundingMode::Down).as_bigint_and_exponent().0;
        if let Ok(v) = i64::try_from(&i)
            && v >= i32::MIN as i64 && v <= i32::MAX as i64 {
                return power_var_int(base, v as i32, dec_scale(exp));
            }
    }
    if dec_sign(base) == 0 {
        return Ok(zero_at(NUMERIC_MIN_SIG_DIGITS));
    }
    let mut res_neg = false;
    let abs_base;
    let mut b = base;
    if dec_sign(base) < 0 {
        if !is_integral(exp) {
            return Err(err_complex());
        }
        res_neg = is_odd(exp);
        abs_base = base.abs();
        b = &abs_base;
    }
    let ln_dweight = estimate_ln_dweight(b);
    let local_rscale = (8 - ln_dweight).max(NUMERIC_MIN_DISPLAY_SCALE);
    let ln_base = ln_dec(b, local_rscale)?;
    let ln_num = round_to(&(&ln_base * exp), local_rscale);
    let mut val = to_f64(&ln_num);
    if val.abs() > MAX_RESULT_SCALE * 3.01 {
        if val > 0.0 {
            return Err(err_overflow());
        }
        return Ok(zero_at(NUMERIC_MAX_DISPLAY_SCALE));
    }
    val *= LOG10_E;
    let rscale = clamp_rscale((NUMERIC_MIN_SIG_DIGITS - (val as i64)).max(dec_scale(b)).max(dec_scale(exp)));
    let sig_digits = (rscale + (val as i64)).max(0);
    let local_rscale = (sig_digits - ln_dweight + 8).max(NUMERIC_MIN_DISPLAY_SCALE);
    let ln_base = ln_dec(b, local_rscale)?;
    let ln_num = round_to(&(&ln_base * exp), local_rscale);
    let r = exp_dec(&ln_num, rscale)?;
    if res_neg && dec_sign(&r) != 0 { Ok(-r) } else { Ok(r) }
}

/// `power(a, b)` / `a ^ b`.
// CONTRACT
pub fn power(a: &Numeric, b: &Numeric) -> Result<Numeric> {
    if !a.is_finite() || !b.is_finite() {
        let one = BigDecimal::from(1i32);
        if a.is_nan() {
            if let Numeric::Finite(d) = b
                && dec_sign(d) == 0 {
                    return Ok(Numeric::from_i64(1));
                }
            return Ok(Numeric::NaN);
        }
        if b.is_nan() {
            if let Numeric::Finite(d) = a
                && *d == one {
                    return Ok(Numeric::from_i64(1));
                }
            return Ok(Numeric::NaN);
        }
        let sign1 = numeric_sign(a);
        let sign2 = numeric_sign(b);
        if sign1 == 0 && sign2 < 0 {
            return Err(err_zero_neg_power());
        }
        let b_integral = match b {
            Numeric::Finite(d) => is_integral(d),
            _ => true,
        };
        if sign1 < 0 && !b_integral {
            return Err(err_complex());
        }
        if let Numeric::Finite(d) = a
            && *d == one {
                return Ok(Numeric::from_i64(1));
            }
        if sign2 == 0 {
            return Ok(Numeric::from_i64(1));
        }
        if sign1 == 0 && sign2 > 0 {
            return Ok(Numeric::zero());
        }
        if b.is_infinite() {
            let abs_x_gt_one = match a {
                Numeric::Finite(d) => {
                    if *d == -BigDecimal::from(1i32) {
                        return Ok(Numeric::from_i64(1));
                    }
                    d.abs() > one
                }
                _ => true,
            };
            return if abs_x_gt_one == (sign2 > 0) { Ok(Numeric::PosInf) } else { Ok(Numeric::zero()) };
        }
        if matches!(a, Numeric::PosInf) {
            return if sign2 > 0 { Ok(Numeric::PosInf) } else { Ok(Numeric::zero()) };
        }
        // a is -Inf, b finite
        if sign2 < 0 {
            return Ok(Numeric::zero());
        }
        if let Numeric::Finite(d) = b
            && is_integral(d) && is_odd(d) {
                return Ok(Numeric::NegInf);
            }
        return Ok(Numeric::PosInf);
    }
    match (a, b) {
        (Numeric::Finite(x), Numeric::Finite(y)) => {
            if dec_sign(x) == 0 && dec_sign(y) < 0 {
                return Err(err_zero_neg_power());
            }
            Ok(Numeric::from_decimal(power_var(x, y)?))
        }
        _ => Ok(Numeric::NaN),
    }
}
