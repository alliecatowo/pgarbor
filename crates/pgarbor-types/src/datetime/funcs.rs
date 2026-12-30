//! `to_char`, `to_date`, `to_timestamp(text, text)`, `to_number` (TYPE-13, TYPE-14).
//! Lease TYP-31 (sonnet).
//!
//! PG18 reference: `src/backend/utils/adt/formatting.c` (template parser `parse_format`, keyword
//! tables `DCH_keywords` / `NUM_keywords`, `DCH_to_char`, `DCH_from_char`, `NUM_processor`).
//! Owned procs (ImplModule::Formatting): `timestamp_to_char timestamptz_to_char interval_to_char
//! numeric_to_char int4_to_char int8_to_char float4_to_char float8_to_char to_date to_timestamp
//! numeric_to_number`.
//!
//! Datetime patterns: `HH HH12 HH24 MI SS MS US FF1..FF6 SSSS AM/PM/am/pm/A.M. Y,YYY YYYY YYY YY Y IYYY
//! IYY IY I BC/AD MONTH Month month MON Mon mon MM DAY Day day DY Dy dy DDD IDDD DD D ID W WW IW CC J Q
//! RM rm TZ tz TZH TZM OF`; modifiers `FM` (fill mode: no padding), `TH`/`th` (ordinal suffix), `FX`,
//! `TM` (translation: C locale = English), quoted text `"..."`, backslash escapes. Upper/lower/capitalized
//! keyword variants change the output case and padding (Month is blank-padded to 9 chars unless FM).
//! Number patterns: `9 0 . , D G S PR MI PL SG EEEE V RN TH`, `FM`; overflow of the pattern prints `#`s.
//! Examples (PG docs/oracle): `to_char(timestamp '2002-04-20 17:31:12.66', 'HH12:MI:SS')` = `05:31:12`;
//! `to_char(125.8::real, '999D99')` = ` 125.80`; `to_char(-0.1, 'FM9.99')` = `-.1`;
//! `to_char(485, 'RN')` = `        CDLXXXV`; `to_date('05 Dec 2000', 'DD Mon YYYY')` = `2000-12-05`;
//! `to_number('12,454.8-', '99G999D9S')` = `-12454.8`. Errors follow PG wording, e.g. 22007
//! `invalid value "xx" for "MON"`, 22008 `date/time field value out of range: "..."`.
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, TimeZoneSetting};
use crate::func::{FuncImpl, ScalarFn};
use crate::numeric::Numeric;
use bigdecimal::BigDecimal;
use num_bigint::BigInt;
use pgarbor_common::{PgError, Result, SqlState};

use crate::datetime::calendar::{date2j, days_in_month};
use crate::datetime::tz;
use crate::datetime::{
    out_of_range, DtErr, END_TIMESTAMP, MIN_TIMESTAMP, POSTGRES_EPOCH_JDATE, TIMESTAMP_END_JULIAN,
    UNIX_EPOCH_JDATE, USECS_PER_DAY, USECS_PER_HOUR, USECS_PER_MINUTE, USECS_PER_SEC,
};
use crate::datum::{type_mismatch, Datum, Interval, TIMESTAMP_INFINITY, TIMESTAMP_NEG_INFINITY};

// ---------------------------------------------------------------------------------------------
// Registry hook
// ---------------------------------------------------------------------------------------------

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.oid {
        // SQL-language builtins (empty prosrc).
        1305 | 1306 | 1307 | 1309 | 1310 | 1311 | 2042 | 2043 | 2044 => overlaps_sql,
        1384 => date_part_date,
        1386 => age_timestamptz_now,
        2059 => age_timestamp_now,
        _ => match proc.prosrc {
            "extract_date" => extract_date,
            "extract_time" => extract_time,
            "extract_timetz" => extract_timetz,
            "extract_timestamp" => extract_timestamp,
            "extract_timestamptz" => extract_timestamptz,
            "extract_interval" => extract_interval,
            "timestamp_part" => timestamp_part,
            "timestamptz_part" => timestamptz_part,
            "time_part" => time_part,
            "timetz_part" => timetz_part,
            "interval_part" => interval_part,
            "timestamp_trunc" => timestamp_trunc,
            "timestamptz_trunc" => timestamptz_trunc,
            "timestamptz_trunc_zone" => timestamptz_trunc_zone,
            "interval_trunc" => interval_trunc,
            "timestamp_bin" => timestamp_bin,
            "timestamptz_bin" => timestamptz_bin,
            "timestamp_age" => timestamp_age,
            "timestamptz_age" => timestamptz_age,
            "make_interval" => make_interval,
            "make_timestamp" => make_timestamp,
            "make_timestamptz" => make_timestamptz,
            "make_timestamptz_at_timezone" => make_timestamptz_at_timezone,
            "now" => now,
            "statement_timestamp" => statement_timestamp,
            "clock_timestamp" => clock_timestamp,
            "float8_timestamptz" => float8_timestamptz,
            "timestamp_zone" => timestamp_zone,
            "timestamptz_zone" => timestamptz_zone,
            "timetz_zone" => timetz_zone,
            "timestamp_izone" => timestamp_izone,
            "timestamptz_izone" => timestamptz_izone,
            "timetz_izone" => timetz_izone,
            "timestamp_at_local" => timestamp_at_local,
            "timestamptz_at_local" => timestamptz_at_local,
            "timetz_at_local" => timetz_at_local,
            "timestamptz_pl_interval_at_zone" => timestamptz_pl_interval_at_zone,
            "timestamptz_mi_interval_at_zone" => timestamptz_mi_interval_at_zone,
            "overlaps_timestamp" => overlaps_timestamp,
            "overlaps_time" => overlaps_time,
            "overlaps_timetz" => overlaps_timetz,
            _ => return None,
        },
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a DatetimeFuncs-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-30", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------------------------

const T_DATE: &str = "date";
const T_TIME: &str = "time without time zone";
const T_TIMETZ: &str = "time with time zone";
const T_TS: &str = "timestamp without time zone";
const T_TSTZ: &str = "timestamp with time zone";
const T_INTERVAL: &str = "interval";

/// `1970-01-01 00:00:00` on the 2000-epoch µs axis (`SetEpochTimestamp`).
const EPOCH_TS: i64 = (UNIX_EPOCH_JDATE as i64 - POSTGRES_EPOCH_JDATE as i64) * USECS_PER_DAY;

fn missing_arg(i: usize) -> PgError {
    PgError::internal(format!("missing function argument {i}"))
}

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| missing_arg(i))
}

fn text_arg(args: &[Datum], i: usize) -> Result<&str> {
    match arg(args, i)? {
        Datum::Text(s) => Ok(s.as_str()),
        other => Err(type_mismatch("text", other)),
    }
}

fn ts_arg(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::Timestamp(v) | Datum::TimestampTz(v) => Ok(*v),
        other => Err(type_mismatch("timestamp", other)),
    }
}

fn date_arg(args: &[Datum], i: usize) -> Result<i32> {
    match arg(args, i)? {
        Datum::Date(v) => Ok(*v),
        other => Err(type_mismatch("date", other)),
    }
}

fn time_arg(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::Time(v) => Ok(*v),
        other => Err(type_mismatch("time", other)),
    }
}

fn timetz_arg(args: &[Datum], i: usize) -> Result<(i64, i32)> {
    match arg(args, i)? {
        Datum::TimeTz(t, z) => Ok((*t, *z)),
        other => Err(type_mismatch("timetz", other)),
    }
}

fn interval_arg(args: &[Datum], i: usize) -> Result<Interval> {
    match arg(args, i)? {
        Datum::Interval(v) => Ok(*v),
        other => Err(type_mismatch("interval", other)),
    }
}

fn int4_arg(args: &[Datum], i: usize) -> Result<i32> {
    match arg(args, i)? {
        Datum::Int4(v) => Ok(*v),
        other => Err(type_mismatch("int4", other)),
    }
}

fn float8_arg(args: &[Datum], i: usize) -> Result<f64> {
    match arg(args, i)? {
        Datum::Float8(v) => Ok(*v),
        other => Err(type_mismatch("float8", other)),
    }
}

fn is_inf_ts(ts: i64) -> bool {
    ts == TIMESTAMP_INFINITY || ts == TIMESTAMP_NEG_INFINITY
}

fn ts_out_of_range() -> PgError {
    out_of_range("timestamp")
}

fn interval_out_of_range() -> PgError {
    out_of_range("interval")
}

/// `IS_VALID_TIMESTAMP` check with PG's plain 22008 error.
fn valid_ts(ts: i64) -> Result<i64> {
    if (MIN_TIMESTAMP..END_TIMESTAMP).contains(&ts) {
        Ok(ts)
    } else {
        Err(ts_out_of_range())
    }
}

/// `dt2local(ts, tz)`: `ts - tz seconds`, range-checked.
fn dt2local(ts: i64, tz_secs: i64) -> Result<i64> {
    let shift = tz_secs.checked_mul(USECS_PER_SEC).ok_or_else(ts_out_of_range)?;
    let r = ts.checked_sub(shift).ok_or_else(ts_out_of_range)?;
    valid_ts(r)
}

// ---------------------------------------------------------------------------------------------
// Numeric / float result helpers
// ---------------------------------------------------------------------------------------------

fn num_int(v: i64) -> Datum {
    Datum::Numeric(Numeric::from_i64(v))
}

/// `v / 10^scale` as a numeric whose display scale is `scale` (PG `int64_div_fast_to_numeric`).
fn num_scaled(v: i128, scale: i64) -> Datum {
    Datum::Numeric(Numeric::Finite(BigDecimal::new(BigInt::from(v), scale)))
}

fn out_int(v: i64, numeric: bool) -> Datum {
    if numeric {
        num_int(v)
    } else {
        Datum::Float8(v as f64)
    }
}

/// Result for the non-finite helpers: 0.0 means NULL, otherwise ±Infinity.
fn inf_result(r: f64, numeric: bool) -> Datum {
    if r == 0.0 {
        Datum::Null
    } else if numeric {
        Datum::Numeric(if r < 0.0 { Numeric::NegInf } else { Numeric::PosInf })
    } else {
        Datum::Float8(r)
    }
}

// ---------------------------------------------------------------------------------------------
// Unit decoding (DecodeUnits + DecodeSpecial)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unit {
    Microsec,
    Millisec,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    Decade,
    Century,
    Millennium,
    Julian,
    Dow,
    Isodow,
    Doy,
    Isoyear,
    Tz,
    TzHour,
    TzMinute,
    /// The RESERV token `epoch` (treated like a unit: it is the only reserved word with a value).
    Epoch,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Decoded {
    Unit(Unit),
    /// A reserved word other than `epoch` (`now`, `infinity`, ...): type RESERV in PG.
    ReservOther,
    /// UNKNOWN_FIELD or a token of another class (month names, `am`, ...).
    Unknown,
}

/// Token lookup key: PG compares at most `TOKMAXLEN` (10) bytes.
fn token_key(low: &str) -> Option<&str> {
    let b = low.as_bytes();
    std::str::from_utf8(&b[..b.len().min(10)]).ok()
}

/// `DecodeUnits` (delta table).
fn decode_delta(low: &str) -> Option<Unit> {
    let key = token_key(low)?;
    Some(match key {
        "c" | "cent" | "centuries" | "century" => Unit::Century,
        "d" | "day" | "days" => Unit::Day,
        "dec" | "decade" | "decades" | "decs" => Unit::Decade,
        "h" | "hour" | "hours" | "hr" | "hrs" => Unit::Hour,
        "m" | "min" | "mins" | "minute" | "minutes" => Unit::Minute,
        "microsecon" | "us" | "usec" | "usecond" | "useconds" | "usecs" => Unit::Microsec,
        "mil" | "millennia" | "millennium" | "mils" => Unit::Millennium,
        "millisecon" | "ms" | "msec" | "msecond" | "mseconds" | "msecs" => Unit::Millisec,
        "mon" | "mons" | "month" | "months" => Unit::Month,
        "qtr" | "quarter" => Unit::Quarter,
        "s" | "sec" | "second" | "seconds" | "secs" => Unit::Second,
        "timezone" => Unit::Tz,
        "timezone_h" => Unit::TzHour,
        "timezone_m" => Unit::TzMinute,
        "w" | "week" | "weeks" => Unit::Week,
        "y" | "year" | "years" | "yr" | "yrs" => Unit::Year,
        _ => return None,
    })
}

/// `DecodeSpecial` restricted to the classes that matter here.
fn decode_special(low: &str) -> Decoded {
    let key = match token_key(low) {
        Some(k) => k,
        None => return Decoded::Unknown,
    };
    match key {
        "j" | "jd" | "julian" => Decoded::Unit(Unit::Julian),
        "dow" => Decoded::Unit(Unit::Dow),
        "doy" => Decoded::Unit(Unit::Doy),
        "isodow" => Decoded::Unit(Unit::Isodow),
        "isoyear" => Decoded::Unit(Unit::Isoyear),
        "mm" => Decoded::Unit(Unit::Minute),
        "epoch" => Decoded::Unit(Unit::Epoch),
        "infinity" | "+infinity" | "-infinity" | "now" | "today" | "tomorrow" | "yesterday" | "allballs" => {
            Decoded::ReservOther
        }
        _ => Decoded::Unknown,
    }
}

/// `DecodeUnits` then `DecodeSpecial` (EXTRACT / date_part).
fn decode_full(low: &str) -> Decoded {
    match decode_delta(low) {
        Some(u) => Decoded::Unit(u),
        None => decode_special(low),
    }
}

fn not_recognized(low: &str, ty: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unit \"{low}\" not recognized for type {ty}"))
}

fn not_supported(low: &str, ty: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("unit \"{low}\" not supported for type {ty}"))
}

/// session-zone offset helper bundle.
#[derive(Clone, Copy)]
enum ZoneRef<'a> {
    Session(&'a TimeZoneSetting),
    /// Fixed offset in seconds EAST of UTC.
    Fixed(i32),
    /// A zone word whose offset depends on the instant ([`ZoneSpec::Region`]).
    Region(&'a str, crate::context::TzAbbrevSet),
}

impl ZoneRef<'_> {
    fn east_at_utc(&self, ts: i64) -> Result<i32> {
        match self {
            ZoneRef::Session(s) => tz::offset_at_utc(s, ts),
            ZoneRef::Fixed(e) => Ok(*e),
            ZoneRef::Region(word, set) => tz::region_offset_at_utc_in(*set, word, ts),
        }
    }
    fn east_at_local(&self, local: i64) -> Result<i32> {
        match self {
            ZoneRef::Session(s) => tz::offset_at_local(s, local),
            ZoneRef::Fixed(e) => Ok(*e),
            ZoneRef::Region(word, set) => tz::region_offset_at_local_in(*set, word, local),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// make_interval / make_timestamp / make_timestamptz
// ---------------------------------------------------------------------------------------------

fn make_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let years = int4_arg(args, 0)?;
    let months = int4_arg(args, 1)?;
    let weeks = int4_arg(args, 2)?;
    let days = int4_arg(args, 3)?;
    let hours = int4_arg(args, 4)?;
    let mins = int4_arg(args, 5)?;
    let secs = float8_arg(args, 6)?;
    if secs.is_nan() || secs.is_infinite() {
        return Err(interval_out_of_range());
    }
    let month = years
        .checked_mul(12)
        .and_then(|m| m.checked_add(months))
        .ok_or_else(interval_out_of_range)?;
    let day = weeks
        .checked_mul(7)
        .and_then(|d| d.checked_add(days))
        .ok_or_else(interval_out_of_range)?;
    let base = i64::from(hours) * USECS_PER_HOUR + i64::from(mins) * USECS_PER_MINUTE;
    let scaled = secs * USECS_PER_SEC as f64;
    if scaled.is_infinite() {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
    }
    let scaled = scaled.round_ties_even();
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&scaled) {
        return Err(interval_out_of_range());
    }
    let micros = base.checked_add(scaled as i64).ok_or_else(interval_out_of_range)?;
    let iv = Interval::new(month, day, micros);
    if iv.is_infinite() {
        return Err(interval_out_of_range());
    }
    Ok(Datum::Interval(iv))
}

/// C `printf("%g")`.
fn fmt_g(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-Infinity".to_string() } else { "Infinity".to_string() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".to_string() } else { "0".to_string() };
    }
    fn strip(s: &str) -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    }
    let sci = format!("{:.5e}", x);
    let (mant, exp) = match sci.split_once('e') {
        Some((m, e)) => (m.to_string(), e.parse::<i32>().unwrap_or(0)),
        None => (sci.clone(), 0),
    };
    if !(-4..6).contains(&exp) {
        format!("{}e{}{:02}", strip(&mant), if exp < 0 { '-' } else { '+' }, exp.unsigned_abs())
    } else {
        let prec = (5 - exp).max(0) as usize;
        strip(&format!("{:.*}", prec, x))
    }
}

/// `%02g`.
fn fmt_g2(x: f64) -> String {
    let s = fmt_g(x);
    if s.len() < 2 {
        format!("0{s}")
    } else {
        s
    }
}

/// `float_time_overflows`.
fn float_time_overflows(hour: i32, min: i32, sec: f64) -> bool {
    if !(0..=24).contains(&hour) || !(0..60).contains(&min) {
        return true;
    }
    if sec.is_nan() {
        return true;
    }
    let us = (sec * USECS_PER_SEC as f64).round_ties_even();
    if us < 0.0 || us > 60.0 * USECS_PER_SEC as f64 {
        return true;
    }
    ((i64::from(hour) * 60 + i64::from(min)) * 60 * USECS_PER_SEC + us as i64) > USECS_PER_DAY
}

fn make_timestamp_internal(year: i32, month: i32, day: i32, hour: i32, min: i32, sec: f64) -> Result<i64> {
    let date_err = || {
        PgError::new(
            SqlState::DATETIME_FIELD_OVERFLOW,
            format!("date field value out of range: {year}-{month:02}-{day:02}"),
        )
    };
    // Negative years are BC.
    let (mut y, bc) = if year < 0 { (year.checked_neg().ok_or_else(date_err)?, true) } else { (year, false) };
    if bc {
        if y <= 0 {
            return Err(date_err());
        }
        y = -(y - 1);
    } else if y < 1 {
        return Err(date_err());
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || day > days_in_month(y, month) {
        return Err(date_err());
    }
    // IS_VALID_JULIAN
    let valid_julian = (y > -4713 || (y == -4713 && month >= 11)) && y < 5874898;
    if !valid_julian {
        return Err(PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            format!("date out of range: {year}-{month:02}-{day:02}"),
        ));
    }
    let date = i64::from(date2j(y, month, day)) - i64::from(POSTGRES_EPOCH_JDATE);
    if float_time_overflows(hour, min, sec) {
        return Err(PgError::new(
            SqlState::DATETIME_FIELD_OVERFLOW,
            format!("time field value out of range: {hour}:{min:02}:{}", fmt_g2(sec)),
        ));
    }
    let time = (i64::from(hour) * 60 + i64::from(min)) * 60 * USECS_PER_SEC
        + (sec * USECS_PER_SEC as f64).round_ties_even() as i64;
    let oor = || {
        PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            format!("timestamp out of range: {year}-{month:02}-{day:02} {hour}:{min:02}:{}", fmt_g2(sec)),
        )
    };
    let result = date.checked_mul(USECS_PER_DAY).and_then(|d| d.checked_add(time)).ok_or_else(oor)?;
    if !(MIN_TIMESTAMP..END_TIMESTAMP).contains(&result) {
        return Err(oor());
    }
    Ok(result)
}

fn make_ts_from_args(args: &[Datum]) -> Result<i64> {
    make_timestamp_internal(
        int4_arg(args, 0)?,
        int4_arg(args, 1)?,
        int4_arg(args, 2)?,
        int4_arg(args, 3)?,
        int4_arg(args, 4)?,
        float8_arg(args, 5)?,
    )
}

fn make_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Timestamp(make_ts_from_args(args)?))
}

/// `timestamp2timestamptz`: local wall clock in the session zone → UTC instant.
fn local_to_utc_session(ctx: &FuncCtx, local: i64) -> Result<i64> {
    if is_inf_ts(local) {
        return Ok(local);
    }
    let east = tz::offset_at_local(&ctx.io.time_zone, local)?;
    dt2local(local, i64::from(east))
}

fn make_timestamptz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let local = make_ts_from_args(args)?;
    Ok(Datum::TimestampTz(local_to_utc_session(ctx, local)?))
}

fn make_timestamptz_at_timezone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let local = make_ts_from_args(args)?;
    let zone = text_arg(args, 6)?;
    let east = parse_sane_timezone(zone, ctx)?.as_ref().east_at_local(local)?;
    Ok(Datum::TimestampTz(dt2local(local, i64::from(east))?))
}

/// `parse_sane_timezone`: numeric offset (ISO sign) or zone name/abbreviation → seconds EAST.
fn parse_sane_timezone(name: &str, ctx: &FuncCtx) -> Result<NamedZone> {
    if name.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid input syntax for type numeric time zone: \"{name}\""),
        )
        .with_hint("Numeric time zones must have \"-\" or \"+\" as first character."));
    }
    // PG `DecodeTimezone` reads the numeric forms PG accepts (`+1:`, `+10:00:`, `+1:0`), which the
    // zone-name lookup's stricter parser does not.
    match crate::datetime::decode::decode_numeric_zone(name)? {
        Ok(west) => Ok(NamedZone::Fixed(-west)),
        Err(DtErr::TzDispOverflow) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("numeric time zone \"{name}\" out of range"),
        )),
        Err(DtErr::BadFormat) => resolve_zone_name(name, ctx),
        Err(_) => Err(bad_zone(name)),
    }
}

// ---------------------------------------------------------------------------------------------
// now(), to_timestamp(double)
// ---------------------------------------------------------------------------------------------

fn now(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::TimestampTz(ctx.session.transaction_timestamp()))
}

fn statement_timestamp(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::TimestampTz(ctx.session.statement_timestamp()))
}

fn clock_timestamp(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::TimestampTz(ctx.session.clock_timestamp()))
}

fn float8_timestamptz(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let seconds = float8_arg(args, 0)?;
    if seconds.is_nan() {
        return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "timestamp cannot be NaN"));
    }
    if seconds.is_infinite() {
        return Ok(Datum::TimestampTz(if seconds < 0.0 { TIMESTAMP_NEG_INFINITY } else { TIMESTAMP_INFINITY }));
    }
    let oor = || {
        PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, format!("timestamp out of range: \"{}\"", fmt_g(seconds)))
    };
    let lo = 86400.0 * (0 - UNIX_EPOCH_JDATE) as f64;
    let hi = 86400.0 * (TIMESTAMP_END_JULIAN - UNIX_EPOCH_JDATE) as f64;
    if seconds < lo || seconds >= hi {
        return Err(oor());
    }
    let shifted = seconds - f64::from((POSTGRES_EPOCH_JDATE - UNIX_EPOCH_JDATE) * 86400);
    let result = (shifted * USECS_PER_SEC as f64).round_ties_even() as i64;
    if !(MIN_TIMESTAMP..END_TIMESTAMP).contains(&result) {
        return Err(oor());
    }
    Ok(Datum::TimestampTz(result))
}


#[path = "funcs_extract.rs"]
mod extract;
#[path = "funcs_trunc_age.rs"]
mod trunc_age;
#[path = "funcs_zone_overlaps.rs"]
mod zone_overlaps;
#[cfg(test)]
#[path = "funcs_tests.rs"]
mod tests;

use self::extract::{
    date_part_date, extract_date, extract_interval, extract_time, extract_timestamp,
    extract_timestamptz, extract_timetz, interval_part, time_part, timestamp_part,
    timestamptz_part, timetz_part,
};
use self::trunc_age::{
    age_timestamp_now, age_timestamptz_now, interval_trunc, timestamp_age, timestamp_bin,
    timestamp_trunc, timestamptz_age, timestamptz_bin, timestamptz_trunc, timestamptz_trunc_zone,
};
pub(crate) use self::zone_overlaps::interval_zone;
use self::zone_overlaps::{
    bad_zone, overlaps_sql, overlaps_time, overlaps_timestamp, overlaps_timetz, resolve_zone_name,
    timestamp_at_local, timestamp_izone, timestamp_zone, timestamptz_at_local, timestamptz_izone,
    timestamptz_mi_interval_at_zone, timestamptz_pl_interval_at_zone, timestamptz_zone,
    timetz_at_local, timetz_izone, timetz_zone, NamedZone,
};
