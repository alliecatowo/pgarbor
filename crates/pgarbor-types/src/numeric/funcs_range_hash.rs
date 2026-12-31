//! `width_bucket`, `in_range`, `random`, and `hash_numeric` helpers for `numeric::funcs`.
use super::{
    align, arg, bool_of, dscale_of, i32_of, i64_of, nm, INVALID_ARGUMENT_FOR_WIDTH_BUCKET,
    INVALID_PARAMETER_VALUE, INVALID_PRECEDING_OR_FOLLOWING_SIZE, NUMERIC_VALUE_OUT_OF_RANGE,
};
use super::Numeric;
use crate::compare::{pg_hash_bytes, pg_hash_bytes_extended};
use crate::context::FuncCtx;
use crate::datum::Datum;
use bigdecimal::{BigDecimal, ToPrimitive};
use num_bigint::{BigInt, Sign};
use pgarbor_common::{PgError, Result};
use std::cmp::Ordering;

// ---------------------------------------------------------------------------------------------
// width_bucket, in_range, random
// ---------------------------------------------------------------------------------------------

/// `width_bucket(operand, bound1, bound2, count)` (`width_bucket_numeric`).
pub(super) fn f_width_bucket(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let op = nm(arg(args, 0)?)?;
    let b1 = nm(arg(args, 1)?)?;
    let b2 = nm(arg(args, 2)?)?;
    let count = i32_of(arg(args, 3)?)?;
    Ok(Datum::Int4(width_bucket(op, b1, b2, count)?))
}

fn width_bucket(op: &Numeric, b1: &Numeric, b2: &Numeric, count: i32) -> Result<i32> {
    if count <= 0 {
        return Err(PgError::new(INVALID_ARGUMENT_FOR_WIDTH_BUCKET, "count must be greater than zero"));
    }
    if !(op.is_finite() && b1.is_finite() && b2.is_finite()) {
        if op.is_nan() || b1.is_nan() || b2.is_nan() {
            return Err(PgError::new(
                INVALID_ARGUMENT_FOR_WIDTH_BUCKET,
                "operand, lower bound, and upper bound cannot be NaN",
            ));
        }
        if b1.is_infinite() || b2.is_infinite() {
            return Err(PgError::new(INVALID_ARGUMENT_FOR_WIDTH_BUCKET, "lower and upper bounds must be finite"));
        }
    }
    let order = b1.pg_cmp(b2);
    if order == Ordering::Equal {
        return Err(PgError::new(INVALID_ARGUMENT_FOR_WIDTH_BUCKET, "lower bound cannot equal upper bound"));
    }
    let ascending = order == Ordering::Less;
    let below = if ascending {
        op.pg_cmp(b1) == Ordering::Less
    } else {
        op.pg_cmp(b1) == Ordering::Greater
    };
    let beyond = if ascending {
        op.pg_cmp(b2) != Ordering::Less
    } else {
        op.pg_cmp(b2) != Ordering::Greater
    };
    let result = if below {
        BigInt::from(0)
    } else if beyond {
        BigInt::from(i64::from(count) + 1)
    } else {
        match (op, b1, b2) {
            (Numeric::Finite(o), Numeric::Finite(l), Numeric::Finite(u)) => bucket_quotient(o, l, u, count) + BigInt::from(1),
            _ => return Err(PgError::internal("width_bucket: non-finite operand inside the bucket range")),
        }
    };
    result
        .to_i32()
        .ok_or_else(|| PgError::new(NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
}

/// `trunc((operand - bound1) * count / (bound2 - bound1))`, computed exactly.
fn bucket_quotient(op: &BigDecimal, b1: &BigDecimal, b2: &BigDecimal, count: i32) -> BigInt {
    let num = (op - b1) * BigDecimal::from(i64::from(count));
    let den = b2 - b1;
    let (n, d, _) = align(&num, &den);
    // BigInt division truncates toward zero, matching `div_var(..., rscale 0, round false)`.
    n / d
}

/// `in_range_numeric_numeric(val, base, offset, sub, less)`.
pub(super) fn f_in_range(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let val = nm(arg(args, 0)?)?;
    let base = nm(arg(args, 1)?)?;
    let offset = nm(arg(args, 2)?)?;
    let sub = bool_of(arg(args, 3)?)?;
    let less = bool_of(arg(args, 4)?)?;
    Ok(Datum::Bool(in_range(val, base, offset, sub, less)?))
}

pub(super) fn in_range(val: &Numeric, base: &Numeric, offset: &Numeric, sub: bool, less: bool) -> Result<bool> {
    // Reject negative (including -Inf) or NaN offsets.
    let offset_ok = match offset {
        Numeric::Finite(d) => d.sign() != Sign::Minus,
        Numeric::PosInf => true,
        Numeric::NegInf | Numeric::NaN => false,
    };
    if !offset_ok {
        return Err(PgError::new(
            INVALID_PRECEDING_OR_FOLLOWING_SIZE,
            "invalid preceding or following size in window function",
        ));
    }
    // NaN sorts after every non-NaN value (cf. cmp_numerics).
    if val.is_nan() {
        return Ok(if base.is_nan() { true } else { !less });
    }
    if base.is_nan() {
        return Ok(less);
    }
    // Infinite offset (necessarily +Inf here).
    if matches!(offset, Numeric::PosInf) {
        let base_hit = if sub {
            matches!(base, Numeric::PosInf)
        } else {
            matches!(base, Numeric::NegInf)
        };
        let result = if base_hit {
            true
        } else if sub {
            if less {
                matches!(val, Numeric::NegInf)
            } else {
                true
            }
        } else if less {
            true
        } else {
            matches!(val, Numeric::PosInf)
        };
        return Ok(result);
    }
    if let (Numeric::Finite(v), Numeric::Finite(b), Numeric::Finite(o)) = (val, base, offset) {
        let sum = if sub { b - o } else { b + o };
        let ord = v.cmp(&sum);
        return Ok(if less {
            ord != Ordering::Greater
        } else {
            ord != Ordering::Less
        });
    }
    // Remaining cases involve an infinite val or base; the offset is finite here.
    match val {
        Numeric::PosInf => return Ok(if matches!(base, Numeric::PosInf) { true } else { !less }),
        Numeric::NegInf => return Ok(if matches!(base, Numeric::NegInf) { true } else { less }),
        _ => {}
    }
    match base {
        Numeric::NegInf => Ok(!less),
        _ => Ok(less),
    }
}

/// `random(min numeric, max numeric)`: uniform over the multiples of 10^-dscale in [min, max].
pub(super) fn f_random(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let lo = nm(arg(args, 0)?)?;
    let hi = nm(arg(args, 1)?)?;
    if lo.is_nan() {
        return Err(PgError::new(INVALID_PARAMETER_VALUE, "lower bound cannot be NaN"));
    }
    if !lo.is_finite() {
        return Err(PgError::new(INVALID_PARAMETER_VALUE, "lower bound cannot be infinity"));
    }
    if hi.is_nan() {
        return Err(PgError::new(INVALID_PARAMETER_VALUE, "upper bound cannot be NaN"));
    }
    if !hi.is_finite() {
        return Err(PgError::new(INVALID_PARAMETER_VALUE, "upper bound cannot be infinity"));
    }
    let (l, h) = match (lo, hi) {
        (Numeric::Finite(l), Numeric::Finite(h)) => (l, h),
        _ => return Err(PgError::internal("random: non-finite bound after validation")),
    };
    if l > h {
        return Err(PgError::new(
            INVALID_PARAMETER_VALUE,
            "lower bound must be less than or equal to upper bound",
        ));
    }
    let s = dscale_of(l).max(dscale_of(h));
    let lo_i = l.with_scale(s).into_bigint_and_exponent().0;
    let hi_i = h.with_scale(s).into_bigint_and_exponent().0;
    let span = &hi_i - &lo_i;
    let value = if span.sign() == Sign::NoSign { lo_i } else { lo_i + random_offset(&span, s, ctx) };
    Ok(Datum::Numeric(Numeric::Finite(BigDecimal::new(value, s))))
}

/// A uniform integer in [0, span] (`span` > 0, in units of 10^-`scale`), consuming the session
/// generator as PostgreSQL's `random_var` does so that a seed gives the same values: the digits are
/// drawn in base 10000, aligned at the decimal point, and draws above the span are rejected.
fn random_offset(span: &BigInt, scale: i64, ctx: &FuncCtx) -> BigInt {
    const NBASE: u64 = 10_000;
    // Decimal places that pad the last base-10000 digit.
    let pad = (4 - scale.rem_euclid(4)) % 4;
    let step = 10u64.pow(pad as u32);
    let target = span * BigInt::from(step);
    let nbase = BigInt::from(NBASE);
    let mut ndigits = 0usize;
    let mut rest = target.clone();
    while rest.sign() != Sign::NoSign {
        rest /= &nbase;
        ndigits += 1;
    }
    // The leading digits (at most four) are drawn together, bounded by those of the span.
    let lead = ndigits.min(4);
    let mut head = target.clone();
    for _ in lead..ndigits {
        head /= &nbase;
    }
    let head = head.iter_u64_digits().next().unwrap_or(0);
    let whole = if step == 1 { ndigits } else { ndigits - 1 };
    loop {
        let first = if lead == ndigits && step != 1 {
            ctx.session.random_through(head / step) * step
        } else {
            ctx.session.random_through(head)
        };
        let mut value = BigInt::from(first);
        let mut i = lead;
        while i + 3 < whole {
            let mut four = ctx.session.random_through(NBASE.pow(4) - 1);
            for _ in 0..4 {
                value = value * &nbase + four % NBASE;
                four /= NBASE;
            }
            i += 4;
        }
        while i < whole {
            value = value * &nbase + ctx.session.random_through(NBASE - 1);
            i += 1;
        }
        if i < ndigits {
            value = value * &nbase + ctx.session.random_through(NBASE / step - 1) * step;
        }
        if value <= target {
            return value / step;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// hash_numeric (+ extended)
// ---------------------------------------------------------------------------------------------

/// NBASE (base-10000) digit groups of |d| exactly as PostgreSQL stores them after stripping
/// leading and trailing zero groups, plus the weight of the first group. Zero → empty groups.
/// The representation depends only on the value, never on dscale.
pub fn nbase_groups(d: &BigDecimal) -> (Vec<u16>, i64) {
    let (int_val, scale) = d.as_bigint_and_exponent();
    if int_val.sign() == Sign::NoSign {
        return (Vec::new(), 0);
    }
    let frac_len = scale.max(0) as usize;
    let mut digits: Vec<u8> = int_val.magnitude().to_string().into_bytes();
    if digits.len() <= frac_len {
        // Ensure at least one integer digit.
        let mut padded = vec![b'0'; frac_len + 1 - digits.len()];
        padded.extend_from_slice(&digits);
        digits = padded;
    }
    let int_len = digits.len() - frac_len;
    // Integer groups are aligned from the decimal point to the left, fraction groups to the right.
    let lead_pad = (4 - int_len % 4) % 4;
    let trail_pad = (4 - frac_len % 4) % 4;
    let mut all: Vec<u8> = Vec::with_capacity(lead_pad + digits.len() + trail_pad);
    all.extend(std::iter::repeat_n(b'0', lead_pad));
    all.extend_from_slice(&digits);
    all.extend(std::iter::repeat_n(b'0', trail_pad));
    let int_groups = ((int_len + lead_pad) / 4) as i64;
    let groups: Vec<u16> = all
        .chunks(4)
        .map(|c| c.iter().fold(0u16, |acc, &b| acc * 10 + u16::from(b - b'0')))
        .collect();
    let first = groups.iter().position(|&g| g != 0);
    let last = groups.iter().rposition(|&g| g != 0);
    match (first, last) {
        (Some(f), Some(l)) => (groups[f..=l].to_vec(), (int_groups - 1) - f as i64),
        _ => (Vec::new(), 0),
    }
}

fn group_bytes(groups: &[u16]) -> Vec<u8> {
    groups.iter().flat_map(|g| g.to_ne_bytes()).collect()
}

/// `hash_numeric`, or `hash_numeric_extended` when `seed` is given: hash of the NBASE digits
/// (leading/trailing zero groups ignored) XOR weight.
pub(crate) fn hash_value(n: &Numeric, seed: Option<u64>) -> Result<u64> {
    let Numeric::Finite(d) = n else { return Ok(seed.unwrap_or(0)) };
    let (groups, weight) = nbase_groups(d);
    let bytes = group_bytes(&groups);
    match seed {
        None if groups.is_empty() => Ok(u64::from(u32::MAX)),
        None => Ok(u64::from(pg_hash_bytes(&bytes)? ^ weight as i32 as u32)),
        Some(seed) if groups.is_empty() => Ok(seed.wrapping_sub(1)),
        Some(seed) => Ok(pg_hash_bytes_extended(&bytes, seed)? ^ weight as u64),
    }
}

pub(super) fn f_hash_numeric(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(hash_value(nm(arg(args, 0)?)?, None)? as u32 as i32))
}

/// `hash_numeric_extended(numeric, seed)`.
pub(super) fn f_hash_numeric_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let seed = i64_of(arg(args, 1)?)? as u64;
    Ok(Datum::Int8(hash_value(nm(arg(args, 0)?)?, Some(seed))? as i64))
}
