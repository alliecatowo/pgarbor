//! `date` operators, comparisons, arithmetic, casts, and constructors, split from `date.rs`.
use super::{
    cmp_date_ts, cmp_date_tstz, date_range_ymd, date_to_timestamp, date_to_timestamptz, field_overflow_ymd,
    is_not_finite, is_valid_date, is_valid_julian, midnight_wide, ts_in_range, ts_overflow_error, ymd_to_days,
};
use super::super::calendar;
use super::super::interval;
use super::super::timestamp::timestamp_add_interval;
use super::super::USECS_PER_SEC;
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum, Interval, TIMESTAMP_INFINITY, TIMESTAMP_NEG_INFINITY};
use crate::func::{FuncImpl, ScalarFn};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

/// Function registry hook (see `crate::func`).
pub(super) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.oid {
        // SQL-language builtin (empty prosrc): integer_pl_date(int4, date).
        2550 => integer_pl_date,
        _ => match proc.prosrc {
            "date_eq" => date_eq,
            "date_ne" => date_ne,
            "date_lt" => date_lt,
            "date_le" => date_le,
            "date_gt" => date_gt,
            "date_ge" => date_ge,
            "date_cmp" => date_cmp,
            "date_larger" => date_larger,
            "date_smaller" => date_smaller,
            "date_mi" => date_mi,
            "date_pli" => date_pli,
            "date_mii" => date_mii,
            "date_pl_interval" => date_pl_interval,
            "date_mi_interval" => date_mi_interval,
            "date_finite" => date_finite,
            "date_timestamp" => date_timestamp,
            "date_timestamptz" => date_timestamptz,
            "datetime_timestamp" => datetime_timestamp,
            "datetimetz_timestamptz" => datetimetz_timestamptz,
            "make_date" => make_date,
            "in_range_date_interval" => in_range_date_interval,
            "hashdate" => hashdate,
            "hashdateextended" => hashdateextended,
            "date_eq_timestamp" => date_eq_timestamp,
            "date_ne_timestamp" => date_ne_timestamp,
            "date_lt_timestamp" => date_lt_timestamp,
            "date_le_timestamp" => date_le_timestamp,
            "date_gt_timestamp" => date_gt_timestamp,
            "date_ge_timestamp" => date_ge_timestamp,
            "date_cmp_timestamp" => date_cmp_timestamp,
            "date_eq_timestamptz" => date_eq_timestamptz,
            "date_ne_timestamptz" => date_ne_timestamptz,
            "date_lt_timestamptz" => date_lt_timestamptz,
            "date_le_timestamptz" => date_le_timestamptz,
            "date_gt_timestamptz" => date_gt_timestamptz,
            "date_ge_timestamptz" => date_ge_timestamptz,
            "date_cmp_timestamptz" => date_cmp_timestamptz,
            _ => return None,
        },
    };
    Some(FuncImpl::Scalar(f))
}

// ---- argument access -------------------------------------------------------------------------

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal(format!("date function: missing argument {i}")))
}

fn arg_date(args: &[Datum], i: usize) -> Result<i32> {
    match arg(args, i)? {
        Datum::Date(v) => Ok(*v),
        other => Err(type_mismatch("Date", other)),
    }
}

fn arg_i32(args: &[Datum], i: usize) -> Result<i32> {
    match arg(args, i)? {
        Datum::Int4(v) => Ok(*v),
        other => Err(type_mismatch("Int4", other)),
    }
}

fn arg_i64(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("Int8", other)),
    }
}

fn arg_bool(args: &[Datum], i: usize) -> Result<bool> {
    match arg(args, i)? {
        Datum::Bool(v) => Ok(*v),
        other => Err(type_mismatch("Bool", other)),
    }
}

fn arg_timestamp(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::Timestamp(v) => Ok(*v),
        other => Err(type_mismatch("Timestamp", other)),
    }
}

fn arg_timestamptz(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::TimestampTz(v) => Ok(*v),
        other => Err(type_mismatch("TimestampTz", other)),
    }
}

fn arg_time(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::Time(v) => Ok(*v),
        other => Err(type_mismatch("Time", other)),
    }
}

fn arg_timetz(args: &[Datum], i: usize) -> Result<(i64, i32)> {
    match arg(args, i)? {
        Datum::TimeTz(t, zone) => Ok((*t, *zone)),
        other => Err(type_mismatch("TimeTz", other)),
    }
}

fn arg_interval(args: &[Datum], i: usize) -> Result<Interval> {
    match arg(args, i)? {
        Datum::Interval(v) => Ok(*v),
        other => Err(type_mismatch("Interval", other)),
    }
}

// ---- comparisons -----------------------------------------------------------------------------

fn cmp_to_i32(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

fn date_pair_ord(args: &[Datum]) -> Result<Ordering> {
    Ok(arg_date(args, 0)?.cmp(&arg_date(args, 1)?))
}

fn bool_of_date_cmp(args: &[Datum], want: fn(Ordering) -> bool) -> Result<Datum> {
    Ok(Datum::Bool(want(date_pair_ord(args)?)))
}

fn date_eq(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    bool_of_date_cmp(args, Ordering::is_eq)
}

fn date_ne(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    bool_of_date_cmp(args, Ordering::is_ne)
}

fn date_lt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    bool_of_date_cmp(args, Ordering::is_lt)
}

fn date_le(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    bool_of_date_cmp(args, Ordering::is_le)
}

fn date_gt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    bool_of_date_cmp(args, Ordering::is_gt)
}

fn date_ge(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    bool_of_date_cmp(args, Ordering::is_ge)
}

fn date_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(cmp_to_i32(date_pair_ord(args)?)))
}

fn date_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_date(args, 0)?;
    let b = arg_date(args, 1)?;
    Ok(Datum::Date(if a > b { a } else { b }))
}

fn date_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_date(args, 0)?;
    let b = arg_date(args, 1)?;
    Ok(Datum::Date(if a < b { a } else { b }))
}

fn date_finite(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(!is_not_finite(arg_date(args, 0)?)))
}

fn hashdate(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let d = arg_date(args, 0)?;
    Ok(Datum::Int4(crate::compare::pg_hash_uint32(d as u32)? as i32))
}

fn hashdateextended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let d = arg_date(args, 0)?;
    let seed = arg_i64(args, 1)?;
    Ok(Datum::Int8(crate::compare::pg_hash_uint32_extended(d as u32, seed as u64)? as i64))
}

// date vs timestamp

fn date_ts_ord(args: &[Datum]) -> Result<Ordering> {
    Ok(cmp_date_ts(arg_date(args, 0)?, arg_timestamp(args, 1)?))
}

pub(super) fn date_eq_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_ts_ord(args)?.is_eq()))
}

fn date_ne_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_ts_ord(args)?.is_ne()))
}

fn date_lt_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_ts_ord(args)?.is_lt()))
}

fn date_le_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_ts_ord(args)?.is_le()))
}

fn date_gt_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_ts_ord(args)?.is_gt()))
}

fn date_ge_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_ts_ord(args)?.is_ge()))
}

fn date_cmp_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(cmp_to_i32(date_ts_ord(args)?)))
}

// date vs timestamptz (midnight in the session zone)

fn date_tstz_ord(args: &[Datum], ctx: &FuncCtx) -> Result<Ordering> {
    cmp_date_tstz(arg_date(args, 0)?, arg_timestamptz(args, 1)?, &ctx.io.time_zone)
}

fn date_eq_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_tstz_ord(args, ctx)?.is_eq()))
}

fn date_ne_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_tstz_ord(args, ctx)?.is_ne()))
}

fn date_lt_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_tstz_ord(args, ctx)?.is_lt()))
}

fn date_le_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_tstz_ord(args, ctx)?.is_le()))
}

fn date_gt_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_tstz_ord(args, ctx)?.is_gt()))
}

fn date_ge_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(date_tstz_ord(args, ctx)?.is_ge()))
}

fn date_cmp_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(cmp_to_i32(date_tstz_ord(args, ctx)?)))
}

// ---- arithmetic ------------------------------------------------------------------------------

fn date_add_days(d: i32, days: i32) -> Result<i32> {
    if is_not_finite(d) {
        return Ok(d);
    }
    let r = d.checked_add(days).ok_or_else(date_out_of_range_plain)?;
    if !is_valid_date(r) {
        return Err(date_out_of_range_plain());
    }
    Ok(r)
}

fn date_sub_days(d: i32, days: i32) -> Result<i32> {
    if is_not_finite(d) {
        return Ok(d);
    }
    let r = d.checked_sub(days).ok_or_else(date_out_of_range_plain)?;
    if !is_valid_date(r) {
        return Err(date_out_of_range_plain());
    }
    Ok(r)
}

fn date_out_of_range_plain() -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "date out of range")
}

pub(super) fn date_pli(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Date(date_add_days(arg_date(args, 0)?, arg_i32(args, 1)?)?))
}

fn date_mii(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Date(date_sub_days(arg_date(args, 0)?, arg_i32(args, 1)?)?))
}

fn integer_pl_date(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Date(date_add_days(arg_date(args, 1)?, arg_i32(args, 0)?)?))
}

pub(super) fn date_mi(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_date(args, 0)?;
    let b = arg_date(args, 1)?;
    if is_not_finite(a) || is_not_finite(b) {
        return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "cannot subtract infinite dates"));
    }
    let diff = a as i64 - b as i64;
    match i32::try_from(diff) {
        Ok(v) => Ok(Datum::Int4(v)),
        Err(_) => Err(date_out_of_range_plain()),
    }
}

pub(super) fn date_pl_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = date_to_timestamp(arg_date(args, 0)?)?;
    let span = arg_interval(args, 1)?;
    Ok(Datum::Timestamp(timestamp_add_interval(ts, &span)?))
}

pub(super) fn date_mi_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = date_to_timestamp(arg_date(args, 0)?)?;
    let span = arg_interval(args, 1)?;
    Ok(Datum::Timestamp(timestamp_add_interval(ts, &interval::neg(&span)?)?))
}

// ---- casts and constructors ------------------------------------------------------------------

fn date_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Timestamp(date_to_timestamp(arg_date(args, 0)?)?))
}

fn date_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let d = arg_date(args, 0)?;
    Ok(Datum::TimestampTz(date_to_timestamptz(d, &ctx.io.time_zone)?))
}

fn datetime_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = date_to_timestamp(arg_date(args, 0)?)?;
    let t = arg_time(args, 1)?;
    if ts == TIMESTAMP_INFINITY || ts == TIMESTAMP_NEG_INFINITY {
        return Ok(Datum::Timestamp(ts));
    }
    let r = ts as i128 + t as i128;
    if !ts_in_range(r) {
        return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "timestamp out of range"));
    }
    Ok(Datum::Timestamp(r as i64))
}

fn datetimetz_timestamptz(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let d = arg_date(args, 0)?;
    let (t, zone) = arg_timetz(args, 1)?;
    if is_not_finite(d) {
        return Ok(Datum::TimestampTz(date_to_timestamp(d)?));
    }
    let local = midnight_wide(d);
    if !ts_in_range(local) {
        return Err(ts_overflow_error());
    }
    // `zone` is seconds WEST of UTC, so UTC = local + t + zone.
    let r = local + t as i128 + zone as i128 * USECS_PER_SEC as i128;
    if !ts_in_range(r) {
        return Err(ts_overflow_error());
    }
    Ok(Datum::TimestampTz(r as i64))
}

/// `make_date(year, month, day)` (PG `make_date`, with `ValidateDate` for DTK_DATE_M).
pub(super) fn make_date(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let year_in = arg_i32(args, 0)?;
    let mon = arg_i32(args, 1)?;
    let mday = arg_i32(args, 2)?;

    // Negative years are BC; the magnitude is stored positive until ValidateDate.
    let bc = year_in < 0;
    let year = if bc {
        match year_in.checked_neg() {
            Some(v) => v,
            None => return Err(field_overflow_ymd(year_in, mon, mday)),
        }
    } else {
        year_in
    };
    // No year zero in AD/BC notation.
    if year <= 0 {
        return Err(field_overflow_ymd(year, mon, mday));
    }
    // Internally 1 BC is year 0, 2 BC is -1, ...
    let astro = if bc { -(year - 1) } else { year };

    if !(1..=12).contains(&mon) {
        return Err(field_overflow_ymd(astro, mon, mday));
    }
    if mday < 1 || mday > calendar::days_in_month(astro, mon) {
        return Err(field_overflow_ymd(astro, mon, mday));
    }
    if !is_valid_julian(astro, mon) {
        return Err(date_range_ymd(astro, mon, mday));
    }
    match ymd_to_days(astro, mon, mday) {
        Some(d) => Ok(Datum::Date(d)),
        None => Err(date_range_ymd(astro, mon, mday)),
    }
}

/// `in_range(date, date, interval, bool, bool)` for window RANGE frames (PG delegates to
/// `in_range_timestamp_interval` on the midnight timestamps).
fn in_range_date_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let val = date_to_timestamp(arg_date(args, 0)?)?;
    let base = date_to_timestamp(arg_date(args, 1)?)?;
    let offset = arg_interval(args, 2)?;
    let sub = arg_bool(args, 3)?;
    let less = arg_bool(args, 4)?;

    if offset.cmp_span() < 0 {
        return Err(PgError::new(
            SqlState(*b"22013"),
            "invalid preceding or following size in window function",
        ));
    }
    // Both base and offset infinite: every value is within range (PG in_range_timestamp_interval).
    if offset == Interval::INFINITY
        && (if sub { base == TIMESTAMP_INFINITY } else { base == TIMESTAMP_NEG_INFINITY })
    {
        return Ok(Datum::Bool(true));
    }
    let span = if sub { interval::neg(&offset)? } else { offset };
    let sum = timestamp_add_interval(base, &span)?;
    Ok(Datum::Bool(if less { val <= sum } else { val >= sum }))
}
