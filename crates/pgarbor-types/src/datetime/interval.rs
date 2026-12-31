//! `interval` I/O and arithmetic (TYPE-06, TYPE-14). Lease TYP-29 (sonnet).
//!
//! PG18 reference: `src/backend/utils/adt/timestamp.c` (`interval_in`, `interval_out`,
//! `AdjustIntervalForTypmod`, `interval_pl/mi/um/mul/div`, `interval_cmp_internal`,
//! `interval_justify_*`, infinite-interval rules), `datetime.c` (`DecodeInterval`,
//! `DecodeISO8601Interval`, `ClearPgItmIn`, unit table `deltatktbl`).
//!
//! Input (`interval_in`): lex with `lexer::parse_datetime`, then DecodeInterval (postgres syntax:
//! `1 year 2 mons 3 days 04:05:06.7`, `1.5 years` (= 1 year 6 mons), `1 day ago` (negates all),
//! `@ 1 minute`, `1 week` (= 7 days), units with plurals/abbreviations (`y yr yrs year years mon mons
//! month months w week d day days h hr hrs hour hours m min mins minute minutes s sec secs second seconds
//! ms millisecond(s) us microsecond(s) decade century millennium`), SQL standard `1-2` (Y-M) and
//! `3 4:05:06` (D H:M:S), fractional units cascade down (PG `AdjustFractDays`/`AdjustFractSeconds`)),
//! or ISO 8601 (`P1Y2M3DT4H5M6.7S`, alternative format `P0001-02-03T04:05:06`), `infinity`/`-infinity`.
//! Errors: junk → 22007 `invalid input syntax for type interval: "x"`; overflow → 22015
//! `interval field value out of range: "..."` / 22008 `interval out of range`.
//! Typmod (`ty.typmod`, range bits in `datetime::interval_fields`, precision in low 16 bits):
//! fields restriction truncates lower fields (`interval '1 year 2 months' year` → `1 year`), precision
//! rounds seconds (`'1 day 02:03:04.5678'::interval second(2)` → `1 day 02:03:04.57`).
//! Note the SQL-standard quirk: with `YEAR TO MONTH` etc. a bare number is interpreted in the
//! last field's unit (`interval '2' hour` = `02:00:00`).
//! Output: `encode::encode_interval` under `ctx.config.interval_style`.
//! Binary: `micros: i64 BE, days: i32 BE, months: i32 BE` (in that order).
//!
//! Arithmetic (oracle-verified): `interval '1 day' * 1.5` = `1 day 12:00:00`; `interval '1 mon' / 3` =
//! `10 days`; `'1 year'::interval / 7` = `1 mon 21 days 10:17:08.5344` (fractional months cascade
//! to days via 30, days to µs via 24h, PG `interval_mul` rounding with `rint`); `justify_interval(interval
//! '1 mon -1 day')` = `29 days`; `justify_hours(interval '27 hours')` = `1 day 03:00:00`. Overflow → 22008
//! `interval out of range`. Comparison/equality via `Interval::cmp_span` (`'1 mon' = '30 days'`).
//! Division by zero → 22012 `division by zero`. Infinite intervals per PG17+ rules (inf + -inf → 22008
//! `interval out of range`).
//!
//! Owned procs (ImplModule::Interval): `interval_pl interval_mi interval_um interval_mul mul_d_interval
//! interval_div interval_eq ne lt le gt ge interval_cmp interval_larger interval_smaller interval_hash(_extended)
//! interval_finite interval_justify_days interval_justify_hours interval_justify_interval interval_time
//! (cast, time of day modulo 24h) in_range_interval_interval`.
use super::lexer::{self, Field, FieldKind};
use super::{
    dt_parse_error, encode, interval_fields as fld, out_of_range, DtErr, Itm, DAYS_PER_MONTH, MAX_INTERVAL_PRECISION,
    MONTHS_PER_YEAR, SECS_PER_DAY, USECS_PER_DAY, USECS_PER_HOUR, USECS_PER_MINUTE, USECS_PER_SEC,
};
use crate::catalog_data::BuiltinProc;
use crate::compare;
use crate::context::{FuncCtx, IntervalStyle, IoCtx};
use crate::datum::{type_mismatch, Datum, Interval, TypeId};
use crate::func::FuncImpl;
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------------

/// Parse interval text (no typmod). Example: `"1 day 02:00"` → `Interval{0, 1, 7_200_000_000}`.
// CONTRACT
pub fn parse_interval(s: &str, ctx: &IoCtx) -> Result<Interval> {
    parse_interval_typmod(s, ctx, -1)
}

/// Apply an interval typmod (fields restriction + precision), PG `AdjustIntervalForTypmod`.
// CONTRACT
pub fn apply_interval_typmod(iv: Interval, typmod: i32) -> Result<Interval> {
    adjust_for_typmod(iv, typmod)
}

/// `a + b` with overflow checks.
// CONTRACT
pub fn add(a: &Interval, b: &Interval) -> Result<Interval> {
    if *a == Interval::NEG_INFINITY {
        if *b == Interval::INFINITY {
            return Err(interval_oor());
        }
        return Ok(Interval::NEG_INFINITY);
    }
    if *a == Interval::INFINITY {
        if *b == Interval::NEG_INFINITY {
            return Err(interval_oor());
        }
        return Ok(Interval::INFINITY);
    }
    if b.is_infinite() {
        return Ok(*b);
    }
    let months = a.months.checked_add(b.months);
    let days = a.days.checked_add(b.days);
    let micros = a.micros.checked_add(b.micros);
    finite_result(months, days, micros)
}

/// `iv * factor` (PG `interval_mul`).
// CONTRACT
pub fn mul(iv: &Interval, factor: f64) -> Result<Interval> {
    if factor.is_nan() {
        return Err(interval_oor());
    }
    if iv.is_infinite() {
        if factor == 0.0 {
            return Err(interval_oor());
        }
        if factor < 0.0 {
            return neg(iv);
        }
        return Ok(*iv);
    }
    if factor.is_infinite() {
        let sign = sign_of(iv);
        if sign == 0 {
            return Err(interval_oor());
        }
        if factor * (sign as f64) < 0.0 {
            return Ok(Interval::NEG_INFINITY);
        }
        return Ok(Interval::INFINITY);
    }
    scale_interval(iv, |x| x * factor)
}

/// `iv / divisor` (PG `interval_div`).
// CONTRACT
pub fn div(iv: &Interval, divisor: f64) -> Result<Interval> {
    if divisor == 0.0 {
        return Err(PgError::new(SqlState::DIVISION_BY_ZERO, "division by zero"));
    }
    if divisor.is_nan() {
        return Err(interval_oor());
    }
    if iv.is_infinite() {
        if divisor.is_infinite() {
            return Err(interval_oor());
        }
        if divisor < 0.0 {
            return neg(iv);
        }
        return Ok(*iv);
    }
    scale_interval(iv, |x| x / divisor)
}

/// `interval_in` (+ typmod).
pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    Ok(Datum::Interval(parse_interval_typmod(s, ctx, ty.typmod)?))
}

/// `interval_out`.
pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String> {
    let _ = ty;
    let iv = match d {
        Datum::Interval(v) => *v,
        other => return Err(type_mismatch("Interval", other)),
    };
    if iv == Interval::INFINITY {
        return Ok("infinity".to_string());
    }
    if iv == Interval::NEG_INFINITY {
        return Ok("-infinity".to_string());
    }
    encode::encode_interval(&interval_to_itm(&iv), ctx.config.interval_style)
}

/// `interval_recv` (+ typmod).
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let _ = ctx;
    if buf.len() < 16 {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
    if buf.len() > 16 {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid message format"));
    }
    let micros = i64::from_be_bytes([buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7]]);
    let days = i32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let months = i32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let iv = adjust_for_typmod(Interval { months, days, micros }, ty.typmod)?;
    Ok(Datum::Interval(iv))
}

/// `interval_send`.
pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    let _ = (ctx, ty);
    let iv = match d {
        Datum::Interval(v) => *v,
        other => return Err(type_mismatch("Interval", other)),
    };
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&iv.micros.to_be_bytes());
    out.extend_from_slice(&iv.days.to_be_bytes());
    out.extend_from_slice(&iv.months.to_be_bytes());
    Ok(out)
}

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: fn(&[Datum], &FuncCtx) -> Result<Datum> = match proc.prosrc {
        "interval_pl" => f_pl,
        "interval_mi" => f_mi,
        "interval_um" => f_um,
        "interval_mul" => f_mul,
        "mul_d_interval" => f_mul_d,
        "interval_div" => f_div,
        "interval_eq" => f_eq,
        "interval_ne" => f_ne,
        "interval_lt" => f_lt,
        "interval_le" => f_le,
        "interval_gt" => f_gt,
        "interval_ge" => f_ge,
        "interval_cmp" => f_cmp,
        "interval_larger" => f_larger,
        "interval_smaller" => f_smaller,
        "interval_hash" => f_hash,
        "interval_hash_extended" => f_hash_extended,
        "interval_finite" => f_finite,
        "interval_justify_days" => f_justify_days,
        "interval_justify_hours" => f_justify_hours,
        "interval_justify_interval" => f_justify_interval,
        "interval_time" => f_time,
        "in_range_interval_interval" => f_in_range,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for an Interval-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-29", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

fn interval_oor() -> PgError {
    out_of_range("interval")
}

fn fits_i32(x: f64) -> bool {
    (-2147483648.0..2147483648.0).contains(&x)
}

fn fits_i64(x: f64) -> bool {
    (-9_223_372_036_854_776_000.0..9_223_372_036_854_776_000.0).contains(&x)
}

fn finite_result(months: Option<i32>, days: Option<i32>, micros: Option<i64>) -> Result<Interval> {
    match (months, days, micros) {
        (Some(months), Some(days), Some(micros)) => {
            let r = Interval { months, days, micros };
            if r.is_infinite() {
                Err(interval_oor())
            } else {
                Ok(r)
            }
        }
        _ => Err(interval_oor()),
    }
}

fn sub(a: &Interval, b: &Interval) -> Result<Interval> {
    if *a == Interval::NEG_INFINITY {
        if *b == Interval::NEG_INFINITY {
            return Err(interval_oor());
        }
        return Ok(Interval::NEG_INFINITY);
    }
    if *a == Interval::INFINITY {
        if *b == Interval::INFINITY {
            return Err(interval_oor());
        }
        return Ok(Interval::INFINITY);
    }
    if *b == Interval::NEG_INFINITY {
        return Ok(Interval::INFINITY);
    }
    if *b == Interval::INFINITY {
        return Ok(Interval::NEG_INFINITY);
    }
    finite_result(a.months.checked_sub(b.months), a.days.checked_sub(b.days), a.micros.checked_sub(b.micros))
}

pub(super) fn neg(a: &Interval) -> Result<Interval> {
    if *a == Interval::NEG_INFINITY {
        return Ok(Interval::INFINITY);
    }
    if *a == Interval::INFINITY {
        return Ok(Interval::NEG_INFINITY);
    }
    finite_result(a.months.checked_neg(), a.days.checked_neg(), a.micros.checked_neg())
}

fn sign_of(a: &Interval) -> i32 {
    match a.cmp_span().cmp(&0) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// Shared tail of `interval_mul` / `interval_div`: `op` multiplies or divides by the factor.
fn scale_interval(iv: &Interval, op: impl Fn(f64) -> f64) -> Result<Interval> {
    let orig_month = iv.months as f64;
    let orig_day = iv.days as f64;

    let rd = op(orig_month);
    if rd.is_nan() || !fits_i32(rd) {
        return Err(interval_oor());
    }
    let month = rd as i32;

    let rd = op(orig_day);
    if rd.is_nan() || !fits_i32(rd) {
        return Err(interval_oor());
    }
    let mut day = rd as i32;

    let mut month_remainder_days = (op(orig_month) - month as f64) * (DAYS_PER_MONTH as f64);
    month_remainder_days = tsround(month_remainder_days);
    let mut sec_remainder =
        (op(orig_day) - day as f64 + month_remainder_days - (month_remainder_days as i32) as f64) * (SECS_PER_DAY as f64);
    sec_remainder = tsround(sec_remainder);

    if sec_remainder.abs() >= SECS_PER_DAY as f64 {
        let extra = (sec_remainder / SECS_PER_DAY as f64) as i32;
        day = day.checked_add(extra).ok_or_else(interval_oor)?;
        sec_remainder -= (extra as f64) * (SECS_PER_DAY as f64);
    }

    day = day.checked_add(month_remainder_days as i32).ok_or_else(interval_oor)?;
    let rd = (op(iv.micros as f64) + sec_remainder * (USECS_PER_SEC as f64)).round_ties_even();
    if rd.is_nan() || !fits_i64(rd) {
        return Err(interval_oor());
    }
    let result = Interval { months: month, days: day, micros: rd as i64 };
    if result.is_infinite() {
        return Err(interval_oor());
    }
    Ok(result)
}

fn tsround(x: f64) -> f64 {
    (x * 1_000_000.0).round_ties_even() / 1_000_000.0
}

fn interval_to_itm(iv: &Interval) -> Itm {
    let mut time = iv.micros;
    let hour = time / USECS_PER_HOUR;
    time -= hour * USECS_PER_HOUR;
    let min = time / USECS_PER_MINUTE;
    time -= min * USECS_PER_MINUTE;
    let sec = time / USECS_PER_SEC;
    time -= sec * USECS_PER_SEC;
    Itm {
        year: iv.months / MONTHS_PER_YEAR,
        mon: iv.months % MONTHS_PER_YEAR,
        mday: iv.days,
        hour,
        min: min as i32,
        sec: sec as i32,
        usec: time as i32,
    }
}

// ---------------------------------------------------------------------------------------------
// Typmod
// ---------------------------------------------------------------------------------------------

fn adjust_for_typmod(mut iv: Interval, typmod: i32) -> Result<Interval> {
    const SCALES: [i64; 7] = [1_000_000, 100_000, 10_000, 1_000, 100, 10, 1];
    const OFFSETS: [i64; 7] = [500_000, 50_000, 5_000, 500, 50, 5, 0];

    if iv.is_infinite() || typmod < 0 {
        return Ok(iv);
    }
    let range = (typmod >> 16) & 0x7FFF;
    let precision = typmod & 0xFFFF;

    let (month, year, day, hour, minute, second) =
        (fld::MONTH, fld::YEAR, fld::DAY, fld::HOUR, fld::MINUTE, fld::SECOND);

    if range == fld::FULL_RANGE {
        // nothing
    } else if range == year {
        iv.months = (iv.months / MONTHS_PER_YEAR) * MONTHS_PER_YEAR;
        iv.days = 0;
        iv.micros = 0;
    } else if range == month || range == (year | month) {
        iv.days = 0;
        iv.micros = 0;
    } else if range == day {
        iv.micros = 0;
    } else if range == hour || range == (day | hour) {
        iv.micros = (iv.micros / USECS_PER_HOUR) * USECS_PER_HOUR;
    } else if range == minute || range == (day | hour | minute) || range == (hour | minute) {
        iv.micros = (iv.micros / USECS_PER_MINUTE) * USECS_PER_MINUTE;
    } else if range == second
        || range == (day | hour | minute | second)
        || range == (hour | minute | second)
        || range == (minute | second)
    {
        // fractional-second rounding handled below
    } else {
        return Err(PgError::internal(format!("unrecognized interval typmod: {typmod}")));
    }

    if precision != fld::FULL_PRECISION {
        if !(0..=MAX_INTERVAL_PRECISION).contains(&precision) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("interval({precision}) precision must be between 0 and {MAX_INTERVAL_PRECISION}"),
            ));
        }
        let p = precision as usize;
        let adjusted = if iv.micros >= 0 {
            iv.micros.checked_add(OFFSETS[p])
        } else {
            iv.micros.checked_sub(OFFSETS[p])
        };
        let t = adjusted.ok_or_else(interval_oor)?;
        iv.micros = t - t % SCALES[p];
    }
    Ok(iv)
}

// ---------------------------------------------------------------------------------------------
// Input: DecodeInterval / DecodeISO8601Interval
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct ItmIn {
    year: i32,
    mon: i32,
    mday: i32,
    usec: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dtype {
    Delta,
    Late,
    Early,
}

type DtResult<T> = std::result::Result<T, DtErr>;

fn parse_interval_typmod(s: &str, ctx: &IoCtx, typmod: i32) -> Result<Interval> {
    let range = if typmod >= 0 { (typmod >> 16) & 0x7FFF } else { fld::FULL_RANGE };

    let mut res: DtResult<(Dtype, ItmIn)> = match lexer::parse_datetime(s)? {
        Ok(fields) => decode_interval(&fields, range, ctx.config.interval_style),
        Err(e) => Err(e),
    };
    if matches!(res, Err(DtErr::BadFormat)) {
        res = decode_iso8601(s.as_bytes()).map(|itm| (Dtype::Delta, itm));
    }
    let (dtype, itm) = match res {
        Ok(v) => v,
        Err(e) => {
            let e = if e == DtErr::FieldOverflow { DtErr::IntervalOverflow } else { e };
            return Err(dt_parse_error(&e, s, "interval"));
        }
    };
    let iv = match dtype {
        Dtype::Delta => {
            let total = itm.year as i64 * MONTHS_PER_YEAR as i64 + itm.mon as i64;
            if total > i32::MAX as i64 || total < i32::MIN as i64 {
                return Err(interval_oor());
            }
            Interval { months: total as i32, days: itm.mday, micros: itm.usec }
        }
        Dtype::Late => Interval::INFINITY,
        Dtype::Early => Interval::NEG_INFINITY,
    };
    adjust_for_typmod(iv, typmod)
}

// Token-set bits (stand-ins for PG's DTK_M(type)).
#[path = "interval_decode.rs"]
mod decode_helpers;
#[path = "interval_parse.rs"]
mod parse;
#[path = "interval_iso8601.rs"]
mod iso8601;
#[path = "interval_funcs.rs"]
mod funcs;
#[cfg(test)]
#[path = "interval_tests.rs"]
mod tests;

use funcs::{
    f_cmp, f_div, f_eq, f_finite, f_ge, f_gt, f_hash, f_hash_extended, f_in_range, f_justify_days, f_justify_hours,
    f_justify_interval, f_larger, f_le, f_lt, f_mi, f_mul, f_mul_d, f_ne, f_pl, f_smaller, f_time, f_um,
};
pub(crate) use funcs::hash_input;
use iso8601::decode_iso8601;
use parse::{
    adjust_days, adjust_fract_days, adjust_fract_micro, adjust_fract_years, adjust_micro, adjust_months, adjust_years,
    decode_interval, Ty, M_ALL_SECS, M_CENTURY, M_DAY, M_DECADE, M_HOUR, M_MICRO, M_MILLENNIUM, M_MILLI, M_MINUTE,
    M_MONTH, M_SECOND, M_WEEK, M_YEAR,
};
