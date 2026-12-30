//! `timestamp` / `timestamptz` I/O and operators (TYPE-06, TYPE-14). Lease TYP-28.
//!
//! PG18 reference: `src/backend/utils/adt/timestamp.c` (`timestamp_in`, `timestamptz_in`,
//! `timestamp_out`, `AdjustTimestampForTypmod`, `timestamp_pl_interval`, `timestamp_mi`,
//! `timestamptz_pl_interval_internal`, comparison & cast functions).
//!
//! I/O:
//! - Input via `decode::parse_date_time(s, ctx, "timestamp without time zone" | "timestamp with time zone")`.
//!   timestamp ignores any zone in the input. timestamptz uses the input zone, else the session zone
//!   (`tz::offset_at_local`). Specials: `epoch`, `infinity`, `-infinity`, `now`, `today`, ...
//!   Range: outside `MIN_TIMESTAMP ..< END_TIMESTAMP` → 22008 `timestamp out of range: "294277-01-01"`.
//!   Typmod precision p (0..=6) rounds half away from zero (`.125` at p=2 → `.13`, oracle). Precision > 6
//!   is clamped by the typmod layer with a WARNING (not here).
//!   Fractional input beyond µs rounds: `'2020-01-01 00:00:00.123456789'` → `...00.123457`.
//! - Output via `encode::encode_date_time` with `ctx.config.date_style`; timestamptz is converted to the
//!   session zone (`tz::offset_at_utc`) and prints its offset (`2024-02-29 07:31:02.5+00`).
//! - Binary: i64 BE µs since 2000-01-01 (UTC for timestamptz); recv range-checks (22008).
//!
//! Owned procs (ImplModule::Timestamp): comparisons `timestamp_{eq,ne,lt,le,gt,ge,cmp}` (shared by
//! timestamptz: same prosrc), cross-type with date and timestamp/timestamptz (`timestamp_eq_timestamptz`,
//! `timestamptz_lt_date`, ...: convert timestamp↔timestamptz in the session zone), `timestamp_larger/smaller`,
//! `timestamp_hash(_extended)`, `timestamptz_hash(_extended)`, `timestamp_finite`, `timestamp_mi`
//! (→ interval, days not months: `timestamp '2024-01-01' - timestamp '2023-01-01'` = `365 days`; infinite
//! operand → 22008 `cannot subtract infinite timestamps`), `timestamp_pl_interval`, `timestamp_mi_interval`,
//! `timestamptz_pl_interval`, `timestamptz_mi_interval` (add months clamping day-of-month: Jan 31 + 1 mon =
//! Feb 29 (leap); then days (in the session zone for tz), then µs), casts `timestamp_timestamptz`,
//! `timestamptz_timestamp`, `timestamp_date`, `timestamptz_date`, `timestamp_time`, `timestamptz_time`,
//! `timestamptz_timetz`; SQL-language `timestamptz(date, time)` (oid 1176), `timedate_pl` (1296),
//! `timetzdate_pl` (1298), `interval_pl_date` (2546), `interval_pl_timestamp` (2548),
//! `interval_pl_timestamptz` (2549); `in_range_timestamp(tz)_interval`.
use crate::catalog_data::BuiltinProc;
use crate::compare;
use crate::context::{FuncCtx, IoCtx, TimeZoneSetting};
use crate::datetime::calendar::{date2j, days_in_month, j2date, timestamp2tm, tm2timestamp};
use crate::datetime::{encode, interval};
use crate::datetime::tz;
use crate::datetime::{
    DateTimeKind, END_TIMESTAMP, MAX_TIMESTAMP_PRECISION, MIN_TIMESTAMP, POSTGRES_EPOCH_JDATE,
    TIMESTAMP_END_JULIAN, UNIX_EPOCH_JDATE, USECS_PER_DAY, USECS_PER_SEC,
};
use crate::datum::{
    type_mismatch, Datum, Interval, TypeId, DATE_INFINITY, DATE_NEG_INFINITY, TIMESTAMP_INFINITY,
    TIMESTAMP_NEG_INFINITY,
};
use crate::func::{FuncImpl, ScalarFn};
use crate::oids;
use pgarbor_common::{PgError, Result, SqlState};

/// `1970-01-01 00:00:00` on the 2000-epoch µs axis (`SetEpochTimestamp`).
const EPOCH_TS: i64 = (UNIX_EPOCH_JDATE as i64 - POSTGRES_EPOCH_JDATE as i64) * USECS_PER_DAY;
/// Dates at or beyond this many days after 2000-01-01 do not fit a timestamp (PG `date2timestamp`).
const DATE_OVERFLOW_DAYS: i32 = TIMESTAMP_END_JULIAN - POSTGRES_EPOCH_JDATE;

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

#[inline]
fn is_finite_ts(ts: i64) -> bool {
    ts != TIMESTAMP_INFINITY && ts != TIMESTAMP_NEG_INFINITY
}

#[inline]
fn is_valid_ts(ts: i64) -> bool {
    (MIN_TIMESTAMP..END_TIMESTAMP).contains(&ts)
}

fn out_of_range_ts() -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "timestamp out of range")
}

fn out_of_range_ts_input(s: &str) -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, format!("timestamp out of range: \"{s}\""))
}

fn date_out_of_range_for_ts() -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "date out of range for timestamp")
}

fn interval_out_of_range() -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "interval out of range")
}

/// Error for a finite timestamp outside the valid range.
fn ensure_valid(ts: i64) -> Result<i64> {
    if is_valid_ts(ts) { Ok(ts) } else { Err(out_of_range_ts()) }
}

/// Re-raise a 22008 from a calendar routine with the input string, as PG's input routines do.
fn remap_range(e: PgError, s: &str) -> PgError {
    if e.sqlstate == SqlState::DATETIME_VALUE_OUT_OF_RANGE { out_of_range_ts_input(s) } else { e }
}

fn cmp_i64(a: i64, b: i64) -> i32 {
    a.cmp(&b) as i32
}

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal(format!("missing function argument {i}")))
}

fn ts_arg(d: &Datum) -> Result<i64> {
    match d {
        Datum::Timestamp(v) | Datum::TimestampTz(v) => Ok(*v),
        other => Err(type_mismatch("timestamp", other)),
    }
}

fn date_arg(d: &Datum) -> Result<i32> {
    match d {
        Datum::Date(v) => Ok(*v),
        other => Err(type_mismatch("date", other)),
    }
}

fn time_arg(d: &Datum) -> Result<i64> {
    match d {
        Datum::Time(v) => Ok(*v),
        other => Err(type_mismatch("time", other)),
    }
}

fn timetz_arg(d: &Datum) -> Result<(i64, i32)> {
    match d {
        Datum::TimeTz(t, z) => Ok((*t, *z)),
        other => Err(type_mismatch("timetz", other)),
    }
}

fn iv_arg(d: &Datum) -> Result<Interval> {
    match d {
        Datum::Interval(iv) => Ok(*iv),
        other => Err(type_mismatch("interval", other)),
    }
}

fn bool_arg(d: &Datum) -> Result<bool> {
    match d {
        Datum::Bool(b) => Ok(*b),
        other => Err(type_mismatch("boolean", other)),
    }
}

fn int8_arg(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("bigint", other)),
    }
}

fn tz_flag(ty: TypeId) -> Result<bool> {
    match ty.oid {
        oids::TIMESTAMP => Ok(false),
        oids::TIMESTAMPTZ => Ok(true),
        other => Err(PgError::internal(format!("timestamp routine called for type oid {other}"))),
    }
}

fn make_datum(with_tz: bool, v: i64) -> Datum {
    if with_tz { Datum::TimestampTz(v) } else { Datum::Timestamp(v) }
}

/// Session-zone offset (seconds EAST) at a UTC instant, as i64 microsecond math helper.
fn east_at_utc(setting: &TimeZoneSetting, utc: i64) -> Result<i64> {
    Ok(i64::from(tz::offset_at_utc(setting, utc)?))
}

/// UTC → session-local wall clock. Infinities pass through.
fn utc_to_local(setting: &TimeZoneSetting, utc: i64) -> Result<i64> {
    if !is_finite_ts(utc) {
        return Ok(utc);
    }
    let east = east_at_utc(setting, utc)?;
    Ok(utc.saturating_add(east * USECS_PER_SEC))
}

/// Session-local wall clock → UTC with PG's overflow report (`timestamp2timestamptz_opt_overflow`):
/// the returned sign is `+1` / `-1` when the converted value falls above / below the valid range,
/// in which case the value is the matching infinity. Infinities pass through.
fn local_to_utc(setting: &TimeZoneSetting, local: i64) -> Result<(i64, i8)> {
    if !is_finite_ts(local) {
        return Ok((local, 0));
    }
    let east = i64::from(tz::offset_at_local(setting, local)?);
    let utc = local.saturating_sub(east * USECS_PER_SEC);
    if is_valid_ts(utc) {
        Ok((utc, 0))
    } else if utc < MIN_TIMESTAMP {
        Ok((TIMESTAMP_NEG_INFINITY, -1))
    } else {
        Ok((TIMESTAMP_INFINITY, 1))
    }
}

/// Strict local `timestamp` value of a date (PG `date2timestamp`): overflow → 22008.
fn date_to_ts_strict(d: i32) -> Result<i64> {
    if d == DATE_INFINITY {
        return Ok(TIMESTAMP_INFINITY);
    }
    if d == DATE_NEG_INFINITY {
        return Ok(TIMESTAMP_NEG_INFINITY);
    }
    if d >= DATE_OVERFLOW_DAYS {
        return Err(date_out_of_range_for_ts());
    }
    Ok(i64::from(d) * USECS_PER_DAY)
}

/// `date2timestamp_opt_overflow`: value plus overflow sign (+1 above the range, 0 otherwise).
fn date_to_ts_opt(d: i32) -> (i64, i8) {
    if d == DATE_INFINITY {
        (TIMESTAMP_INFINITY, 0)
    } else if d == DATE_NEG_INFINITY {
        (TIMESTAMP_NEG_INFINITY, 0)
    } else if d >= DATE_OVERFLOW_DAYS {
        (TIMESTAMP_INFINITY, 1)
    } else {
        (i64::from(d) * USECS_PER_DAY, 0)
    }
}

/// `date2timestamptz_opt_overflow` for the session zone.
fn date_to_tstz_opt(setting: &TimeZoneSetting, d: i32) -> Result<(i64, i8)> {
    let (local, ov) = date_to_ts_opt(d);
    if ov != 0 {
        return Ok((local, ov));
    }
    local_to_utc(setting, local)
}

/// PG `date + time` (`datetime_timestamp`): strict date conversion, then add the time of day.
fn date_plus_time(d: i32, t: i64) -> Result<i64> {
    let base = date_to_ts_strict(d)?;
    if !is_finite_ts(base) {
        return Ok(base);
    }
    let sum = base.checked_add(t).ok_or_else(out_of_range_ts)?;
    ensure_valid(sum)
}

/// Strict timestamptz → timestamp-with-zone conversion (`timestamp2timestamptz`).
fn local_to_utc_strict(setting: &TimeZoneSetting, local: i64) -> Result<i64> {
    let (utc, ov) = local_to_utc(setting, local)?;
    if ov != 0 {
        return Err(out_of_range_ts());
    }
    Ok(utc)
}

/// Compare a timestamptz-with-overflow value against a timestamptz (PG `timestamp_cmp_timestamptz_internal`).
fn cmp_tstz_ov(dt1: (i64, i8), dt2: i64) -> i32 {
    let (v, ov) = dt1;
    if ov > 0 {
        // dt1 is larger than any finite timestamp, but less than infinity.
        return if dt2 == TIMESTAMP_INFINITY { -1 } else { 1 };
    }
    if ov < 0 {
        // dt1 is less than any finite timestamp, but more than -infinity.
        return if dt2 == TIMESTAMP_NEG_INFINITY { 1 } else { -1 };
    }
    cmp_i64(v, dt2)
}

fn cmp_ts_tstz(setting: &TimeZoneSetting, ts: i64, tstz: i64) -> Result<i32> {
    let dt1 = local_to_utc(setting, ts)?;
    Ok(cmp_tstz_ov(dt1, tstz))
}

/// PG `date_cmp_timestamp_internal` (date first).
fn cmp_date_ts(d: i32, ts: i64) -> i32 {
    let (dt1, ov) = date_to_ts_opt(d);
    if ov > 0 {
        return if ts == TIMESTAMP_INFINITY { -1 } else { 1 };
    }
    cmp_i64(dt1, ts)
}

fn cmp_date_tstz(setting: &TimeZoneSetting, d: i32, tstz: i64) -> Result<i32> {
    let dt1 = date_to_tstz_opt(setting, d)?;
    Ok(cmp_tstz_ov(dt1, tstz))
}

/// Low/high halves folding used by PG `hashint8` / `hashint8extended`.
fn hash_fold(v: i64) -> u32 {
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    let mix = if v >= 0 { hi } else { !hi };
    lo ^ mix
}

/// Pure timestamp validity for the time-of-day / date extractors.
fn tod_of_local(local: i64) -> i64 {
    local.rem_euclid(USECS_PER_DAY)
}

/// Julian-calendar split of a finite local timestamp into (year, month, day, time-of-day µs).
fn split_local(local: i64) -> Result<(i32, i32, i32, i64)> {
    let days = local.div_euclid(USECS_PER_DAY);
    let tod = local.rem_euclid(USECS_PER_DAY);
    let jd = days + i64::from(POSTGRES_EPOCH_JDATE);
    if jd < 0 || jd > i64::from(i32::MAX) {
        return Err(out_of_range_ts());
    }
    let (y, m, d) = j2date(jd as i32);
    Ok((y, m, d, tod))
}

fn join_local(year: i32, mon: i32, mday: i32, tod: i64) -> Result<i64> {
    let jd = i64::from(date2j(year, mon, mday));
    let days = jd - i64::from(POSTGRES_EPOCH_JDATE);
    days.checked_mul(USECS_PER_DAY)
        .and_then(|v| v.checked_add(tod))
        .ok_or_else(out_of_range_ts)
}

/// Add calendar months to a local timestamp: same day of month, clamped to the target month's length.
fn add_months_local(local: i64, months: i32) -> Result<i64> {
    let (year, mon, mday, tod) = split_local(local)?;
    let total = i64::from(year) * 12 + i64::from(mon - 1) + i64::from(months);
    let new_year = i32::try_from(total.div_euclid(12)).map_err(|_| out_of_range_ts())?;
    let (min_year, _, _) = j2date(0);
    let (max_year, _, _) = j2date(TIMESTAMP_END_JULIAN);
    if !(min_year..=max_year).contains(&new_year) {
        return Err(out_of_range_ts());
    }
    let new_mon = total.rem_euclid(12) as i32 + 1;
    let new_day = mday.min(days_in_month(new_year, new_mon));
    join_local(new_year, new_mon, new_day, tod)
}

fn add_days_local(local: i64, days: i32) -> Result<i64> {
    // The day displacement can exceed i64 microseconds even when the resulting date fits.
    let target = i128::from(local) + i128::from(days) * i128::from(USECS_PER_DAY);
    let target = i64::try_from(target).map_err(|_| out_of_range_ts())?;
    // PostgreSQL adds calendar days on a nonnegative Julian day axis.
    if target < MIN_TIMESTAMP {
        return Err(out_of_range_ts());
    }
    Ok(target)
}

/// `interval_justify_hours` restricted to a time-only span (days = whole 24h periods).
fn justify_hours(micros: i64) -> Result<Interval> {
    let whole = micros / USECS_PER_DAY;
    let mut time = micros - whole * USECS_PER_DAY;
    let mut day = i32::try_from(whole).map_err(|_| interval_out_of_range())?;
    if day > 0 && time < 0 {
        time += USECS_PER_DAY;
        day -= 1;
    } else if day < 0 && time > 0 {
        time -= USECS_PER_DAY;
        day += 1;
    }
    Ok(Interval::new(0, day, time))
}

/// PG `timestamp_mi`: `a - b` as an interval in days and time (never months).
fn timestamp_diff(a: i64, b: i64) -> Result<Interval> {
    if !is_finite_ts(a) || !is_finite_ts(b) {
        if a == TIMESTAMP_NEG_INFINITY {
            if b == TIMESTAMP_NEG_INFINITY {
                return Err(interval_out_of_range());
            }
            return Ok(Interval::NEG_INFINITY);
        }
        if a == TIMESTAMP_INFINITY {
            if b == TIMESTAMP_INFINITY {
                return Err(interval_out_of_range());
            }
            return Ok(Interval::INFINITY);
        }
        // `a` is finite here.
        if b == TIMESTAMP_NEG_INFINITY {
            return Ok(Interval::INFINITY);
        }
        return Ok(Interval::NEG_INFINITY);
    }
    let diff = a.checked_sub(b).ok_or_else(interval_out_of_range)?;
    justify_hours(diff)
}

/// Infinite-interval and infinite-timestamp rules shared by timestamp and timestamptz `+ interval`
/// (PG `timestamp_pl_interval` / `timestamptz_pl_interval_internal`). `None` = compute normally.
fn add_infinite_rules(ts: i64, iv: &Interval) -> Option<Result<i64>> {
    if *iv == Interval::NEG_INFINITY {
        return Some(if ts == TIMESTAMP_INFINITY { Err(out_of_range_ts()) } else { Ok(TIMESTAMP_NEG_INFINITY) });
    }
    if *iv == Interval::INFINITY {
        return Some(if ts == TIMESTAMP_NEG_INFINITY { Err(out_of_range_ts()) } else { Ok(TIMESTAMP_INFINITY) });
    }
    if !is_finite_ts(ts) {
        return Some(Ok(ts));
    }
    None
}

/// Finite timestamp + interval, without zone: months (clamped), then days, then µs.
fn add_interval_local(local: i64, iv: &Interval) -> Result<i64> {
    let mut ts = local;
    if iv.months != 0 {
        ts = ensure_valid(add_months_local(ts, iv.months)?)?;
    }
    if iv.days != 0 {
        ts = ensure_valid(add_days_local(ts, iv.days)?)?;
    }
    let ts = ts.checked_add(iv.micros).ok_or_else(out_of_range_ts)?;
    ensure_valid(ts)
}

/// Finite timestamptz + interval in the session zone (PG `timestamptz_pl_interval_internal`).
fn add_interval_tz(setting: &TimeZoneSetting, utc: i64, iv: &Interval) -> Result<i64> {
    let mut t = utc;
    if iv.months != 0 {
        let local = utc_to_local(setting, t)?;
        let local2 = add_months_local(local, iv.months)?;
        let east2 = i64::from(tz::offset_at_local(setting, local2)?);
        t = ensure_valid(local2.checked_sub(east2 * USECS_PER_SEC).ok_or_else(out_of_range_ts)?)?;
    }
    if iv.days != 0 {
        let local = utc_to_local(setting, t)?;
        let local2 = add_days_local(local, iv.days)?;
        let east2 = i64::from(tz::offset_at_local(setting, local2)?);
        t = ensure_valid(local2.checked_sub(east2 * USECS_PER_SEC).ok_or_else(out_of_range_ts)?)?;
    }
    let t = t.checked_add(iv.micros).ok_or_else(out_of_range_ts)?;
    ensure_valid(t)
}

pub(crate) fn tz_add_interval(setting: &TimeZoneSetting, ts: i64, iv: &Interval) -> Result<i64> {
    if let Some(r) = add_infinite_rules(ts, iv) {
        return r;
    }
    add_interval_tz(setting, ts, iv)
}

/// Shared body of `in_range_timestamp(tz)_interval` (PG `in_range_timestamp_interval`).
fn in_range_impl(
    setting: &TimeZoneSetting,
    val: i64,
    base: i64,
    offset: &Interval,
    sub: bool,
    less: bool,
    with_tz: bool,
) -> Result<bool> {
    if offset.cmp_span() < 0 {
        return Err(PgError::new(
            SqlState(*b"22013"),
            "invalid preceding or following size in window function",
        ));
    }
    let base_is_open = if sub { base == TIMESTAMP_INFINITY } else { base == TIMESTAMP_NEG_INFINITY };
    if *offset == Interval::INFINITY && base_is_open {
        return Ok(true);
    }
    let sum = match (with_tz, sub) {
        (false, false) => timestamp_add_interval(base, offset)?,
        (false, true) => timestamp_add_interval(base, &interval::neg(offset)?)?,
        (true, false) => tz_add_interval(setting, base, offset)?,
        (true, true) => tz_add_interval(setting, base, &interval::neg(offset)?)?,
    };
    Ok(if less { val <= sum } else { val >= sum })
}

/// Output for a value that PG prints as a special keyword, if any.
fn special_text(v: i64) -> Option<&'static str> {
    if v == TIMESTAMP_INFINITY {
        Some("infinity")
    } else if v == TIMESTAMP_NEG_INFINITY {
        Some("-infinity")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Public contract functions
// ---------------------------------------------------------------------------------------------

/// Round a timestamp to `precision` fractional digits (no-op when precision < 0 or >= 6, or infinite).
// CONTRACT
pub fn adjust_timestamp_precision(ts: i64, precision: i32) -> Result<i64> {
    const SCALES: [i64; 7] = [1_000_000, 100_000, 10_000, 1_000, 100, 10, 1];
    const OFFSETS: [i64; 7] = [500_000, 50_000, 5_000, 500, 50, 5, 0];
    if !is_finite_ts(ts) || precision == -1 || precision == MAX_TIMESTAMP_PRECISION {
        return Ok(ts);
    }
    // Only a direct call of the length coercion function can pass anything else.
    if !(0..MAX_TIMESTAMP_PRECISION).contains(&precision) {
        let message = format!("timestamp({precision}) precision must be between 0 and {MAX_TIMESTAMP_PRECISION}");
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message));
    }
    let p = precision as usize;
    let scale = SCALES[p];
    let off = OFFSETS[p];
    // Half away from zero, as PG's AdjustTimestampForTypmod.
    let rounded = if ts >= 0 {
        ((ts + off) / scale) * scale
    } else {
        -((((-ts) + off) / scale) * scale)
    };
    ensure_valid(rounded)
}

/// `ts + iv` for timestamp WITHOUT time zone (PG `timestamp_pl_interval`).
// CONTRACT
pub fn timestamp_add_interval(ts: i64, iv: &Interval) -> Result<i64> {
    if let Some(r) = add_infinite_rules(ts, iv) {
        return r;
    }
    add_interval_local(ts, iv)
}

/// `timestamp_in` / `timestamptz_in` by `ty.oid`.
// CONTRACT
pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    let with_tz = tz_flag(ty)?;
    // PostgreSQL's input parser uses the diagnostic name `timestamp` for the
    // without-time-zone type, while retaining the qualified timestamptz name.
    let type_name = if with_tz { "timestamp with time zone" } else { "timestamp" };
    let dec = crate::datetime::decode::parse_date_time(s, ctx, type_name)?;
    let value = match dec.kind {
        DateTimeKind::Date => {
            let v = if with_tz {
                match dec.tz {
                    // tm2timestamp with an explicit zone yields the UTC instant.
                    Some(west) => tm2timestamp(&dec.tm, Some(west)).map_err(|e| remap_range(e, s))?,
                    None => {
                        let local = tm2timestamp(&dec.tm, None).map_err(|e| remap_range(e, s))?;
                        let (utc, ov) = local_to_utc(&ctx.config.time_zone, local)?;
                        if ov != 0 {
                            return Err(out_of_range_ts_input(s));
                        }
                        utc
                    }
                }
            } else {
                tm2timestamp(&dec.tm, None).map_err(|e| remap_range(e, s))?
            };
            ensure_valid(v).map_err(|_| out_of_range_ts_input(s))?
        }
        DateTimeKind::Epoch => EPOCH_TS,
        DateTimeKind::Late => TIMESTAMP_INFINITY,
        DateTimeKind::Early => TIMESTAMP_NEG_INFINITY,
        DateTimeKind::Now => {
            let now = ctx.now.ok_or_else(|| {
                PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot use \"{s}\" without a transaction timestamp"),
                )
            })?;
            if with_tz { now } else { utc_to_local(&ctx.config.time_zone, now)? }
        }
    };
    let v = adjust_timestamp_precision(value, ty.typmod).map_err(|_| out_of_range_ts_input(s))?;
    Ok(make_datum(with_tz, v))
}

/// `timestamp_out` / `timestamptz_out`.
// CONTRACT
pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String> {
    let (with_tz, v) = match (ty.oid, d) {
        (oids::TIMESTAMP, Datum::Timestamp(v)) => (false, *v),
        (oids::TIMESTAMPTZ, Datum::TimestampTz(v)) => (true, *v),
        _ => {
            let expected = if ty.oid == oids::TIMESTAMPTZ { "timestamptz" } else { "timestamp" };
            return Err(type_mismatch(expected, d));
        }
    };
    if let Some(s) = special_text(v) {
        return Ok(s.to_string());
    }
    let style = ctx.config.date_style;
    let order = ctx.config.date_order;
    if !with_tz {
        let tm = timestamp2tm(v, None)?;
        return encode::encode_date_time(&tm, None, None, style, order);
    }
    let setting = &ctx.config.time_zone;
    let east = tz::offset_at_utc(setting, v)?;
    let tm = timestamp2tm(v, Some(-east))?;
    let abbrev = tz::abbrev_at_utc(setting, v)?;
    encode::encode_date_time(&tm, Some(-east), Some(abbrev.as_str()), style, order)
}

/// `timestamp_recv` / `timestamptz_recv`.
// CONTRACT
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let _ = ctx;
    let with_tz = tz_flag(ty)?;
    let bytes = crate::io::fixed::<8>(buf)?;
    let v = i64::from_be_bytes(bytes);
    if is_finite_ts(v) && !is_valid_ts(v) {
        return Err(out_of_range_ts());
    }
    let v = adjust_timestamp_precision(v, ty.typmod)?;
    Ok(make_datum(with_tz, v))
}

/// `timestamp_send` / `timestamptz_send`.
// CONTRACT
pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    let _ = ctx;
    let expected = if ty.oid == oids::TIMESTAMPTZ { "timestamptz" } else { "timestamp" };
    match d {
        Datum::Timestamp(v) | Datum::TimestampTz(v) => Ok(v.to_be_bytes().to_vec()),
        other => Err(type_mismatch(expected, other)),
    }
}

#[path = "timestamp_funcs.rs"]
mod timestamp_funcs;
pub(crate) use timestamp_funcs::{lookup, unsupported};
