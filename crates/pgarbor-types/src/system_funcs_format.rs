//! Formatting and parsing helpers for `system_funcs`: `pg_size_pretty`, `pg_size_bytes`,
//! `timeofday`, and `parse_ident`.
use super::{bool_at, int8_at, numeric_at, text_at};
use crate::array::Array;
use crate::context::{FuncCtx, TimeZoneSetting};
use crate::datum::Datum;
use crate::numeric::arith;
use crate::numeric::io as numeric_io;
use crate::numeric::Numeric;
use crate::oids;
use bigdecimal::{RoundingMode, ToPrimitive};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

// ---------------------------------------------------------------------------------------------
// pg_size_pretty / pg_size_bytes (PG `dbsize.c`)
// ---------------------------------------------------------------------------------------------

struct SizeUnit {
    name: &'static str,
    limit: i64,
    round: bool,
    unitbits: u32,
}

/// `size_pretty_units`: all units are powers of 2; the last unit (PB) is always used when reached.
const SIZE_UNITS: [SizeUnit; 6] = [
    SizeUnit { name: "bytes", limit: 10 * 1024, round: false, unitbits: 0 },
    SizeUnit { name: "kB", limit: 20 * 1024 - 1, round: true, unitbits: 10 },
    SizeUnit { name: "MB", limit: 20 * 1024 - 1, round: true, unitbits: 20 },
    SizeUnit { name: "GB", limit: 20 * 1024 - 1, round: true, unitbits: 30 },
    SizeUnit { name: "TB", limit: 20 * 1024 - 1, round: true, unitbits: 40 },
    SizeUnit { name: "PB", limit: 20 * 1024 - 1, round: true, unitbits: 50 },
];

/// Shift (in bits) between two adjacent units, as PG computes it: one bit less when the larger unit
/// rounds, one bit more when the smaller unit rounds.
fn shift_between(cur: &SizeUnit, next: &SizeUnit) -> u32 {
    let bits = next.unitbits as i32 - cur.unitbits as i32 - next.round as i32 + cur.round as i32;
    bits.max(0) as u32
}

/// PG `half_rounded(x)`: `(x + sign(x)) / 2` with C truncating division.
fn half_rounded_i64(x: i64) -> i64 {
    let adj = if x < 0 { x.wrapping_sub(1) } else { x.wrapping_add(1) };
    adj / 2
}

pub(super) fn size_pretty_int8_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let mut size = int8_at(args, 0)?;
    let last = SIZE_UNITS.len() - 1;
    for i in 0..last {
        let unit = &SIZE_UNITS[i];
        if size.unsigned_abs() < unit.limit as u64 {
            return Ok(Datum::Text(format_int8_size(size, unit)));
        }
        size /= 1i64 << shift_between(unit, &SIZE_UNITS[i + 1]);
    }
    Ok(Datum::Text(format_int8_size(size, &SIZE_UNITS[last])))
}

fn format_int8_size(size: i64, unit: &SizeUnit) -> String {
    let size = if unit.round { half_rounded_i64(size) } else { size };
    format!("{} {}", size, unit.name)
}

fn half_rounded_numeric(n: &Numeric) -> Result<Numeric> {
    let one = Numeric::from_i64(1);
    let adjusted = if n.pg_cmp(&Numeric::from_i64(0)) != Ordering::Less {
        arith::add(n, &one)?
    } else {
        arith::sub(n, &one)?
    };
    arith::div_trunc(&adjusted, &Numeric::from_i64(2))
}

/// `pg_size_pretty(numeric)`: the same unit ladder, using numeric arithmetic and numeric output.
pub(super) fn size_pretty_numeric_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let mut size = numeric_at(args, 0)?.clone();
    let last = SIZE_UNITS.len() - 1;
    for i in 0..last {
        let unit = &SIZE_UNITS[i];
        let abs = arith::abs(&size)?;
        if abs.pg_cmp(&Numeric::from_i64(unit.limit)) == Ordering::Less {
            return Ok(Datum::Text(format_numeric_size(size, unit)?));
        }
        let divisor = Numeric::from_i64(1i64 << shift_between(unit, &SIZE_UNITS[i + 1]));
        size = arith::div_trunc(&size, &divisor)?;
    }
    Ok(Datum::Text(format_numeric_size(size, &SIZE_UNITS[last])?))
}

fn format_numeric_size(size: Numeric, unit: &SizeUnit) -> Result<String> {
    let size = if unit.round { half_rounded_numeric(&size)? } else { size };
    Ok(format!("{} {}", numeric_io::format_numeric(&size)?, unit.name))
}

fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn invalid_size(arg: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid size: \"{arg}\""))
}

/// PG `numeric_int8`: round half away from zero, then range-check.
fn numeric_to_int8(n: &Numeric) -> Result<i64> {
    match n {
        Numeric::NaN => Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot convert NaN to bigint")),
        Numeric::PosInf | Numeric::NegInf => {
            Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot convert infinity to bigint"))
        }
        Numeric::Finite(d) => {
            let rounded = d.with_scale_round(0, RoundingMode::HalfUp);
            rounded
                .to_i64()
                .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
        }
    }
}

/// `pg_size_bytes(text)`: parse `<number> [unit]` into bytes, following PG's scanner exactly.
pub(super) fn size_bytes_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let text = text_at(args, 0)?;
    let bytes = text.as_bytes();
    let n = bytes.len();

    // Part 0: leading whitespace.
    let mut start = 0;
    while start < n && is_c_space(bytes[start]) {
        start += 1;
    }

    // Parts 1-3: sign, digits, optional '.' and fraction. The '.' is consumed even without digits.
    let mut end = start;
    if end < n && (bytes[end] == b'-' || bytes[end] == b'+') {
        end += 1;
    }
    let mut have_digits = false;
    if end < n && bytes[end].is_ascii_digit() {
        have_digits = true;
        while end < n && bytes[end].is_ascii_digit() {
            end += 1;
        }
    }
    if end < n && bytes[end] == b'.' {
        end += 1;
        if end < n && bytes[end].is_ascii_digit() {
            have_digits = true;
            while end < n && bytes[end].is_ascii_digit() {
                end += 1;
            }
        }
    }
    if !have_digits {
        return Err(invalid_size(text));
    }

    // Part 4: optional exponent, consumed only when strtol(3) would convert digits after it.
    if end < n && (bytes[end] == b'e' || bytes[end] == b'E') {
        let mut q = end + 1;
        while q < n && is_c_space(bytes[q]) {
            q += 1;
        }
        if q < n && (bytes[q] == b'-' || bytes[q] == b'+') {
            q += 1;
        }
        let digits_start = q;
        while q < n && bytes[q].is_ascii_digit() {
            q += 1;
        }
        if q > digits_start {
            end = q;
        }
    }

    // The number text ends on an ASCII byte boundary, so these slices are on char boundaries.
    let mut num = numeric_io::parse_numeric(&text[start..end])?;

    // Optional unit, after whitespace.
    let mut rest = end;
    while rest < n && is_c_space(bytes[rest]) {
        rest += 1;
    }
    if rest < n {
        let unit_text = text[rest..].trim_end_matches(|c: char| c.is_ascii() && is_c_space(c as u8));
        let idx = SIZE_UNITS
            .iter()
            .position(|u| u.name.eq_ignore_ascii_case(unit_text))
            .or_else(|| unit_text.eq_ignore_ascii_case("B").then_some(0));
        let Some(idx) = idx else {
            return Err(invalid_size(text)
                .with_detail(format!("Invalid size unit: \"{unit_text}\"."))
                .with_hint("Valid units are \"bytes\", \"B\", \"kB\", \"MB\", \"GB\", \"TB\", and \"PB\"."));
        };
        let bits = SIZE_UNITS[idx].unitbits;
        if bits > 0 {
            num = arith::mul(&Numeric::from_i64(1i64 << bits), &num)?;
        }
    }

    Ok(Datum::Int8(numeric_to_int8(&num)?))
}

// ---------------------------------------------------------------------------------------------
// timeofday
// ---------------------------------------------------------------------------------------------

/// Days since 1970-01-01 → (year, month 1..=12, day 1..=31). Civil-calendar conversion (proleptic
/// Gregorian), written from the standard days-to-date algorithm.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

const USECS_PER_DAY: i64 = 86_400_000_000;
/// Days from 1970-01-01 to 2000-01-01.
const DAYS_1970_TO_2000: i64 = 10_957;

/// `timeofday()`: `Thu Feb 29 13:01:02.500000 2024 UTC` in the session time zone.
pub(super) fn timeofday_sql(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

    let (offset_secs, zone) = match &ctx.io.time_zone {
        TimeZoneSetting::Utc => (0i64, "UTC".to_string()),
        TimeZoneSetting::Fixed { name, secs_east } => (i64::from(*secs_east), name.clone()),
        TimeZoneSetting::Named(_) => {
            let now = ctx.session.clock_timestamp();
            let east = crate::datetime::tz::offset_at_utc(&ctx.io.time_zone, now)?;
            (i64::from(east), crate::datetime::tz::abbrev_at_utc(&ctx.io.time_zone, now)?)
        }
    };
    // Timestamps are µs since 2000-01-01 (UTC); shift to local wall-clock time.
    let local = ctx.session.clock_timestamp().saturating_add(offset_secs.saturating_mul(1_000_000));
    let days_2000 = local.div_euclid(USECS_PER_DAY);
    let rem = local.rem_euclid(USECS_PER_DAY);
    let days_1970 = days_2000 + DAYS_1970_TO_2000;
    let (year, month, day) = civil_from_days(days_1970);
    // 1970-01-01 was a Thursday (index 4 with Sunday = 0).
    let wday = (days_1970 + 4).rem_euclid(7) as usize;
    let hh = rem / 3_600_000_000;
    let mi = (rem / 60_000_000) % 60;
    let ss = (rem / 1_000_000) % 60;
    let us = rem % 1_000_000;
    let dow = DAYS.get(wday).copied().unwrap_or("???");
    let mon = MONTHS.get((month - 1) as usize).copied().unwrap_or("???");
    Ok(Datum::Text(format!(
        "{dow} {mon} {day:02} {hh:02}:{mi:02}:{ss:02}.{us:06} {year} {zone}"
    )))
}

// ---------------------------------------------------------------------------------------------
// parse_ident (PG `utils/adt/misc.c`)
// ---------------------------------------------------------------------------------------------

fn scanner_isspace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_cont(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit() || b == b'$'
}

fn ident_error(text: &str, detail: Option<&str>) -> PgError {
    let e = PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("string is not a valid identifier: \"{text}\""),
    );
    match detail {
        Some(d) => e.with_detail(d),
        None => e,
    }
}

/// Split a possibly qualified identifier into its parts (`"Foo".bar` → `["Foo", "bar"]`).
pub(super) fn parse_ident_parts(text: &str, strict: bool) -> Result<Vec<String>> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut pos = 0;
    let mut parts: Vec<String> = Vec::new();
    let mut after_dot = false;

    while pos < n && scanner_isspace(bytes[pos]) {
        pos += 1;
    }

    loop {
        let mut missing_ident = true;
        if pos < n && bytes[pos] == b'"' {
            // Quoted identifier; a doubled quote stands for one quote character.
            let mut out: Vec<u8> = Vec::new();
            let mut p = pos + 1;
            loop {
                if p >= n {
                    return Err(ident_error(text, Some("String has unclosed double quotes.")));
                }
                if bytes[p] == b'"' {
                    if p + 1 < n && bytes[p + 1] == b'"' {
                        out.push(b'"');
                        p += 2;
                        continue;
                    }
                    break;
                }
                out.push(bytes[p]);
                p += 1;
            }
            pos = p + 1;
            if out.is_empty() {
                return Err(ident_error(text, Some("Quoted identifier must not be empty.")));
            }
            parts.push(String::from_utf8(out).map_err(|_| PgError::internal("identifier is not UTF-8"))?);
            missing_ident = false;
        } else if pos < n && is_ident_start(bytes[pos]) {
            // Unquoted identifier: folded to lower case (ASCII only; multibyte characters unchanged).
            let start = pos;
            pos += 1;
            while pos < n && is_ident_cont(bytes[pos]) {
                pos += 1;
            }
            let mut part = bytes[start..pos].to_vec();
            part.make_ascii_lowercase();
            parts.push(String::from_utf8(part).map_err(|_| PgError::internal("identifier is not UTF-8"))?);
            missing_ident = false;
        }

        if missing_ident {
            if pos < n && bytes[pos] == b'.' {
                return Err(ident_error(text, Some("No valid identifier before \".\".")));
            } else if after_dot {
                return Err(ident_error(text, Some("No valid identifier after \".\".")));
            }
            return Err(ident_error(text, None));
        }

        while pos < n && scanner_isspace(bytes[pos]) {
            pos += 1;
        }
        if pos < n && bytes[pos] == b'.' {
            after_dot = true;
            pos += 1;
            while pos < n && scanner_isspace(bytes[pos]) {
                pos += 1;
            }
        } else if pos >= n {
            break;
        } else {
            if strict {
                return Err(ident_error(text, None));
            }
            break;
        }
    }
    Ok(parts)
}

/// `parse_ident(text, strict bool)` → `text[]`.
pub(super) fn parse_ident_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let parts = parse_ident_parts(text_at(args, 0)?, bool_at(args, 1)?)?;
    let items = parts.into_iter().map(Datum::Text).collect();
    Ok(Datum::array(Array::from_vec(oids::TEXT, items)))
}
