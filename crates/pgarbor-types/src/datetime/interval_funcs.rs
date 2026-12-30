//! `justify_*` helpers and scalar function entry points extracted from `interval`.
use super::*;

// ---------------------------------------------------------------------------------------------
// justify_*
// ---------------------------------------------------------------------------------------------

pub(super) fn justify_days(span: &Interval) -> Result<Interval> {
    let mut r = *span;
    if r.is_infinite() {
        return Ok(r);
    }
    let whole = r.days / DAYS_PER_MONTH;
    r.days -= whole * DAYS_PER_MONTH;
    r.months = r.months.checked_add(whole).ok_or_else(interval_oor)?;
    if r.months > 0 && r.days < 0 {
        r.days += DAYS_PER_MONTH;
        r.months -= 1;
    } else if r.months < 0 && r.days > 0 {
        r.days -= DAYS_PER_MONTH;
        r.months += 1;
    }
    Ok(r)
}

pub(super) fn justify_hours(span: &Interval) -> Result<Interval> {
    let mut r = *span;
    if r.is_infinite() {
        return Ok(r);
    }
    let whole = r.micros / USECS_PER_DAY;
    r.micros -= whole * USECS_PER_DAY;
    // |whole| <= ~1.07e8, always fits i32
    r.days = r.days.checked_add(whole as i32).ok_or_else(interval_oor)?;
    if r.days > 0 && r.micros < 0 {
        r.micros += USECS_PER_DAY;
        r.days -= 1;
    } else if r.days < 0 && r.micros > 0 {
        r.micros -= USECS_PER_DAY;
        r.days += 1;
    }
    Ok(r)
}

pub(super) fn justify_interval(span: &Interval) -> Result<Interval> {
    let mut r = *span;
    if r.is_infinite() {
        return Ok(r);
    }
    if (r.days > 0 && r.micros > 0) || (r.days < 0 && r.micros < 0) {
        let whole = r.days / DAYS_PER_MONTH;
        r.days -= whole * DAYS_PER_MONTH;
        r.months = r.months.checked_add(whole).ok_or_else(interval_oor)?;
    }
    let whole_day = r.micros / USECS_PER_DAY;
    r.micros -= whole_day * USECS_PER_DAY;
    r.days = r.days.checked_add(whole_day as i32).ok_or_else(interval_oor)?;

    let whole = r.days / DAYS_PER_MONTH;
    r.days -= whole * DAYS_PER_MONTH;
    r.months = r.months.checked_add(whole).ok_or_else(interval_oor)?;

    if r.months > 0 && (r.days < 0 || (r.days == 0 && r.micros < 0)) {
        r.days += DAYS_PER_MONTH;
        r.months -= 1;
    } else if r.months < 0 && (r.days > 0 || (r.days == 0 && r.micros > 0)) {
        r.days -= DAYS_PER_MONTH;
        r.months += 1;
    }

    if r.days > 0 && r.micros < 0 {
        r.micros += USECS_PER_DAY;
        r.days -= 1;
    } else if r.days < 0 && r.micros > 0 {
        r.micros -= USECS_PER_DAY;
        r.days += 1;
    }
    Ok(r)
}

// ---------------------------------------------------------------------------------------------
// Registry entry points
// ---------------------------------------------------------------------------------------------

fn arg_interval(args: &[Datum], i: usize) -> Result<Interval> {
    match args.get(i) {
        Some(Datum::Interval(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("Interval", other)),
        None => Err(PgError::internal("interval function called with too few arguments")),
    }
}

fn arg_f64(args: &[Datum], i: usize) -> Result<f64> {
    match args.get(i) {
        Some(Datum::Float8(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("Float8", other)),
        None => Err(PgError::internal("interval function called with too few arguments")),
    }
}

fn arg_bool(args: &[Datum], i: usize) -> Result<bool> {
    match args.get(i) {
        Some(Datum::Bool(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("Bool", other)),
        None => Err(PgError::internal("interval function called with too few arguments")),
    }
}

fn cmp_args(args: &[Datum]) -> Result<std::cmp::Ordering> {
    let a = arg_interval(args, 0)?;
    let b = arg_interval(args, 1)?;
    Ok(a.cmp_span().cmp(&b.cmp_span()))
}

pub(super) fn f_pl(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(add(&arg_interval(args, 0)?, &arg_interval(args, 1)?)?))
}

pub(super) fn f_mi(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(sub(&arg_interval(args, 0)?, &arg_interval(args, 1)?)?))
}

pub(super) fn f_um(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(neg(&arg_interval(args, 0)?)?))
}

pub(super) fn f_mul(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(mul(&arg_interval(args, 0)?, arg_f64(args, 1)?)?))
}

pub(super) fn f_mul_d(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(mul(&arg_interval(args, 1)?, arg_f64(args, 0)?)?))
}

pub(super) fn f_div(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(div(&arg_interval(args, 0)?, arg_f64(args, 1)?)?))
}

pub(super) fn f_eq(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(cmp_args(args)?.is_eq()))
}

pub(super) fn f_ne(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(cmp_args(args)?.is_ne()))
}

pub(super) fn f_lt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(cmp_args(args)?.is_lt()))
}

pub(super) fn f_le(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(cmp_args(args)?.is_le()))
}

pub(super) fn f_gt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(cmp_args(args)?.is_gt()))
}

pub(super) fn f_ge(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(cmp_args(args)?.is_ge()))
}

pub(super) fn f_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(cmp_args(args)? as i32))
}

pub(super) fn f_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = (arg_interval(args, 0)?, arg_interval(args, 1)?);
    Ok(Datum::Interval(if cmp_args(args)?.is_gt() { a } else { b }))
}

pub(super) fn f_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = (arg_interval(args, 0)?, arg_interval(args, 1)?);
    Ok(Datum::Interval(if cmp_args(args)?.is_lt() { a } else { b }))
}

/// Low 64 bits of the comparison span, as PG hashes.
pub(crate) fn hash_input(iv: &Interval) -> i64 {
    iv.cmp_span() as i64
}

pub(super) fn f_hash(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = hash_input(&arg_interval(args, 0)?);
    // hashint8
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    let x = lo ^ if v >= 0 { hi } else { !hi };
    Ok(Datum::Int4(compare::pg_hash_uint32(x)? as i32))
}

pub(super) fn f_hash_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = hash_input(&arg_interval(args, 0)?);
    let seed = match args.get(1) {
        Some(Datum::Int8(s)) => *s as u64,
        Some(other) => return Err(type_mismatch("Int8", other)),
        None => return Err(PgError::internal("interval_hash_extended called with too few arguments")),
    };
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    let x = lo ^ if v >= 0 { hi } else { !hi };
    Ok(Datum::Int8(compare::pg_hash_uint32_extended(x, seed)? as i64))
}

pub(super) fn f_finite(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(!arg_interval(args, 0)?.is_infinite()))
}

pub(super) fn f_justify_days(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(justify_days(&arg_interval(args, 0)?)?))
}

pub(super) fn f_justify_hours(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(justify_hours(&arg_interval(args, 0)?)?))
}

pub(super) fn f_justify_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(justify_interval(&arg_interval(args, 0)?)?))
}

pub(super) fn f_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let iv = arg_interval(args, 0)?;
    if iv.is_infinite() {
        return Err(out_of_range_msg("cannot convert infinite interval to time"));
    }
    let mut t = iv.micros % USECS_PER_DAY;
    if t < 0 {
        t += USECS_PER_DAY;
    }
    Ok(Datum::Time(t))
}

fn out_of_range_msg(msg: &str) -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, msg)
}

pub(super) fn f_in_range(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let val = arg_interval(args, 0)?;
    let base = arg_interval(args, 1)?;
    let offset = arg_interval(args, 2)?;
    let sub_flag = arg_bool(args, 3)?;
    let less = arg_bool(args, 4)?;

    if sign_of(&offset) < 0 {
        return Err(PgError::new(
            SqlState(*b"22013"),
            "invalid preceding or following size in window function",
        ));
    }
    if offset == Interval::INFINITY
        && (if sub_flag { base == Interval::INFINITY } else { base == Interval::NEG_INFINITY })
    {
        return Ok(Datum::Bool(true));
    }
    let sum = if sub_flag { sub(&base, &offset)? } else { add(&base, &offset)? };
    let c = val.cmp_span().cmp(&sum.cmp_span());
    Ok(Datum::Bool(if less { c.is_le() } else { c.is_ge() }))
}
