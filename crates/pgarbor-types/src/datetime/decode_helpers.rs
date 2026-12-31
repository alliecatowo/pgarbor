//! Keyword table (`datetktbl[]`) and C-style numeric/time helpers for `datetime::decode`.
use super::super::calendar::{j2date, timestamp2tm, tm2timestamp_unchecked};
use super::super::tz::{classify_abbrev, lookup_zone_in_set, offset_at_utc, ZoneSpec};
use super::super::{Tm, USECS_PER_DAY, USECS_PER_HOUR, USECS_PER_MINUTE, USECS_PER_SEC};
use super::{bad_format, E, R};
use crate::context::{IoCtx, TimeZoneSetting, TzAbbrevSet};
use pgarbor_common::PgError;

// ---------------------------------------------------------------------------------------------
// Keyword table (PG `datetktbl[]`) and zone classification
// ---------------------------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mer {
    Am,
    Pm,
    Hr24,
}

/// "Prefix type" remembered between fields (PG `ptype`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ptype {
    None,
    Julian,
    Time,
    /// Any other unit keyword (`d`, `h`, `y`, ...): accepted by the table but never usable.
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Resv {
    Late,
    Early,
    Zulu,
    Epoch,
    Now,
    Today,
    Tomorrow,
    Yesterday,
}

pub(super) enum Kw {
    Reserv(Resv),
    Month(i32),
    AdBc(bool),
    AmPm(Mer),
    Dow(i32),
    Units(Ptype),
    IsoTime,
    DtzMod,
    Ignore,
    /// Fixed-offset zone, seconds EAST.
    Tz(i32),
    /// Zone that needs tz rules we do not ship.
    Region(String),
    Unknown,
}

/// PG `DecodeSpecial`: lookup in `datetktbl[]` (token already lower-cased).
pub(super) fn decode_special(tok: &str) -> Option<Kw> {
    let m = |n: i32| Some(Kw::Month(n));
    let d = |n: i32| Some(Kw::Dow(n));
    match tok {
        "+infinity" | "infinity" => Some(Kw::Reserv(Resv::Late)),
        "-infinity" => Some(Kw::Reserv(Resv::Early)),
        "ad" => Some(Kw::AdBc(false)),
        "bc" => Some(Kw::AdBc(true)),
        "allballs" => Some(Kw::Reserv(Resv::Zulu)),
        "am" => Some(Kw::AmPm(Mer::Am)),
        "pm" => Some(Kw::AmPm(Mer::Pm)),
        "at" | "on" => Some(Kw::Ignore),
        "dst" => Some(Kw::DtzMod),
        "epoch" => Some(Kw::Reserv(Resv::Epoch)),
        "now" => Some(Kw::Reserv(Resv::Now)),
        "today" => Some(Kw::Reserv(Resv::Today)),
        "tomorrow" => Some(Kw::Reserv(Resv::Tomorrow)),
        "yesterday" => Some(Kw::Reserv(Resv::Yesterday)),
        "t" => Some(Kw::IsoTime),
        "j" | "jd" | "julian" => Some(Kw::Units(Ptype::Julian)),
        "d" | "dow" | "doy" | "h" | "isodow" | "isoyear" | "m" | "mm" | "s" | "y" => Some(Kw::Units(Ptype::Other)),
        "jan" | "january" => m(1),
        "feb" | "february" => m(2),
        "mar" | "march" => m(3),
        "apr" | "april" => m(4),
        "may" => m(5),
        "jun" | "june" => m(6),
        "jul" | "july" => m(7),
        "aug" | "august" => m(8),
        "sep" | "sept" | "september" => m(9),
        "oct" | "october" => m(10),
        "nov" | "november" => m(11),
        "dec" | "december" => m(12),
        "sun" | "sunday" => d(0),
        "mon" | "monday" => d(1),
        "tue" | "tues" | "tuesday" => d(2),
        "wed" | "weds" | "wednesday" => d(3),
        "thu" | "thur" | "thurs" | "thursday" => d(4),
        "fri" | "friday" => d(5),
        "sat" | "saturday" => d(6),
        _ => None,
    }
}

/// Timezone abbreviations take precedence over built-in tokens (PG 18.7 `datetime.c:1323-1329`,
/// e.g. `SAT` is `+09:30` under `Australia` rather than Saturday), then `decode_special`, then full
/// zone/POSIX lookup. A word that is neither is `Kw::Unknown` (PG: `pg_tzset` failed -> BAD_FORMAT).
pub(super) fn classify(setting: &TimeZoneSetting, abbrev_set: TzAbbrevSet, text: &str) -> R<Kw> {
    if let Some(spec) = classify_abbrev(setting, abbrev_set, text)? {
        return Ok(match spec {
            ZoneSpec::Fixed { secs_east, .. } => Kw::Tz(secs_east),
            ZoneSpec::Region(n) => Kw::Region(n),
        });
    }
    if let Some(k) = decode_special(text) {
        return Ok(k);
    }
    match lookup_zone_in_set(setting, abbrev_set, text)? {
        Ok(ZoneSpec::Fixed { secs_east, .. }) => Ok(Kw::Tz(secs_east)),
        Ok(ZoneSpec::Region(n)) => Ok(Kw::Region(n)),
        Err(_) => Ok(Kw::Unknown),
    }
}

// ---------------------------------------------------------------------------------------------
// C-library style helpers
// ---------------------------------------------------------------------------------------------
pub(super) fn at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

/// `strtol` core: (value, bytes consumed). Consumed 0 means no conversion (endptr == str).
fn strto(b: &[u8]) -> (i128, usize) {
    let mut i = 0;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let ds = i;
    let mut acc: i128 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        if acc < (1i128 << 100) {
            acc = acc * 10 + (b[i] - b'0') as i128;
        }
        i += 1;
    }
    if i == ds {
        return (0, 0);
    }
    (if neg { -acc } else { acc }, i)
}

/// PG `strtoint`: (value, consumed, out_of_range).
pub(super) fn strtoint(b: &[u8]) -> (i32, usize, bool) {
    let (v, n) = strto(b);
    if v > i32::MAX as i128 {
        (i32::MAX, n, true)
    } else if v < i32::MIN as i128 {
        (i32::MIN, n, true)
    } else {
        (v as i32, n, false)
    }
}

pub(super) fn strtoi64(b: &[u8]) -> (i64, usize, bool) {
    let (v, n) = strto(b);
    if v > i64::MAX as i128 {
        (i64::MAX, n, true)
    } else if v < i64::MIN as i128 {
        (i64::MIN, n, true)
    } else {
        (v as i64, n, false)
    }
}

/// `atoi` on an all-digit string (wraps like a C cast on absurd lengths).
pub(super) fn atoi(s: &str) -> i32 {
    s.bytes().filter(u8::is_ascii_digit).fold(0i32, |a, c| a.wrapping_mul(10).wrapping_add((c - b'0') as i32))
}

/// PG `ParseFraction`: `cp` starts at the '.'; returns the value in 0..1.
pub(super) fn parse_fraction(cp: &str) -> R<f64> {
    let rest = cp.get(1..).unwrap_or("");
    if rest.is_empty() {
        return Ok(0.0);
    }
    if !rest.bytes().all(|c| c.is_ascii_digit()) {
        return bad_format();
    }
    match format!("0.{rest}").parse::<f64>() {
        Ok(v) => Ok(v),
        Err(_) => bad_format(),
    }
}

/// PG `ParseFractionalSecond`: fraction -> integer microseconds (`rint`).
pub(super) fn parse_fractional_second(cp: &str) -> R<i32> {
    let frac = parse_fraction(cp)?;
    Ok((frac * 1_000_000.0).round_ties_even() as i32)
}

/// PG `dt2time`.
pub(super) fn dt2time(mut t: i64) -> (i32, i32, i32, i32) {
    let hour = t / USECS_PER_HOUR;
    t -= hour * USECS_PER_HOUR;
    let min = t / USECS_PER_MINUTE;
    t -= min * USECS_PER_MINUTE;
    let sec = t / USECS_PER_SEC;
    let fsec = t - sec * USECS_PER_SEC;
    (hour as i32, min as i32, sec as i32, fsec as i32)
}

/// PG `time_overflows`.
pub(super) fn time_overflows(hour: i32, min: i32, sec: i32, fsec: i32) -> bool {
    if !(0..=24).contains(&hour) || !(0..60).contains(&min) || !(0..=60).contains(&sec) || !(0..=1_000_000).contains(&fsec)
    {
        return true;
    }
    let total = (((hour as i64 * 60 + min as i64) * 60 + sec as i64) * USECS_PER_SEC) + fsec as i64;
    total > USECS_PER_DAY
}

/// The wall-clock reading of `tm` as a timestamp without time zone.
pub(super) fn local_micros(tm: &Tm) -> R<i64> {
    // Fractional seconds do not move the zone offset; the range check does not apply (see the callee).
    let mut naive = *tm;
    naive.fsec = 0;
    Ok(tm2timestamp_unchecked(&naive)?)
}

/// Current transaction time as local broken-down time plus the session zone (seconds WEST).
pub(super) fn local_now(ctx: &IoCtx) -> R<(Tm, i32)> {
    let now = match ctx.now {
        Some(n) => n,
        None => {
            return Err(E::Eng(PgError::unimplemented(
                "TYP-23",
                "now/today/tomorrow/yesterday datetime input without a transaction timestamp",
            )))
        }
    };
    let east = offset_at_utc(&ctx.config.time_zone, now)?;
    let tm = timestamp2tm(now, Some(-east))?;
    Ok((tm, -east))
}

pub(super) fn set_ymd(tm: &mut Tm, jd: i32) {
    let (y, m, d) = j2date(jd);
    tm.year = y;
    tm.mon = m;
    tm.mday = d;
}
