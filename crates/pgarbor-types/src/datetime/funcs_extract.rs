//! `EXTRACT` and `date_part` implementations for `datetime::funcs`.
use super::{
    date_arg, decode_full, inf_result, interval_arg, is_inf_ts, not_recognized, not_supported,
    num_int, num_scaled, out_int, text_arg, time_arg, timetz_arg, ts_arg, Decoded, Unit,
    EPOCH_TS, T_DATE, T_INTERVAL, T_TIME, T_TIMETZ, T_TS, T_TSTZ,
};
use crate::context::FuncCtx;
use crate::datetime::calendar::{
    date2isoweek, date2isoyear, date2j, interval2itm, j2date, j2day, time2tm, timestamp2tm,
};
use crate::datetime::date::date_to_timestamp;
use crate::datetime::tz;
use crate::datetime::{
    Tm, POSTGRES_EPOCH_JDATE, UNIX_EPOCH_JDATE, USECS_PER_DAY, USECS_PER_SEC,
};
use crate::datum::{Datum, Interval, DATE_INFINITY, DATE_NEG_INFINITY, TIMESTAMP_NEG_INFINITY};
use crate::numeric::{arith, Numeric};
use pgarbor_common::Result;

// ---------------------------------------------------------------------------------------------
// Shared EXTRACT pieces
// ---------------------------------------------------------------------------------------------

fn year_display(y: i32) -> i64 {
    let y = i64::from(y);
    if y > 0 {
        y
    } else {
        y - 1
    }
}

fn decade_of(y: i32) -> i64 {
    let y = i64::from(y);
    if y >= 0 {
        y / 10
    } else {
        -((8 - (y - 1)) / 10)
    }
}

fn century_of(y: i32) -> i64 {
    let y = i64::from(y);
    if y > 0 {
        (y + 99) / 100
    } else {
        -((99 - (y - 1)) / 100)
    }
}

fn millennium_of(y: i32) -> i64 {
    let y = i64::from(y);
    if y > 0 {
        (y + 999) / 1000
    } else {
        -((999 - (y - 1)) / 1000)
    }
}

/// Units derived from the calendar date alone. `Ok(None)` = not a date-derived unit.
fn ymd_value(u: Unit, y: i32, m: i32, d: i32) -> Result<Option<i64>> {
    Ok(Some(match u {
        Unit::Day => i64::from(d),
        Unit::Month => i64::from(m),
        Unit::Quarter => i64::from((m - 1) / 3 + 1),
        Unit::Week => i64::from(date2isoweek(y, m, d)?),
        Unit::Year => year_display(y),
        Unit::Decade => decade_of(y),
        Unit::Century => century_of(y),
        Unit::Millennium => millennium_of(y),
        Unit::Isoyear => {
            let v = i64::from(date2isoyear(y, m, d)?);
            if v <= 0 {
                v - 1
            } else {
                v
            }
        }
        Unit::Dow | Unit::Isodow => {
            let v = j2day(date2j(y, m, d));
            if u == Unit::Isodow && v == 0 {
                7
            } else {
                i64::from(v)
            }
        }
        Unit::Doy => i64::from(date2j(y, m, d) - date2j(y, 1, 1) + 1),
        _ => return Ok(None),
    }))
}

/// Time-of-day units (shared by time, timetz, timestamp, timestamptz).
fn hms_unit_value(u: Unit, hour: i64, min: i32, sec: i32, fsec: i32, numeric: bool) -> Option<Datum> {
    let sec_us = i64::from(sec) * USECS_PER_SEC + i64::from(fsec);
    Some(match u {
        Unit::Microsec => out_int(sec_us, numeric),
        Unit::Millisec => {
            if numeric {
                num_scaled(i128::from(sec_us), 3)
            } else {
                Datum::Float8(f64::from(sec) * 1000.0 + f64::from(fsec) / 1000.0)
            }
        }
        Unit::Second => {
            if numeric {
                num_scaled(i128::from(sec_us), 6)
            } else {
                Datum::Float8(f64::from(sec) + f64::from(fsec) / 1_000_000.0)
            }
        }
        Unit::Minute => out_int(i64::from(min), numeric),
        Unit::Hour => out_int(hour, numeric),
        _ => return None,
    })
}

/// Value of unit `u` for a broken-down timestamp (`None` = unit not supported).
fn ts_unit_value(u: Unit, tm: &Tm, numeric: bool) -> Result<Option<Datum>> {
    if let Some(d) = hms_unit_value(u, i64::from(tm.hour), tm.min, tm.sec, tm.fsec, numeric) {
        return Ok(Some(d));
    }
    if u == Unit::Julian {
        let j = date2j(tm.year, tm.mon, tm.mday);
        if numeric {
            let micros = ((i64::from(tm.hour) * 60 + i64::from(tm.min)) * 60 + i64::from(tm.sec)) * USECS_PER_SEC
                + i64::from(tm.fsec);
            let frac = arith::div(&Numeric::from_i64(micros), &Numeric::from_i64(USECS_PER_DAY))?;
            return Ok(Some(Datum::Numeric(arith::add(&Numeric::from_i64(i64::from(j)), &frac)?)));
        }
        let secs = ((i64::from(tm.hour) * 60 + i64::from(tm.min)) * 60 + i64::from(tm.sec)) as f64;
        return Ok(Some(Datum::Float8(
            f64::from(j) + (secs + f64::from(tm.fsec) / 1_000_000.0) / 86400.0,
        )));
    }
    Ok(ymd_value(u, tm.year, tm.mon, tm.mday)?.map(|v| out_int(v, numeric)))
}

/// `epoch` of a timestamp: `(ts - epoch) / 1e6` as numeric(…,6) or float8.
fn ts_epoch(ts: i64, numeric: bool) -> Datum {
    if numeric {
        num_scaled(i128::from(ts) - i128::from(EPOCH_TS), 6)
    } else if let Some(d) = ts.checked_sub(EPOCH_TS) {
        Datum::Float8(d as f64 / 1_000_000.0)
    } else {
        Datum::Float8((ts as f64 - EPOCH_TS as f64) / 1_000_000.0)
    }
}

/// `NonFiniteTimestampTzPart`: 0.0 (→ NULL) or ±Infinity.
fn non_finite_ts_part(dec: Decoded, low: &str, negative: bool, ty: &str) -> Result<f64> {
    let u = match dec {
        Decoded::Unknown => return Err(not_recognized(low, ty)),
        Decoded::ReservOther => return Err(not_supported(low, ty)),
        Decoded::Unit(u) => u,
    };
    match u {
        Unit::Microsec
        | Unit::Millisec
        | Unit::Second
        | Unit::Minute
        | Unit::Hour
        | Unit::Day
        | Unit::Month
        | Unit::Quarter
        | Unit::Week
        | Unit::Dow
        | Unit::Isodow
        | Unit::Doy
        | Unit::Tz
        | Unit::TzMinute
        | Unit::TzHour => Ok(0.0),
        Unit::Year
        | Unit::Decade
        | Unit::Century
        | Unit::Millennium
        | Unit::Julian
        | Unit::Isoyear
        | Unit::Epoch => Ok(if negative { f64::NEG_INFINITY } else { f64::INFINITY }),
    }
}


fn ts_part_impl(units: &str, ts: i64, ctx: &FuncCtx, numeric: bool, is_tz: bool) -> Result<Datum> {
    let ty = if is_tz { T_TSTZ } else { T_TS };
    let low = units.to_ascii_lowercase();
    let dec = decode_full(&low);
    if is_inf_ts(ts) {
        let r = non_finite_ts_part(dec, &low, ts == TIMESTAMP_NEG_INFINITY, ty)?;
        return Ok(inf_result(r, numeric));
    }
    let unit = match dec {
        Decoded::Unit(u) => u,
        Decoded::ReservOther => return Err(not_supported(&low, ty)),
        Decoded::Unknown => return Err(not_recognized(&low, ty)),
    };
    if unit == Unit::Epoch {
        return Ok(ts_epoch(ts, numeric));
    }
    let (west, east) = if is_tz {
        let e = tz::offset_at_utc(&ctx.io.time_zone, ts)?;
        (Some(-e), e)
    } else {
        (None, 0)
    };
    let tm = timestamp2tm(ts, west)?;
    if is_tz {
        match unit {
            Unit::Tz => return Ok(out_int(i64::from(east), numeric)),
            Unit::TzMinute => return Ok(out_int(i64::from((east / 60) % 60), numeric)),
            Unit::TzHour => return Ok(out_int(i64::from(east / 3600), numeric)),
            _ => {}
        }
    }
    match ts_unit_value(unit, &tm, numeric)? {
        Some(d) => Ok(d),
        None => Err(not_supported(&low, ty)),
    }
}

pub(super) fn extract_timestamp(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    ts_part_impl(text_arg(args, 0)?, ts_arg(args, 1)?, ctx, true, false)
}

pub(super) fn extract_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    ts_part_impl(text_arg(args, 0)?, ts_arg(args, 1)?, ctx, true, true)
}

pub(super) fn timestamp_part(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    ts_part_impl(text_arg(args, 0)?, ts_arg(args, 1)?, ctx, false, false)
}

pub(super) fn timestamptz_part(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    ts_part_impl(text_arg(args, 0)?, ts_arg(args, 1)?, ctx, false, true)
}

/// SQL-language `date_part(text, date)` = `date_part($1, $2::timestamp)`.
pub(super) fn date_part_date(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = date_to_timestamp(date_arg(args, 1)?)?;
    ts_part_impl(text_arg(args, 0)?, ts, ctx, false, false)
}

pub(super) fn extract_date(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let low = text_arg(args, 0)?.to_ascii_lowercase();
    let date = date_arg(args, 1)?;
    let dec = decode_full(&low);
    let ty = T_DATE;
    if (date == DATE_INFINITY || date == DATE_NEG_INFINITY) && dec != Decoded::Unknown {
        return match dec {
            Decoded::Unit(
                Unit::Day | Unit::Month | Unit::Quarter | Unit::Week | Unit::Dow | Unit::Isodow | Unit::Doy,
            ) => Ok(Datum::Null),
            Decoded::Unit(
                Unit::Year
                | Unit::Decade
                | Unit::Century
                | Unit::Millennium
                | Unit::Julian
                | Unit::Isoyear
                | Unit::Epoch,
            ) => Ok(Datum::Numeric(if date == DATE_NEG_INFINITY { Numeric::NegInf } else { Numeric::PosInf })),
            _ => Err(not_supported(&low, ty)),
        };
    }
    match dec {
        Decoded::Unit(Unit::Epoch) => {
            let days = i64::from(date) + i64::from(POSTGRES_EPOCH_JDATE) - i64::from(UNIX_EPOCH_JDATE);
            Ok(num_int(days * 86400))
        }
        Decoded::Unit(Unit::Julian) => Ok(num_int(i64::from(date) + i64::from(POSTGRES_EPOCH_JDATE))),
        Decoded::Unit(u) => {
            let (y, m, d) = j2date(date.wrapping_add(POSTGRES_EPOCH_JDATE));
            match ymd_value(u, y, m, d)? {
                Some(v) => Ok(num_int(v)),
                None => Err(not_supported(&low, ty)),
            }
        }
        Decoded::ReservOther => Err(not_supported(&low, ty)),
        Decoded::Unknown => Err(not_recognized(&low, ty)),
    }
}

fn time_part_impl(args: &[Datum], numeric: bool) -> Result<Datum> {
    let low = text_arg(args, 0)?.to_ascii_lowercase();
    let time = time_arg(args, 1)?;
    match decode_full(&low) {
        Decoded::Unit(Unit::Epoch) => Ok(if numeric {
            num_scaled(i128::from(time), 6)
        } else {
            Datum::Float8(time as f64 / 1_000_000.0)
        }),
        Decoded::Unit(u) => {
            let tm = time2tm(time)?;
            match hms_unit_value(u, i64::from(tm.hour), tm.min, tm.sec, tm.fsec, numeric) {
                Some(d) => Ok(d),
                None => Err(not_supported(&low, T_TIME)),
            }
        }
        _ => Err(not_recognized(&low, T_TIME)),
    }
}

pub(super) fn extract_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    time_part_impl(args, true)
}

pub(super) fn time_part(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    time_part_impl(args, false)
}

fn timetz_part_impl(args: &[Datum], numeric: bool) -> Result<Datum> {
    let low = text_arg(args, 0)?.to_ascii_lowercase();
    let (time, zone) = timetz_arg(args, 1)?;
    match decode_full(&low) {
        Decoded::Unit(Unit::Epoch) => Ok(if numeric {
            num_scaled(i128::from(time) + i128::from(zone) * i128::from(USECS_PER_SEC), 6)
        } else {
            Datum::Float8(time as f64 / 1_000_000.0 + f64::from(zone))
        }),
        Decoded::Unit(u) => {
            let tm = time2tm(time)?;
            match u {
                Unit::Tz => Ok(out_int(-i64::from(zone), numeric)),
                Unit::TzMinute => Ok(out_int(i64::from((-zone / 60) % 60), numeric)),
                Unit::TzHour => Ok(out_int(i64::from(-zone / 3600), numeric)),
                _ => match hms_unit_value(u, i64::from(tm.hour), tm.min, tm.sec, tm.fsec, numeric) {
                    Some(d) => Ok(d),
                    None => Err(not_supported(&low, T_TIMETZ)),
                },
            }
        }
        _ => Err(not_recognized(&low, T_TIMETZ)),
    }
}

pub(super) fn extract_timetz(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    timetz_part_impl(args, true)
}

pub(super) fn timetz_part(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    timetz_part_impl(args, false)
}

/// `NonFiniteIntervalPart`.
fn non_finite_interval_part(dec: Decoded, low: &str, negative: bool) -> Result<f64> {
    let u = match dec {
        Decoded::Unknown => return Err(not_recognized(low, T_INTERVAL)),
        Decoded::ReservOther => return Err(not_supported(low, T_INTERVAL)),
        Decoded::Unit(u) => u,
    };
    match u {
        Unit::Microsec | Unit::Millisec | Unit::Second | Unit::Minute | Unit::Week | Unit::Month | Unit::Quarter => {
            Ok(0.0)
        }
        Unit::Hour
        | Unit::Day
        | Unit::Year
        | Unit::Decade
        | Unit::Century
        | Unit::Millennium
        | Unit::Epoch => Ok(if negative { f64::NEG_INFINITY } else { f64::INFINITY }),
        _ => Err(not_supported(low, T_INTERVAL)),
    }
}

fn interval_part_impl(args: &[Datum], numeric: bool) -> Result<Datum> {
    let low = text_arg(args, 0)?.to_ascii_lowercase();
    let iv = interval_arg(args, 1)?;
    let dec = decode_full(&low);
    if iv.is_infinite() {
        let r = non_finite_interval_part(dec, &low, iv == Interval::NEG_INFINITY)?;
        return Ok(inf_result(r, numeric));
    }
    let u = match dec {
        Decoded::Unit(u) => u,
        _ => return Err(not_recognized(&low, T_INTERVAL)),
    };
    if u == Unit::Epoch {
        let months = i64::from(iv.months);
        let days = i64::from(iv.days);
        if numeric {
            let secs = (1461 * (months / 12) + 120 * (months % 12) + 4 * days) * 21600;
            return Ok(num_scaled(i128::from(secs) * i128::from(USECS_PER_SEC) + i128::from(iv.micros), 6));
        }
        let mut r = iv.micros as f64 / 1_000_000.0;
        r += (365.25 * 86400.0) * (months / 12) as f64;
        r += (30.0 * 86400.0) * (months % 12) as f64;
        r += 86400.0 * days as f64;
        return Ok(Datum::Float8(r));
    }
    let tm = interval2itm(&iv)?;
    if let Some(d) = hms_unit_value(u, tm.hour, tm.min, tm.sec, tm.usec, numeric) {
        return Ok(d);
    }
    let v: i64 = match u {
        Unit::Day => i64::from(tm.mday),
        Unit::Week => i64::from(tm.mday / 7),
        Unit::Month => i64::from(tm.mon),
        Unit::Quarter => {
            if iv.months >= 0 {
                i64::from(tm.mon / 3 + 1)
            } else {
                -(((-i64::from(iv.months) % 12) / 3) + 1)
            }
        }
        Unit::Year => i64::from(tm.year),
        Unit::Decade => i64::from(tm.year / 10),
        Unit::Century => i64::from(tm.year / 100),
        Unit::Millennium => i64::from(tm.year / 1000),
        _ => return Err(not_supported(&low, T_INTERVAL)),
    };
    Ok(out_int(v, numeric))
}

pub(super) fn extract_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    interval_part_impl(args, true)
}

pub(super) fn interval_part(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    interval_part_impl(args, false)
}
