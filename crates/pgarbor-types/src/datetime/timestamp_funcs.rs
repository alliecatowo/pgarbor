use super::*;

// ---------------------------------------------------------------------------------------------
// Builtin function implementations
// ---------------------------------------------------------------------------------------------

/// Generates `name_eq .. name_ge` (bool) and `name_cmp` (int4) over one comparison function.
macro_rules! cmp_family {
    ($cmp:ident, $eq:ident, $ne:ident, $lt:ident, $le:ident, $gt:ident, $ge:ident, $ord:ident) => {
        fn $eq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Bool($cmp(args, ctx)? == 0))
        }
        fn $ne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Bool($cmp(args, ctx)? != 0))
        }
        fn $lt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Bool($cmp(args, ctx)? < 0))
        }
        fn $le(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Bool($cmp(args, ctx)? <= 0))
        }
        fn $gt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Bool($cmp(args, ctx)? > 0))
        }
        fn $ge(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Bool($cmp(args, ctx)? >= 0))
        }
        fn $ord(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Int4($cmp(args, ctx)?))
        }
    };
}

fn cmp_ts_ts(args: &[Datum], _ctx: &FuncCtx) -> Result<i32> {
    Ok(cmp_i64(ts_arg(arg(args, 0)?)?, ts_arg(arg(args, 1)?)?))
}

fn cmp_ts_date(args: &[Datum], _ctx: &FuncCtx) -> Result<i32> {
    let ts = ts_arg(arg(args, 0)?)?;
    let d = date_arg(arg(args, 1)?)?;
    Ok(-cmp_date_ts(d, ts))
}

fn cmp_tz_date(args: &[Datum], ctx: &FuncCtx) -> Result<i32> {
    let tstz = ts_arg(arg(args, 0)?)?;
    let d = date_arg(arg(args, 1)?)?;
    Ok(-cmp_date_tstz(&ctx.io.time_zone, d, tstz)?)
}

fn cmp_ts_tz(args: &[Datum], ctx: &FuncCtx) -> Result<i32> {
    let ts = ts_arg(arg(args, 0)?)?;
    let tstz = ts_arg(arg(args, 1)?)?;
    cmp_ts_tstz(&ctx.io.time_zone, ts, tstz)
}

fn cmp_tz_ts(args: &[Datum], ctx: &FuncCtx) -> Result<i32> {
    let tstz = ts_arg(arg(args, 0)?)?;
    let ts = ts_arg(arg(args, 1)?)?;
    Ok(-cmp_ts_tstz(&ctx.io.time_zone, ts, tstz)?)
}

cmp_family!(cmp_ts_ts, ts_eq, ts_ne, ts_lt, ts_le, ts_gt, ts_ge, ts_cmp);
cmp_family!(cmp_ts_date, ts_date_eq, ts_date_ne, ts_date_lt, ts_date_le, ts_date_gt, ts_date_ge, ts_date_cmp);
cmp_family!(cmp_tz_date, tz_date_eq, tz_date_ne, tz_date_lt, tz_date_le, tz_date_gt, tz_date_ge, tz_date_cmp);
cmp_family!(cmp_ts_tz, ts_tz_eq, ts_tz_ne, ts_tz_lt, ts_tz_le, ts_tz_gt, ts_tz_ge, ts_tz_cmp);
cmp_family!(cmp_tz_ts, tz_ts_eq, tz_ts_ne, tz_ts_lt, tz_ts_le, tz_ts_gt, tz_ts_ge, tz_ts_cmp);

fn ts_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg(args, 0)?;
    let b = arg(args, 1)?;
    Ok(if ts_arg(a)? > ts_arg(b)? { a.clone() } else { b.clone() })
}

fn ts_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg(args, 0)?;
    let b = arg(args, 1)?;
    Ok(if ts_arg(a)? < ts_arg(b)? { a.clone() } else { b.clone() })
}

fn hash_ts(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = ts_arg(arg(args, 0)?)?;
    let h = compare::pg_hash_uint32(hash_fold(v))?;
    Ok(Datum::Int4(h as i32))
}

fn hash_ts_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = ts_arg(arg(args, 0)?)?;
    let seed = int8_arg(arg(args, 1)?)? as u64;
    let h = compare::pg_hash_uint32_extended(hash_fold(v), seed)?;
    Ok(Datum::Int8(h as i64))
}

fn ts_finite(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(is_finite_ts(ts_arg(arg(args, 0)?)?)))
}

fn ts_mi(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = ts_arg(arg(args, 0)?)?;
    let b = ts_arg(arg(args, 1)?)?;
    Ok(Datum::Interval(timestamp_diff(a, b)?))
}

fn ts_pl_iv(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(arg(args, 0)?)?;
    let iv = iv_arg(arg(args, 1)?)?;
    Ok(Datum::Timestamp(timestamp_add_interval(ts, &iv)?))
}

fn ts_mi_iv(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(arg(args, 0)?)?;
    let iv = interval::neg(&iv_arg(arg(args, 1)?)?)?;
    Ok(Datum::Timestamp(timestamp_add_interval(ts, &iv)?))
}

fn tz_pl_iv(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let tstz = ts_arg(arg(args, 0)?)?;
    let iv = iv_arg(arg(args, 1)?)?;
    Ok(Datum::TimestampTz(tz_add_interval(&ctx.io.time_zone, tstz, &iv)?))
}

fn tz_mi_iv(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let tstz = ts_arg(arg(args, 0)?)?;
    let iv = interval::neg(&iv_arg(arg(args, 1)?)?)?;
    Ok(Datum::TimestampTz(tz_add_interval(&ctx.io.time_zone, tstz, &iv)?))
}

/// `timestamp::timestamptz` (PG `timestamp_timestamptz`).
fn cast_ts_tz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(arg(args, 0)?)?;
    if !is_finite_ts(ts) {
        return Ok(Datum::TimestampTz(ts));
    }
    Ok(Datum::TimestampTz(local_to_utc_strict(&ctx.io.time_zone, ts)?))
}

/// `timestamptz::timestamp` (PG `timestamptz_timestamp`).
fn cast_tz_ts(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let tstz = ts_arg(arg(args, 0)?)?;
    if !is_finite_ts(tstz) {
        return Ok(Datum::Timestamp(tstz));
    }
    let local = ensure_valid(utc_to_local(&ctx.io.time_zone, tstz)?)?;
    Ok(Datum::Timestamp(local))
}

/// `timestamp::date` (PG `timestamp_date`).
fn cast_ts_date(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(arg(args, 0)?)?;
    if ts == TIMESTAMP_INFINITY {
        return Ok(Datum::Date(DATE_INFINITY));
    }
    if ts == TIMESTAMP_NEG_INFINITY {
        return Ok(Datum::Date(DATE_NEG_INFINITY));
    }
    let days = i32::try_from(ts.div_euclid(USECS_PER_DAY)).map_err(|_| out_of_range_ts())?;
    Ok(Datum::Date(days))
}

/// `timestamptz::date` in the session zone (PG `timestamptz_date`).
fn cast_tz_date(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let tstz = ts_arg(arg(args, 0)?)?;
    if tstz == TIMESTAMP_INFINITY {
        return Ok(Datum::Date(DATE_INFINITY));
    }
    if tstz == TIMESTAMP_NEG_INFINITY {
        return Ok(Datum::Date(DATE_NEG_INFINITY));
    }
    let local = utc_to_local(&ctx.io.time_zone, tstz)?;
    let days = i32::try_from(local.div_euclid(USECS_PER_DAY)).map_err(|_| out_of_range_ts())?;
    Ok(Datum::Date(days))
}

/// `timestamp::time` (PG `timestamp_time`): infinities give NULL.
fn cast_ts_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(arg(args, 0)?)?;
    if !is_finite_ts(ts) {
        return Ok(Datum::Null);
    }
    Ok(Datum::Time(tod_of_local(ts)))
}

/// `timestamptz::time` in the session zone (PG `timestamptz_time`).
fn cast_tz_time(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let tstz = ts_arg(arg(args, 0)?)?;
    if !is_finite_ts(tstz) {
        return Ok(Datum::Null);
    }
    let local = utc_to_local(&ctx.io.time_zone, tstz)?;
    Ok(Datum::Time(tod_of_local(local)))
}

/// `timestamptz::timetz` (PG `timestamptz_timetz`): zone is seconds WEST of UTC.
fn cast_tz_timetz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let tstz = ts_arg(arg(args, 0)?)?;
    if !is_finite_ts(tstz) {
        return Ok(Datum::Null);
    }
    let setting = &ctx.io.time_zone;
    let east = tz::offset_at_utc(setting, tstz)?;
    let local = utc_to_local(setting, tstz)?;
    Ok(Datum::TimeTz(tod_of_local(local), -east))
}

/// SQL `timestamptz(date, time)`: `CAST(date + time AS timestamptz)`.
fn make_tz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let d = date_arg(arg(args, 0)?)?;
    let t = time_arg(arg(args, 1)?)?;
    let local = date_plus_time(d, t)?;
    Ok(Datum::TimestampTz(if is_finite_ts(local) {
        local_to_utc_strict(&ctx.io.time_zone, local)?
    } else {
        local
    }))
}

/// SQL `timedate_pl(time, date)` = `date + time`.
fn time_date_pl(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t = time_arg(arg(args, 0)?)?;
    let d = date_arg(arg(args, 1)?)?;
    Ok(Datum::Timestamp(date_plus_time(d, t)?))
}

/// SQL `timetzdate_pl(timetz, date)` = `date + timetz` (PG `datetimetz_timestamptz`).
fn timetz_date_pl(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t, zone) = timetz_arg(arg(args, 0)?)?;
    let d = date_arg(arg(args, 1)?)?;
    if d == DATE_INFINITY {
        return Ok(Datum::TimestampTz(TIMESTAMP_INFINITY));
    }
    if d == DATE_NEG_INFINITY {
        return Ok(Datum::TimestampTz(TIMESTAMP_NEG_INFINITY));
    }
    if d >= DATE_OVERFLOW_DAYS {
        return Err(date_out_of_range_for_ts());
    }
    let v = i64::from(d) * USECS_PER_DAY + t + i64::from(zone) * USECS_PER_SEC;
    if !is_valid_ts(v) {
        return Err(date_out_of_range_for_ts());
    }
    Ok(Datum::TimestampTz(v))
}

/// SQL `interval_pl_date(interval, date)` = `date + interval` (timestamp result).
fn iv_pl_date(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let iv = iv_arg(arg(args, 0)?)?;
    let d = date_arg(arg(args, 1)?)?;
    let base = date_to_ts_strict(d)?;
    Ok(Datum::Timestamp(timestamp_add_interval(base, &iv)?))
}

/// SQL `interval_pl_timestamp(interval, timestamp)`.
fn iv_pl_ts(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let iv = iv_arg(arg(args, 0)?)?;
    let ts = ts_arg(arg(args, 1)?)?;
    Ok(Datum::Timestamp(timestamp_add_interval(ts, &iv)?))
}

/// SQL `interval_pl_timestamptz(interval, timestamptz)`.
fn iv_pl_tz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let iv = iv_arg(arg(args, 0)?)?;
    let tstz = ts_arg(arg(args, 1)?)?;
    Ok(Datum::TimestampTz(tz_add_interval(&ctx.io.time_zone, tstz, &iv)?))
}

/// `in_range_timestamp_interval(val, base, offset, sub, less)`.
fn in_range_ts(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let val = ts_arg(arg(args, 0)?)?;
    let base = ts_arg(arg(args, 1)?)?;
    let offset = iv_arg(arg(args, 2)?)?;
    let sub = bool_arg(arg(args, 3)?)?;
    let less = bool_arg(arg(args, 4)?)?;
    Ok(Datum::Bool(in_range_impl(&ctx.io.time_zone, val, base, &offset, sub, less, false)?))
}

/// `in_range_timestamptz_interval(val, base, offset, sub, less)`.
fn in_range_tz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let val = ts_arg(arg(args, 0)?)?;
    let base = ts_arg(arg(args, 1)?)?;
    let offset = iv_arg(arg(args, 2)?)?;
    let sub = bool_arg(arg(args, 3)?)?;
    let less = bool_arg(arg(args, 4)?)?;
    Ok(Datum::Bool(in_range_impl(&ctx.io.time_zone, val, base, &offset, sub, less, true)?))
}

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = if proc.prosrc.is_empty() {
        // SQL-language builtins have no C symbol: match on the OID.
        match proc.oid {
            1176 => make_tz,
            1296 => time_date_pl,
            1298 => timetz_date_pl,
            2546 => iv_pl_date,
            2548 => iv_pl_ts,
            2549 => iv_pl_tz,
            _ => return None,
        }
    } else {
        match proc.prosrc {
            "timestamp_eq" => ts_eq,
            "timestamp_ne" => ts_ne,
            "timestamp_lt" => ts_lt,
            "timestamp_le" => ts_le,
            "timestamp_gt" => ts_gt,
            "timestamp_ge" => ts_ge,
            "timestamp_cmp" => ts_cmp,
            "timestamp_eq_date" => ts_date_eq,
            "timestamp_ne_date" => ts_date_ne,
            "timestamp_lt_date" => ts_date_lt,
            "timestamp_le_date" => ts_date_le,
            "timestamp_gt_date" => ts_date_gt,
            "timestamp_ge_date" => ts_date_ge,
            "timestamp_cmp_date" => ts_date_cmp,
            "timestamptz_eq_date" => tz_date_eq,
            "timestamptz_ne_date" => tz_date_ne,
            "timestamptz_lt_date" => tz_date_lt,
            "timestamptz_le_date" => tz_date_le,
            "timestamptz_gt_date" => tz_date_gt,
            "timestamptz_ge_date" => tz_date_ge,
            "timestamptz_cmp_date" => tz_date_cmp,
            "timestamp_eq_timestamptz" => ts_tz_eq,
            "timestamp_ne_timestamptz" => ts_tz_ne,
            "timestamp_lt_timestamptz" => ts_tz_lt,
            "timestamp_le_timestamptz" => ts_tz_le,
            "timestamp_gt_timestamptz" => ts_tz_gt,
            "timestamp_ge_timestamptz" => ts_tz_ge,
            "timestamp_cmp_timestamptz" => ts_tz_cmp,
            "timestamptz_eq_timestamp" => tz_ts_eq,
            "timestamptz_ne_timestamp" => tz_ts_ne,
            "timestamptz_lt_timestamp" => tz_ts_lt,
            "timestamptz_le_timestamp" => tz_ts_le,
            "timestamptz_gt_timestamp" => tz_ts_gt,
            "timestamptz_ge_timestamp" => tz_ts_ge,
            "timestamptz_cmp_timestamp" => tz_ts_cmp,
            "timestamp_larger" => ts_larger,
            "timestamp_smaller" => ts_smaller,
            "timestamp_hash" | "timestamptz_hash" => hash_ts,
            "timestamp_hash_extended" | "timestamptz_hash_extended" => hash_ts_extended,
            "timestamp_finite" => ts_finite,
            "timestamp_mi" => ts_mi,
            "timestamp_pl_interval" => ts_pl_iv,
            "timestamp_mi_interval" => ts_mi_iv,
            "timestamptz_pl_interval" => tz_pl_iv,
            "timestamptz_mi_interval" => tz_mi_iv,
            "timestamp_timestamptz" => cast_ts_tz,
            "timestamptz_timestamp" => cast_tz_ts,
            "timestamp_date" => cast_ts_date,
            "timestamptz_date" => cast_tz_date,
            "timestamp_time" => cast_ts_time,
            "timestamptz_time" => cast_tz_time,
            "timestamptz_timetz" => cast_tz_timetz,
            "in_range_timestamp_interval" => in_range_ts,
            "in_range_timestamptz_interval" => in_range_tz,
            _ => return None,
        }
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a Timestamp-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-28", format!("function {}", proc.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{IoConfig, IoCtx};
    use crate::datetime::USECS_PER_SEC;

    /// Local (no zone) timestamp of a calendar date at midnight.
    fn ts_of(y: i32, m: i32, d: i32) -> i64 {
        (i64::from(date2j(y, m, d)) - i64::from(POSTGRES_EPOCH_JDATE)) * USECS_PER_DAY
    }

    #[test]
    fn precision_rounds_half_away_from_zero() {
        assert_eq!(adjust_timestamp_precision(125_000, 2).unwrap(), 130_000);
        assert_eq!(adjust_timestamp_precision(-125_000, 2).unwrap(), -130_000);
        assert_eq!(adjust_timestamp_precision(500_000, 0).unwrap(), 1_000_000);
        assert_eq!(adjust_timestamp_precision(123_456, 6).unwrap(), 123_456);
        assert_eq!(adjust_timestamp_precision(123_456, -1).unwrap(), 123_456);
        assert_eq!(adjust_timestamp_precision(TIMESTAMP_INFINITY, 0).unwrap(), TIMESTAMP_INFINITY);
    }

    #[test]
    fn add_one_month_clamps_to_leap_day() {
        let r = timestamp_add_interval(ts_of(2024, 1, 31), &Interval::new(1, 0, 0)).unwrap();
        assert_eq!(r, ts_of(2024, 2, 29));
    }

    #[test]
    fn add_one_month_clamps_to_non_leap_day() {
        let r = timestamp_add_interval(ts_of(2023, 1, 31), &Interval::new(1, 0, 0)).unwrap();
        assert_eq!(r, ts_of(2023, 2, 28));
    }

    #[test]
    fn add_days_then_micros() {
        let base = ts_of(2024, 3, 1);
        let r = timestamp_add_interval(base, &Interval::new(0, 2, USECS_PER_SEC)).unwrap();
        assert_eq!(r, ts_of(2024, 3, 3) + USECS_PER_SEC);
    }

    #[test]
    fn add_calendar_days_with_wide_displacement() {
        let days = END_TIMESTAMP.div_euclid(USECS_PER_DAY) - MIN_TIMESTAMP.div_euclid(USECS_PER_DAY) - 1;
        let span = Interval::new(0, i32::try_from(days).expect("Julian day difference fits i32"), 0);
        let expected = END_TIMESTAMP - USECS_PER_DAY;
        assert_eq!(timestamp_add_interval(MIN_TIMESTAMP, &span).expect("valid timestamp"), expected);
        assert_eq!(tz_add_interval(&TimeZoneSetting::Utc, MIN_TIMESTAMP, &span).expect("valid timestamptz"), expected);
    }

    #[test]
    fn add_interval_to_infinities() {
        assert_eq!(timestamp_add_interval(TIMESTAMP_INFINITY, &Interval::new(1, 0, 0)).unwrap(), TIMESTAMP_INFINITY);
        assert_eq!(timestamp_add_interval(0, &Interval::INFINITY).unwrap(), TIMESTAMP_INFINITY);
        assert!(timestamp_add_interval(TIMESTAMP_INFINITY, &Interval::NEG_INFINITY).is_err());
    }

    #[test]
    fn subtract_timestamps_gives_days() {
        let d = timestamp_diff(ts_of(2024, 1, 1), ts_of(2023, 1, 1)).unwrap();
        assert_eq!(d, Interval::new(0, 365, 0));
    }

    #[test]
    fn subtract_infinite_timestamps() {
        assert_eq!(timestamp_diff(TIMESTAMP_INFINITY, 0).unwrap(), Interval::INFINITY);
        assert_eq!(timestamp_diff(0, TIMESTAMP_INFINITY).unwrap(), Interval::NEG_INFINITY);
        let e = timestamp_diff(TIMESTAMP_INFINITY, TIMESTAMP_INFINITY).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DATETIME_VALUE_OUT_OF_RANGE);
        assert_eq!(e.message, "interval out of range");
    }

    #[test]
    fn binary_roundtrip() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        let d = Datum::Timestamp(ts_of(2024, 2, 29) + 13 * 3600 * USECS_PER_SEC + 500_000);
        let bytes = send(&ctx, TypeId::TIMESTAMP, &d).unwrap();
        assert_eq!(recv(&ctx, TypeId::TIMESTAMP, &bytes).unwrap(), d);
        let inf = Datum::TimestampTz(TIMESTAMP_NEG_INFINITY);
        let bytes = send(&ctx, TypeId::TIMESTAMPTZ, &inf).unwrap();
        assert_eq!(recv(&ctx, TypeId::TIMESTAMPTZ, &bytes).unwrap(), inf);
        assert!(recv(&ctx, TypeId::TIMESTAMP, &[0u8; 4]).is_err());
    }

    #[test]
    fn output_specials() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        assert_eq!(output(&ctx, TypeId::TIMESTAMP, &Datum::Timestamp(TIMESTAMP_INFINITY)).unwrap(), "infinity");
        assert_eq!(output(&ctx, TypeId::TIMESTAMPTZ, &Datum::TimestampTz(TIMESTAMP_NEG_INFINITY)).unwrap(), "-infinity");
    }

    #[test]
    fn input_out_of_range_names_the_input() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        let e = input(&ctx, TypeId::TIMESTAMP, "294277-01-01").unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DATETIME_VALUE_OUT_OF_RANGE);
        assert_eq!(e.message, "timestamp out of range: \"294277-01-01\"");
    }

    #[test]
    fn malformed_timestamp_uses_postgres_input_diagnostic_name() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        let err = input(&ctx, TypeId::TIMESTAMP, "not-a-timestamp").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_DATETIME_FORMAT);
        assert!(err.message.contains("type timestamp"), "{}", err.message);
        assert!(!err.message.contains("timestamp without time zone"), "{}", err.message);
    }

    #[test]
    fn input_typmod_rounds_fraction() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        let d = input(&ctx, TypeId::new(oids::TIMESTAMP, 2), "2020-01-01 00:00:00.125").unwrap();
        assert_eq!(output(&ctx, TypeId::new(oids::TIMESTAMP, 2), &d).unwrap(), "2020-01-01 00:00:00.13");
    }

    #[test]
    fn input_rounds_nanoseconds_to_micros() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        let d = input(&ctx, TypeId::TIMESTAMP, "2020-01-01 00:00:00.123456789").unwrap();
        assert_eq!(output(&ctx, TypeId::TIMESTAMP, &d).unwrap(), "2020-01-01 00:00:00.123457");
    }

    #[test]
    fn timestamptz_input_normalizes_to_utc_session_output() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(crate::registry::builtin_env(), &cfg);
        let d = input(&ctx, TypeId::TIMESTAMPTZ, "2024-02-29 13:01:02.5+05:30").unwrap();
        assert_eq!(output(&ctx, TypeId::TIMESTAMPTZ, &d).unwrap(), "2024-02-29 07:31:02.5+00");
    }
}
