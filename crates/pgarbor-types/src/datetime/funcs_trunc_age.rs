//! `date_trunc`, `date_bin`, and `age` implementations for `datetime::funcs`.
use super::{
    decode_delta, dt2local, interval_arg, interval_out_of_range, is_inf_ts, not_recognized,
    not_supported, resolve_zone_name, text_arg, ts_arg, ts_out_of_range, valid_ts, Unit,
    ZoneRef, T_INTERVAL, T_TS, T_TSTZ,
};
use crate::context::FuncCtx;
use crate::datetime::calendar::{
    date2isoweek, days_in_month, interval2itm, isoweek2j, itm2interval, j2date, timestamp2tm,
    tm2timestamp,
};
use crate::datetime::tz;
use crate::datetime::{Itm, Tm, USECS_PER_DAY, USECS_PER_SEC};
use crate::datum::{Datum, Interval, TIMESTAMP_INFINITY, TIMESTAMP_NEG_INFINITY};
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// date_trunc
// ---------------------------------------------------------------------------------------------

/// Truncation level (coarse to fine): millennium 0 ... second 9. `None` for other units.
fn trunc_level(u: Unit) -> Option<u8> {
    Some(match u {
        Unit::Millennium => 0,
        Unit::Century => 1,
        Unit::Decade => 2,
        Unit::Year => 3,
        Unit::Quarter => 4,
        Unit::Month => 5,
        Unit::Day => 6,
        Unit::Hour => 7,
        Unit::Minute => 8,
        Unit::Second => 9,
        _ => return None,
    })
}

/// Units for which an infinite timestamp is returned unchanged.
fn trunc_passes_infinity(u: Unit) -> bool {
    u == Unit::Week || u == Unit::Millisec || u == Unit::Microsec || trunc_level(u).is_some()
}

/// Truncate the broken-down timestamp in place. Returns `redotz` (the zone offset must be re-derived
/// from the truncated local time). Unsupported units raise 0A000 naming `ty`.
fn trunc_tm(unit: Unit, tm: &mut Tm, low: &str, ty: &str) -> Result<bool> {
    if unit == Unit::Week {
        let woy = date2isoweek(tm.year, tm.mon, tm.mday)?;
        // Week 52/53 in January belongs to the previous year; week 1 in December to the next.
        if woy >= 52 && tm.mon == 1 {
            tm.year -= 1;
        }
        if woy <= 1 && tm.mon == 12 {
            tm.year += 1;
        }
        let (y, m, d) = j2date(isoweek2j(tm.year, woy)?);
        tm.year = y;
        tm.mon = m;
        tm.mday = d;
        tm.hour = 0;
        tm.min = 0;
        tm.sec = 0;
        tm.fsec = 0;
        return Ok(true);
    }
    if unit == Unit::Millisec {
        tm.fsec = (tm.fsec / 1000) * 1000;
        return Ok(false);
    }
    if unit == Unit::Microsec {
        return Ok(false);
    }
    let level = match trunc_level(unit) {
        Some(l) => l,
        None => return Err(not_supported(low, ty)),
    };
    let y = i64::from(tm.year);
    if level == 0 {
        tm.year = if y > 0 { (((y + 999) / 1000) * 1000 - 999) as i32 } else { (-((999 - (y - 1)) / 1000) * 1000 + 1) as i32 };
    }
    let y = i64::from(tm.year);
    if level <= 1 {
        tm.year = if y > 0 { (((y + 99) / 100) * 100 - 99) as i32 } else { (-((99 - (y - 1)) / 100) * 100 + 1) as i32 };
    }
    let y = i64::from(tm.year);
    if level == 2 {
        tm.year = if y > 0 { ((y / 10) * 10) as i32 } else { (-((8 - (y - 1)) / 10) * 10) as i32 };
    }
    if level <= 3 {
        tm.mon = 1;
    }
    if level <= 4 {
        tm.mon = 3 * ((tm.mon - 1) / 3) + 1;
    }
    if level <= 5 {
        tm.mday = 1;
    }
    let mut redotz = false;
    if level <= 6 {
        tm.hour = 0;
        redotz = true;
    }
    if level <= 7 {
        tm.min = 0;
    }
    if level <= 8 {
        tm.sec = 0;
    }
    tm.fsec = 0;
    Ok(redotz)
}

pub(super) fn timestamp_trunc(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let low = text_arg(args, 0)?.to_ascii_lowercase();
    let ts = ts_arg(args, 1)?;
    let unit = match decode_delta(&low) {
        Some(u) => u,
        None => return Err(not_recognized(&low, T_TS)),
    };
    if is_inf_ts(ts) {
        return if trunc_passes_infinity(unit) {
            Ok(Datum::Timestamp(ts))
        } else {
            Err(not_supported(&low, T_TS))
        };
    }
    let mut tm = timestamp2tm(ts, None)?;
    trunc_tm(unit, &mut tm, &low, T_TS)?;
    Ok(Datum::Timestamp(tm2timestamp(&tm, None)?))
}

fn tstz_trunc(units: &str, ts: i64, zone: ZoneRef) -> Result<i64> {
    let low = units.to_ascii_lowercase();
    let unit = match decode_delta(&low) {
        Some(u) => u,
        None => return Err(not_recognized(&low, T_TSTZ)),
    };
    if is_inf_ts(ts) {
        return if trunc_passes_infinity(unit) { Ok(ts) } else { Err(not_supported(&low, T_TSTZ)) };
    }
    let east = zone.east_at_utc(ts)?;
    let mut west = -east;
    let mut tm = timestamp2tm(ts, Some(west))?;
    let redotz = trunc_tm(unit, &mut tm, &low, T_TSTZ)?;
    if redotz {
        let local = tm2timestamp(&tm, None)?;
        west = -zone.east_at_local(local)?;
    }
    tm2timestamp(&tm, Some(west))
}

pub(super) fn timestamptz_trunc(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let r = tstz_trunc(text_arg(args, 0)?, ts_arg(args, 1)?, ZoneRef::Session(&ctx.io.time_zone))?;
    Ok(Datum::TimestampTz(r))
}

pub(super) fn timestamptz_trunc_zone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let zone = resolve_zone_name(text_arg(args, 2)?, ctx)?;
    let r = tstz_trunc(text_arg(args, 0)?, ts_arg(args, 1)?, zone.as_ref())?;
    Ok(Datum::TimestampTz(r))
}

pub(super) fn interval_trunc(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let low = text_arg(args, 0)?.to_ascii_lowercase();
    let iv = interval_arg(args, 1)?;
    let unit = match decode_delta(&low) {
        Some(u) => u,
        None => return Err(not_recognized(&low, T_INTERVAL)),
    };
    let unsupported = |low: &str, unit: Unit| {
        let e = not_supported(low, T_INTERVAL);
        if unit == Unit::Week {
            e.with_detail("Months usually have fractional weeks.")
        } else {
            e
        }
    };
    if iv.is_infinite() {
        let ok = unit != Unit::Week && (unit == Unit::Millisec || unit == Unit::Microsec || trunc_level(unit).is_some());
        return if ok { Ok(Datum::Interval(iv)) } else { Err(unsupported(&low, unit)) };
    }
    let mut tm = interval2itm(&iv)?;
    match unit {
        Unit::Millisec => tm.usec = (tm.usec / 1000) * 1000,
        Unit::Microsec => {}
        _ => {
            let level = match trunc_level(unit) {
                Some(l) => l,
                None => return Err(unsupported(&low, unit)),
            };
            if level == 0 {
                tm.year = (tm.year / 1000) * 1000;
            }
            if level <= 1 {
                tm.year = (tm.year / 100) * 100;
            }
            if level <= 2 {
                tm.year = (tm.year / 10) * 10;
            }
            if level <= 3 {
                tm.mon = 0;
            }
            if level <= 4 {
                tm.mon = 3 * (tm.mon / 3);
            }
            if level <= 5 {
                tm.mday = 0;
            }
            if level <= 6 {
                tm.hour = 0;
            }
            if level <= 7 {
                tm.min = 0;
            }
            if level <= 8 {
                tm.sec = 0;
            }
            tm.usec = 0;
        }
    }
    Ok(Datum::Interval(itm2interval(&tm)?))
}

// ---------------------------------------------------------------------------------------------
// date_bin
// ---------------------------------------------------------------------------------------------

fn bin_impl(stride: &Interval, ts: i64, origin: i64) -> Result<i64> {
    if is_inf_ts(ts) {
        return Ok(ts);
    }
    if is_inf_ts(origin) {
        return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "origin out of range"));
    }
    if stride.is_infinite() {
        return Err(PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            "timestamps cannot be binned into infinite intervals",
        ));
    }
    if stride.months != 0 {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "timestamps cannot be binned into intervals containing months or years",
        ));
    }
    let stride_usecs = i64::from(stride.days)
        .checked_mul(USECS_PER_DAY)
        .and_then(|d| d.checked_add(stride.micros))
        .ok_or_else(interval_out_of_range)?;
    if stride_usecs <= 0 {
        return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "stride must be greater than zero"));
    }
    let tm_diff = ts.checked_sub(origin).ok_or_else(interval_out_of_range)?;
    let tm_modulo = tm_diff % stride_usecs;
    let tm_delta = tm_diff - tm_modulo;
    let mut result = origin + tm_delta;
    if tm_modulo < 0 {
        result = result.checked_sub(stride_usecs).ok_or_else(ts_out_of_range)?;
        valid_ts(result)?;
    }
    Ok(result)
}

pub(super) fn timestamp_bin(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Timestamp(bin_impl(&interval_arg(args, 0)?, ts_arg(args, 1)?, ts_arg(args, 2)?)?))
}

pub(super) fn timestamptz_bin(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::TimestampTz(bin_impl(&interval_arg(args, 0)?, ts_arg(args, 1)?, ts_arg(args, 2)?)?))
}

// ---------------------------------------------------------------------------------------------
// age
// ---------------------------------------------------------------------------------------------

/// `timestamp_age` / `timestamptz_age` core: `w1`/`w2` are the zone offsets (seconds WEST) used to
/// break the two instants into fields (None = no zone).
fn age_core(dt1: i64, dt2: i64, w1: Option<i32>, w2: Option<i32>) -> Result<Interval> {
    if dt1 == TIMESTAMP_NEG_INFINITY {
        return if dt2 == TIMESTAMP_NEG_INFINITY { Err(interval_out_of_range()) } else { Ok(Interval::NEG_INFINITY) };
    }
    if dt1 == TIMESTAMP_INFINITY {
        return if dt2 == TIMESTAMP_INFINITY { Err(interval_out_of_range()) } else { Ok(Interval::INFINITY) };
    }
    if dt2 == TIMESTAMP_NEG_INFINITY {
        return Ok(Interval::INFINITY);
    }
    if dt2 == TIMESTAMP_INFINITY {
        return Ok(Interval::NEG_INFINITY);
    }
    let tm1 = timestamp2tm(dt1, w1)?;
    let tm2 = timestamp2tm(dt2, w2)?;
    let neg = dt1 < dt2;
    let mut usec = tm1.fsec - tm2.fsec;
    let mut sec = tm1.sec - tm2.sec;
    let mut min = tm1.min - tm2.min;
    let mut hour = tm1.hour - tm2.hour;
    let mut mday = tm1.mday - tm2.mday;
    let mut mon = tm1.mon - tm2.mon;
    let mut year = tm1.year - tm2.year;
    if neg {
        usec = -usec;
        sec = -sec;
        min = -min;
        hour = -hour;
        mday = -mday;
        mon = -mon;
        year = -year;
    }
    while usec < 0 {
        usec += 1_000_000;
        sec -= 1;
    }
    while sec < 0 {
        sec += 60;
        min -= 1;
    }
    while min < 0 {
        min += 60;
        hour -= 1;
    }
    while hour < 0 {
        hour += 24;
        mday -= 1;
    }
    while mday < 0 {
        if neg {
            mday += days_in_month(tm1.year, tm1.mon);
        } else {
            mday += days_in_month(tm2.year, tm2.mon);
        }
        mon -= 1;
    }
    while mon < 0 {
        mon += 12;
        year -= 1;
    }
    if neg {
        usec = -usec;
        sec = -sec;
        min = -min;
        hour = -hour;
        mday = -mday;
        mon = -mon;
        year = -year;
    }
    itm2interval(&Itm { year, mon, mday, hour: i64::from(hour), min, sec, usec })
}

pub(super) fn timestamp_age(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Interval(age_core(ts_arg(args, 0)?, ts_arg(args, 1)?, None, None)?))
}

/// Zone offset (seconds WEST) of a finite instant in the session zone; None for infinities.
fn session_west(ctx: &FuncCtx, ts: i64) -> Result<Option<i32>> {
    if is_inf_ts(ts) {
        return Ok(None);
    }
    Ok(Some(-tz::offset_at_utc(&ctx.io.time_zone, ts)?))
}

pub(super) fn timestamptz_age(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let dt1 = ts_arg(args, 0)?;
    let dt2 = ts_arg(args, 1)?;
    let w1 = session_west(ctx, dt1)?;
    let w2 = session_west(ctx, dt2)?;
    Ok(Datum::Interval(age_core(dt1, dt2, w1, w2)?))
}

/// Midnight of `current_date` (transaction start, session zone) as a local timestamp.
fn current_date_midnight(ctx: &FuncCtx) -> Result<i64> {
    let now = ctx.session.transaction_timestamp();
    let east = tz::offset_at_utc(&ctx.io.time_zone, now)?;
    let local = now.checked_add(i64::from(east) * USECS_PER_SEC).ok_or_else(ts_out_of_range)?;
    Ok(local.div_euclid(USECS_PER_DAY) * USECS_PER_DAY)
}

/// SQL-language `age(timestamp)` = `age(current_date::timestamp, $1)`.
pub(super) fn age_timestamp_now(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let today = current_date_midnight(ctx)?;
    Ok(Datum::Interval(age_core(today, ts_arg(args, 0)?, None, None)?))
}

/// SQL-language `age(timestamptz)` = `age(current_date::timestamptz, $1)`.
pub(super) fn age_timestamptz_now(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let midnight = current_date_midnight(ctx)?;
    let east = tz::offset_at_local(&ctx.io.time_zone, midnight)?;
    let dt1 = dt2local(midnight, i64::from(east))?;
    let dt2 = ts_arg(args, 0)?;
    let w1 = session_west(ctx, dt1)?;
    let w2 = session_west(ctx, dt2)?;
    Ok(Datum::Interval(age_core(dt1, dt2, w1, w2)?))
}
