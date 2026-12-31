//! `date` I/O and operators (TYPE-06, TYPE-14). Lease TYP-26.
//!
//! PG18 reference: `src/backend/utils/adt/date.c`.
//!
//! I/O: input via `decode::parse_date_time(s, ctx, "date")`; specials `epoch` → 1970-01-01,
//! `infinity`/`-infinity` → `DATE_INFINITY`/`DATE_NEG_INFINITY`, `now`/`today` → current date in the
//! session zone, `tomorrow`/`yesterday`; a time part is accepted and ignored; a zone is ignored.
//! Out of range (outside Julian 0 ..< `DATE_END_JULIAN`) → 22008 `date out of range: "5874898-01-01"`.
//! Output via `encode::encode_date_only` under `ctx.config` (ISO: `2024-02-29`, `0044-03-15 BC`,
//! `infinity`). Binary: i32 big-endian days since 2000-01-01 (recv range-checks: 22008 `date out of range`).
//!
//! Owned procs (ImplModule::Date): `date_eq date_ne date_lt date_le date_gt date_ge date_cmp
//! date_larger date_smaller hashdate(+extended) date_finite (isfinite)`, cross-type comparisons with
//! timestamp/timestamptz `date_{eq,ne,lt,le,gt,ge,cmp}_timestamp(tz)` (date promoted to midnight; for
//! timestamptz, midnight in the SESSION zone `ctx.io.time_zone`), `date_pli` (date + int4),
//! `date_mii` (date - int4), `date_mi` (date - date → int4; infinite operand → 22008
//! `cannot subtract infinite dates`), `date_pl_interval` / `date_mi_interval` (→ timestamp, via
//! timestamp + interval), `date_timestamp`, `date_timestamptz` (casts), `datetime_timestamp`
//! (date + time → timestamp), `datetimetz_timestamptz` (date + timetz), `make_date(y, m, d)` (negative
//! year = BC; invalid → 22008 `date field value out of range: 2024-02-30`), SQL-language
//! `integer_pl_date` (oid 2550, int4 + date), `in_range_date_interval`.
//! Oracle: `date '2024-02-29' + 1` = `2024-03-01`; `date '2024-03-01' - date '2024-02-01'` = 29;
//! `date '2024-02-29' + interval '1 year'` = `2025-02-28 00:00:00`; `'infinity'::date + 1` = `infinity`.
//! Arithmetic overflow → 22008 `date out of range`.
use super::calendar;
use super::decode;
use super::encode;
use super::tz;
use super::{
    DateTimeKind, Tm, DATETIME_MIN_JULIAN, DATE_END_JULIAN, END_TIMESTAMP, MIN_TIMESTAMP, POSTGRES_EPOCH_JDATE,
    UNIX_EPOCH_JDATE, USECS_PER_DAY, USECS_PER_SEC,
};
use crate::catalog_data::BuiltinProc;
use crate::context::{IoCtx, TimeZoneSetting};
use crate::datum::{
    type_mismatch, Datum, TypeId, DATE_INFINITY, DATE_NEG_INFINITY, TIMESTAMP_INFINITY,
    TIMESTAMP_NEG_INFINITY,
};
use crate::func::FuncImpl;
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

#[path = "date_ops.rs"]
mod date_ops;

/// Days since 2000-01-01 of the first valid date (Julian day 0).
const DATE_MIN_DAYS: i32 = DATETIME_MIN_JULIAN - POSTGRES_EPOCH_JDATE;
/// Days since 2000-01-01 of the first INVALID date (`DATE_END_JULIAN`).
const DATE_END_DAYS: i32 = DATE_END_JULIAN - POSTGRES_EPOCH_JDATE;

// PG `JULIAN_*` limits (`datatype/timestamp.h`), used by `IS_VALID_JULIAN`.
const JULIAN_MINYEAR: i32 = -4713;
const JULIAN_MINMONTH: i32 = 11;
const JULIAN_MAXYEAR: i32 = 5874898;
const JULIAN_MAXMONTH: i32 = 6;

fn is_not_finite(d: i32) -> bool {
    d == DATE_INFINITY || d == DATE_NEG_INFINITY
}

/// PG `IS_VALID_DATE` on day numbers since 2000-01-01.
fn is_valid_date(d: i32) -> bool {
    (DATE_MIN_DAYS..DATE_END_DAYS).contains(&d)
}

/// The day after a finite date, or `None` past the last valid date.
pub(crate) fn next_day(d: i32) -> Option<i32> {
    d.checked_add(1).filter(|next| is_valid_date(*next))
}

/// PG `IS_VALID_JULIAN(y, m, d)` (the day does not take part in the check).
fn is_valid_julian(year: i32, mon: i32) -> bool {
    (year > JULIAN_MINYEAR || (year == JULIAN_MINYEAR && mon >= JULIAN_MINMONTH))
        && (year < JULIAN_MAXYEAR || (year == JULIAN_MAXYEAR && mon < JULIAN_MAXMONTH))
}

/// PG `IS_VALID_TIMESTAMP` on a wide value (µs since 2000-01-01).
fn ts_in_range(v: i128) -> bool {
    v >= MIN_TIMESTAMP as i128 && v < END_TIMESTAMP as i128
}

/// Local midnight of a day number as µs since 2000-01-01, computed wide so that dates outside the
/// timestamp range do not overflow.
fn midnight_wide(d: i32) -> i128 {
    d as i128 * USECS_PER_DAY as i128
}

fn ts_overflow_error() -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "date out of range for timestamp")
}

fn date_out_of_range_input(s: &str) -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, format!("date out of range: \"{s}\""))
}

fn field_overflow_ymd(year: i32, mon: i32, mday: i32) -> PgError {
    PgError::new(
        SqlState::DATETIME_FIELD_OVERFLOW,
        format!("date field value out of range: {year}-{mon:02}-{mday:02}"),
    )
}

fn date_range_ymd(year: i32, mon: i32, mday: i32) -> PgError {
    PgError::new(
        SqlState::DATETIME_VALUE_OUT_OF_RANGE,
        format!("date out of range: {year}-{mon:02}-{mday:02}"),
    )
}

/// Astronomical year/month/day → day number since 2000-01-01, or None if out of the valid range.
fn ymd_to_days(year: i32, mon: i32, mday: i32) -> Option<i32> {
    if !is_valid_julian(year, mon) {
        return None;
    }
    let days = calendar::date2j(year, mon, mday).checked_sub(POSTGRES_EPOCH_JDATE)?;
    if is_valid_date(days) { Some(days) } else { None }
}

/// Ordering of a date against a timestamp when either side is infinite (PG keeps infinities as
/// the extremes). `None` when both values are finite.
fn cmp_infinite(d: i32, ts: i64) -> Option<Ordering> {
    if d == DATE_INFINITY {
        Some(if ts == TIMESTAMP_INFINITY { Ordering::Equal } else { Ordering::Greater })
    } else if d == DATE_NEG_INFINITY {
        Some(if ts == TIMESTAMP_NEG_INFINITY { Ordering::Equal } else { Ordering::Less })
    } else if ts == TIMESTAMP_INFINITY {
        Some(Ordering::Less)
    } else if ts == TIMESTAMP_NEG_INFINITY {
        Some(Ordering::Greater)
    } else {
        None
    }
}

/// Date (days since 2000-01-01) → midnight timestamp (µs). Infinities map to timestamp infinities;
/// dates beyond the timestamp range → 22008 `date out of range for timestamp`.
// CONTRACT
pub fn date_to_timestamp(d: i32) -> Result<i64> {
    if d == DATE_INFINITY {
        return Ok(TIMESTAMP_INFINITY);
    }
    if d == DATE_NEG_INFINITY {
        return Ok(TIMESTAMP_NEG_INFINITY);
    }
    let v = midnight_wide(d);
    if !ts_in_range(v) {
        return Err(ts_overflow_error());
    }
    Ok(v as i64)
}

/// Date → timestamptz: midnight in the session zone (PG `date2timestamptz`).
fn date_to_timestamptz(d: i32, setting: &TimeZoneSetting) -> Result<i64> {
    if d == DATE_INFINITY {
        return Ok(TIMESTAMP_INFINITY);
    }
    if d == DATE_NEG_INFINITY {
        return Ok(TIMESTAMP_NEG_INFINITY);
    }
    let local = midnight_wide(d);
    if !ts_in_range(local) {
        return Err(ts_overflow_error());
    }
    // PG `DetermineTimeZoneOffset` returns seconds WEST; `offset_at_local` returns seconds EAST.
    let east = tz::offset_at_local(setting, local as i64)?;
    let utc = local - east as i128 * USECS_PER_SEC as i128;
    if !ts_in_range(utc) {
        return Err(ts_overflow_error());
    }
    Ok(utc as i64)
}

/// Ordering of a date against a timestamp (PG `date_cmp_timestamp_internal`). A finite date past the
/// timestamp range compares above every finite timestamp and below +infinity.
fn cmp_date_ts(d: i32, ts: i64) -> Ordering {
    cmp_infinite(d, ts).unwrap_or_else(|| midnight_wide(d).cmp(&(ts as i128)))
}

/// Ordering of a date against a timestamptz (PG `date_cmp_timestamptz_internal`).
fn cmp_date_tstz(d: i32, ts: i64, setting: &TimeZoneSetting) -> Result<Ordering> {
    if let Some(o) = cmp_infinite(d, ts) {
        return Ok(o);
    }
    let local = midnight_wide(d);
    if !ts_in_range(local) {
        // Past the timestamp range: the sign of the overflow decides, as in PG's sentinels.
        return Ok(if local > 0 { Ordering::Greater } else { Ordering::Less });
    }
    let east = tz::offset_at_local(setting, local as i64)?;
    let utc = local - east as i128 * USECS_PER_SEC as i128;
    Ok(utc.cmp(&(ts as i128)))
}

/// `date_in`.
pub fn input(ctx: &IoCtx, _ty: TypeId, s: &str) -> Result<Datum> {
    let dec = decode::parse_date_time(s, ctx, "date")?;
    let days = match dec.kind {
        DateTimeKind::Late => DATE_INFINITY,
        DateTimeKind::Early => DATE_NEG_INFINITY,
        DateTimeKind::Epoch => UNIX_EPOCH_JDATE - POSTGRES_EPOCH_JDATE,
        DateTimeKind::Now => {
            let now = ctx.now.ok_or_else(|| {
                PgError::unimplemented("TYP-26", "date 'now' without a transaction timestamp")
            })?;
            let east = tz::offset_at_utc(&ctx.config.time_zone, now)?;
            let local = now as i128 + east as i128 * USECS_PER_SEC as i128;
            let days = local.div_euclid(USECS_PER_DAY as i128);
            if days < DATE_MIN_DAYS as i128 || days >= DATE_END_DAYS as i128 {
                return Err(date_out_of_range_input(s));
            }
            days as i32
        }
        DateTimeKind::Date => match ymd_to_days(dec.tm.year, dec.tm.mon, dec.tm.mday) {
            Some(d) => d,
            None => return Err(date_out_of_range_input(s)),
        },
    };
    Ok(Datum::Date(days))
}

/// `date_out`.
pub fn output(ctx: &IoCtx, _ty: TypeId, d: &Datum) -> Result<String> {
    let days = match d {
        Datum::Date(v) => *v,
        other => return Err(type_mismatch("Date", other)),
    };
    if days == DATE_INFINITY {
        return Ok("infinity".to_string());
    }
    if days == DATE_NEG_INFINITY {
        return Ok("-infinity".to_string());
    }
    if !is_valid_date(days) {
        return Err(PgError::internal(format!("date value {days} outside the valid range")));
    }
    let jd = days + POSTGRES_EPOCH_JDATE;
    let (year, mon, mday) = calendar::j2date(jd);
    let tm = Tm { year, mon, mday, wday: calendar::j2day(jd), ..Tm::default() };
    encode::encode_date_only(&tm, ctx.config.date_style, ctx.config.date_order)
}

/// `date_recv`.
pub fn recv(_ctx: &IoCtx, _ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let bytes: [u8; 4] = crate::io::fixed(buf)?;
    let days = i32::from_be_bytes(bytes);
    if !is_not_finite(days) && !is_valid_date(days) {
        return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "date out of range"));
    }
    Ok(Datum::Date(days))
}

/// `date_send`.
pub fn send(_ctx: &IoCtx, _ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    match d {
        Datum::Date(v) => Ok(v.to_be_bytes().to_vec()),
        other => Err(type_mismatch("Date", other)),
    }
}

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    date_ops::lookup(proc)
}

/// 0A000 for a Date-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-26", format!("function {}", proc.name))
}

#[cfg(test)]
use crate::context::FuncCtx;
#[cfg(test)]
use crate::datum::Interval;
#[cfg(test)]
use crate::func::ScalarFn;
#[cfg(test)]
use date_ops::{date_eq_timestamp, date_mi, date_mi_interval, date_pl_interval, date_pli, make_date};

#[cfg(test)]
#[path = "date_tests.rs"]
mod tests;
