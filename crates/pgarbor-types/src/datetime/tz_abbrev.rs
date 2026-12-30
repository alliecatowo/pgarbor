//! Time zone abbreviation table, POSIX/interval/numeric offset helpers, and `TimeZone` error builders.
use super::{lookup_zone_with, region_offset_at_local_in, ZoneSpec};
use crate::context::{IoConfig, IoCtx, TimeZoneSetting, TzAbbrevSet};
use crate::datetime::interval::parse_interval;
use crate::datetime::{DtErr, TZDISP_LIMIT};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

type DtResult<T> = std::result::Result<T, DtErr>;
/// (abbreviation, seconds east of UTC, daylight flag, zone reference or "").
type AbbrevDef = (&'static str, i32, bool, &'static str);

/// Names PG resolves to a zero offset (abbreviations and zero-offset links), compared ASCII case-insensitively.
const ZERO_OFFSET_NAMES: &[&str] = &[
    "utc", "gmt", "z", "zulu", "uct", "universal", "greenwich", "gmt0", "gmt+0", "gmt-0", "etc/utc", "etc/gmt",
    "etc/uct", "etc/zulu", "etc/universal", "etc/greenwich", "etc/gmt0", "etc/gmt+0", "etc/gmt-0",
];

pub(super) fn is_zero_offset_word(name: &str) -> bool {
    ZERO_OFFSET_NAMES.iter().any(|w| w.eq_ignore_ascii_case(name))
}

/// ASCII case-insensitive ordering; both tables are sorted by this order.
pub(super) fn fold_cmp(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

pub(super) fn set_overrides(set: TzAbbrevSet) -> &'static [AbbrevDef] {
    match set {
        TzAbbrevSet::Default => &[],
        TzAbbrevSet::Australia => AUSTRALIA_OVERRIDES,
        TzAbbrevSet::India => INDIA_OVERRIDES,
    }
}

pub(super) fn find_abbrev_in(set: TzAbbrevSet, name: &str) -> Option<AbbrevDef> {
    let overrides = set_overrides(set);
    if let Ok(i) = overrides.binary_search_by(|e| fold_cmp(e.0, name)) {
        return Some(overrides[i]);
    }
    DEFAULT_ABBREVS.binary_search_by(|e| fold_cmp(e.0, name)).ok().map(|i| DEFAULT_ABBREVS[i])
}

#[cfg(test)]
pub(super) fn find_abbrev(name: &str) -> Option<AbbrevDef> {
    find_abbrev_in(TzAbbrevSet::Default, name)
}

/// Seconds east for a time zone abbreviation in `set` (not a zone name). One tied to a zone's
/// history needs the local timestamp it applies to.
pub(crate) fn abbrev_offset_with(set: TzAbbrevSet, word: &str, local_ts: Option<i64>) -> Option<i32> {
    let (_, secs_east, _, zone) = find_abbrev_in(set, word)?;
    if zone.is_empty() {
        return Some(secs_east);
    }
    match lookup_zone_with(set, word).ok()?.ok()? {
        ZoneSpec::Fixed { secs_east, .. } => Some(secs_east),
        ZoneSpec::Region(region) => region_offset_at_local_in(set, &region, local_ts?).ok(),
    }
}

#[cfg(test)]
pub(crate) fn abbrev_offset(word: &str, local_ts: Option<i64>) -> Option<i32> {
    abbrev_offset_with(TzAbbrevSet::Default, word, local_ts)
}

/// `Etc/GMT+3` is UTC-3, so the sign is inverted. Returns seconds east for the `Etc/GMT±n` zones.
pub(super) fn etc_gmt_offset(canon: &str) -> Option<i32> {
    let rest = canon.strip_prefix("Etc/GMT")?;
    let (sign, digits) = match rest.as_bytes().first()? {
        b'+' => (-1, &rest[1..]),
        b'-' => (1, &rest[1..]),
        _ => return None,
    };
    let hours = digits_in(digits.as_bytes(), 1, 2).ok()?;
    Some(sign * hours * 3600)
}

pub(super) fn tz_invalid(value: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"TimeZone\": \"{value}\""))
}

pub(super) fn tz_range_error(value: &str) -> PgError {
    tz_invalid(value).with_detail("UTC timezone offset is out of range.")
}

pub(super) fn fixed_setting_checked(secs_east: i64, value: &str) -> Result<TimeZoneSetting> {
    if secs_east.unsigned_abs() >= u64::from(TZDISP_LIMIT as u32) {
        return Err(tz_range_error(value));
    }
    let secs = secs_east as i32;
    Ok(TimeZoneSetting::Fixed { name: posix_bracket_name(i64::from(secs)), secs_east: secs })
}

/// `interval '...'` setting values (PG `check_timezone`): one quoted literal and nothing after it,
/// read as interval input, ISO-signed.
pub(super) fn interval_setting(value: &str) -> Result<TimeZoneSetting> {
    let inner = value
        .get(8..)
        .unwrap_or("")
        .trim_start()
        .strip_prefix('\'')
        .and_then(|r| r.strip_suffix('\''))
        .filter(|body| !body.contains('\''))
        .ok_or_else(|| tz_invalid(value))?;
    let config = IoConfig::default();
    let interval = parse_interval(inner, &IoCtx::new(crate::registry::builtin_env(), &config))?;
    if interval.months != 0 {
        return Err(tz_invalid(value).with_detail("Cannot specify months in time zone interval."));
    }
    if interval.days != 0 {
        return Err(tz_invalid(value).with_detail("Cannot specify days in time zone interval."));
    }
    fixed_setting_checked(interval.micros / 1_000_000, value)
}

/// strtod-style decimal number (hours) for the numeric GUC form; `None` if the whole string is not one.
pub(super) fn strtod_hours(value: &str) -> Option<f64> {
    if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.' | b'e' | b'E')) {
        return None;
    }
    value.parse::<f64>().ok()
}

/// POSIX TZ offset text: optional alphabetic std name (3+ letters), optional sign, `hh[:mm[:ss]]`.
/// Returns seconds EAST (POSIX sign: `+` is west, no sign after a name is west too, `-` is east).
pub(super) fn posix_east_seconds(value: &str) -> Option<i64> {
    let alpha = value.bytes().take_while(|c| c.is_ascii_alphabetic()).count();
    if alpha == 1 || alpha == 2 {
        return None;
    }
    let rest = &value[alpha..];
    let (neg, digits, signed) = match rest.as_bytes().first() {
        Some(b'+') => (false, &rest[1..], true),
        Some(b'-') => (true, &rest[1..], true),
        _ => (false, rest, false),
    };
    if alpha == 0 && !signed {
        return None;
    }
    let (h, m, s) = split_hms(digits.as_bytes()).ok()?;
    let total = i64::from(h) * 3600 + i64::from(m) * 60 + i64::from(s);
    Some(if neg { total } else { -total })
}

/// `hh`, `h`, `hhmm`, `hhmmss`, or `h[h]:mm[:ss]` (PG DecodeTimezone digit forms). Returns (h, m, s).
fn split_hms(b: &[u8]) -> DtResult<(i32, i32, i32)> {
    if let Some(c1) = b.iter().position(|&c| c == b':') {
        let h = digits_in(&b[..c1], 1, 2)?;
        let rest = &b[c1 + 1..];
        let (m, s) = match rest.iter().position(|&c| c == b':') {
            Some(c2) => (digits_in(&rest[..c2], 2, 2)?, digits_in(&rest[c2 + 1..], 2, 2)?),
            None => (digits_in(rest, 2, 2)?, 0),
        };
        return Ok((h, m, s));
    }
    match b.len() {
        1 | 2 => Ok((digits_in(b, 1, 2)?, 0, 0)),
        4 => Ok((digits_in(&b[..2], 2, 2)?, digits_in(&b[2..], 2, 2)?, 0)),
        6 => Ok((digits_in(&b[..2], 2, 2)?, digits_in(&b[2..4], 2, 2)?, digits_in(&b[4..], 2, 2)?)),
        _ => Err(DtErr::BadFormat),
    }
}

fn digits_in(b: &[u8], min: usize, max: usize) -> DtResult<i32> {
    if b.len() < min || b.len() > max || !b.iter().all(u8::is_ascii_digit) {
        return Err(DtErr::BadFormat);
    }
    Ok(b.iter().fold(0i32, |acc, &c| acc * 10 + i32::from(c - b'0')))
}

/// Datetime numeric zone `[+-]hh[:mm[:ss]]` (ISO sign) → seconds east.
pub(super) fn numeric_offset(s: &str) -> DtResult<i32> {
    match s.as_bytes().first() {
        Some(b'+') => signed_hms(&s[1..], false),
        Some(b'-') => signed_hms(&s[1..], true),
        _ => Err(DtErr::BadFormat),
    }
}

/// Digits after the sign → seconds east, with PG's displacement limits (`TzDispOverflow`).
fn signed_hms(body: &str, neg: bool) -> DtResult<i32> {
    let (h, m, s) = split_hms(body.as_bytes())?;
    if m >= 60 || s >= 60 {
        return Err(DtErr::TzDispOverflow);
    }
    let total = h * 3600 + m * 60 + s;
    if total >= TZDISP_LIMIT {
        return Err(DtErr::TzDispOverflow);
    }
    Ok(if neg { -total } else { total })
}

/// `hh[:mm[:ss]]` for an absolute offset, as PG's pg_tzset_offset prints it (minutes/seconds only when nonzero).
fn hms_text(abs: u64) -> String {
    let mut s = format!("{:02}", abs / 3600);
    let rem = abs % 3600;
    if rem != 0 {
        s.push_str(&format!(":{:02}", rem / 60));
        if !rem.is_multiple_of(60) {
            s.push_str(&format!(":{:02}", rem % 60));
        }
    }
    s
}

fn east_sign(secs_east: i64) -> char {
    if secs_east < 0 {
        '-'
    } else {
        '+'
    }
}

/// PG's POSIX-bracket name for a fixed offset (`pg_tzset_offset`): `-28800` → `<-08>+08`, `19800` → `<+05:30>-05:30`.
fn posix_bracket_name(secs_east: i64) -> String {
    let sign = east_sign(secs_east);
    let other = if sign == '-' { '+' } else { '-' };
    let digits = hms_text(secs_east.unsigned_abs());
    format!("<{sign}{digits}>{other}{digits}")
}

/// Abbreviation PG prints for a numeric zone: the bracket content, e.g. `-08`, `+05:30`.
pub(super) fn abbrev_text(secs_east: i64) -> String {
    format!("{}{}", east_sign(secs_east), hms_text(secs_east.unsigned_abs()))
}

/// PG 18.7 `src/timezone/tznames/Australia` overrides (sorted case-insensitively by `fold_cmp`).
pub(super) const AUSTRALIA_OVERRIDES: &[AbbrevDef] = &[
    ("CST", 34200, false, ""),
    ("EAST", 36000, false, ""),
    ("EST", 36000, false, ""),
    ("SAST", 34200, false, ""),
    ("SAT", 34200, false, ""),
    ("WST", 28800, false, ""),
];

/// PG 18.7 `src/timezone/tznames/India` overrides (sorted case-insensitively by `fold_cmp`).
pub(super) const INDIA_OVERRIDES: &[AbbrevDef] = &[
    ("IST", 19800, false, ""),
];

/// PG 18.7 "Default" abbreviation set (`src/timezone/tznames/Default`), sorted case-insensitively.
/// Fields: abbreviation, seconds EAST of UTC, daylight flag, zone reference (non-empty = the abbreviation
/// maps through that IANA zone's history, which PGArbor cannot evaluate: 0A000).
pub(super) const DEFAULT_ABBREVS: &[AbbrevDef] = &[
    ("ACDT", 37800, true, ""),
    ("ACSST", 37800, true, ""),
    ("ACST", 34200, false, ""),
    ("ACT", -18000, false, ""),
    ("ACWST", 31500, false, ""),
    ("ADT", -10800, true, ""),
    ("AEDT", 39600, true, ""),
    ("AESST", 39600, true, ""),
    ("AEST", 36000, false, ""),
    ("AFT", 16200, false, ""),
    ("AKDT", -28800, true, ""),
    ("AKST", -32400, false, ""),
    ("ALMST", 25200, true, ""),
    ("ALMT", 21600, false, ""),
    ("AMST", 0, false, "Asia/Yerevan"),
    ("AMT", -14400, false, ""),
    ("ANAST", 0, false, "Asia/Anadyr"),
    ("ANAT", 0, false, "Asia/Anadyr"),
    ("ARST", 0, false, "America/Argentina/Buenos_Aires"),
    ("ART", 0, false, "America/Argentina/Buenos_Aires"),
    ("AST", -14400, false, ""),
    ("AWSST", 32400, true, ""),
    ("AWST", 28800, false, ""),
    ("AZOST", 0, true, ""),
    ("AZOT", -3600, false, ""),
    ("AZST", 0, false, "Asia/Baku"),
    ("AZT", 0, false, "Asia/Baku"),
    ("BDST", 7200, true, ""),
    ("BDT", 21600, false, ""),
    ("BNT", 28800, false, ""),
    ("BORT", 28800, false, ""),
    ("BOT", -14400, false, ""),
    ("BRA", -10800, false, ""),
    ("BRST", -7200, true, ""),
    ("BRT", -10800, false, ""),
    ("BST", 3600, true, ""),
    ("BTT", 21600, false, ""),
    ("CADT", 37800, true, ""),
    ("CAST", 34200, false, ""),
    ("CCT", 28800, false, ""),
    ("CDT", -18000, true, ""),
    ("CEST", 7200, true, ""),
    ("CET", 3600, false, ""),
    ("CETDST", 7200, true, ""),
    ("CHADT", 49500, true, ""),
    ("CHAST", 45900, false, ""),
    ("CHUT", 36000, false, ""),
    ("CKT", 0, false, "Pacific/Rarotonga"),
    ("CLST", -10800, true, ""),
    ("CLT", 0, false, "America/Santiago"),
    ("COT", -18000, false, ""),
    ("CST", -21600, false, ""),
    ("CXT", 25200, false, ""),
    ("DAVT", 0, false, "Antarctica/Davis"),
    ("DDUT", 36000, false, ""),
    ("EASST", 0, false, "Pacific/Easter"),
    ("EAST", 0, false, "Pacific/Easter"),
    ("EAT", 10800, false, ""),
    ("EDT", -14400, true, ""),
    ("EEST", 10800, true, ""),
    ("EET", 7200, false, ""),
    ("EETDST", 10800, true, ""),
    ("EGST", 0, true, ""),
    ("EGT", -3600, false, ""),
    ("EST", -18000, false, ""),
    ("FET", 10800, false, ""),
    ("FJST", 46800, true, ""),
    ("FJT", 43200, false, ""),
    ("FKST", 0, false, "Atlantic/Stanley"),
    ("FKT", 0, false, "Atlantic/Stanley"),
    ("FNST", -3600, true, ""),
    ("FNT", -7200, false, ""),
    ("GALT", -21600, false, ""),
    ("GAMT", -32400, false, ""),
    ("GEST", 0, false, "Asia/Tbilisi"),
    ("GET", 0, false, "Asia/Tbilisi"),
    ("GFT", -10800, false, ""),
    ("GILT", 43200, false, ""),
    ("GMT", 0, false, ""),
    ("GYT", 0, false, "America/Guyana"),
    ("HKT", 28800, false, ""),
    ("HST", -36000, false, ""),
    ("ICT", 25200, false, ""),
    ("IDT", 10800, true, ""),
    ("IOT", 0, false, "Indian/Chagos"),
    ("IRKST", 0, false, "Asia/Irkutsk"),
    ("IRKT", 0, false, "Asia/Irkutsk"),
    ("IRT", 12600, false, ""),
    ("IST", 7200, false, ""),
    ("JAYT", 32400, false, ""),
    ("JST", 32400, false, ""),
    ("KDT", 36000, true, ""),
    ("KGST", 21600, true, ""),
    ("KGT", 0, false, "Asia/Bishkek"),
    ("KOST", 0, false, "Pacific/Kosrae"),
    ("KRAST", 0, false, "Asia/Krasnoyarsk"),
    ("KRAT", 0, false, "Asia/Krasnoyarsk"),
    ("KST", 32400, false, ""),
    ("LHDT", 0, false, "Australia/Lord_Howe"),
    ("LHST", 37800, false, ""),
    ("LIGT", 36000, false, ""),
    ("LINT", 0, false, "Pacific/Kiritimati"),
    ("LKT", 0, false, "Asia/Colombo"),
    ("MAGST", 0, false, "Asia/Magadan"),
    ("MAGT", 0, false, "Asia/Magadan"),
    ("MART", -34200, false, ""),
    ("MAWT", 0, false, "Antarctica/Mawson"),
    ("MDT", -21600, true, ""),
    ("MEST", 7200, true, ""),
    ("MESZ", 7200, true, ""),
    ("MET", 3600, false, ""),
    ("METDST", 7200, true, ""),
    ("MEZ", 3600, false, ""),
    ("MHT", 43200, false, ""),
    ("MMT", 23400, false, ""),
    ("MPT", 36000, false, ""),
    ("MSD", 14400, true, ""),
    ("MSK", 0, false, "Europe/Moscow"),
    ("MST", -25200, false, ""),
    ("MUST", 18000, true, ""),
    ("MUT", 14400, false, ""),
    ("MVT", 18000, false, ""),
    ("MYT", 28800, false, ""),
    ("NDT", -9000, true, ""),
    ("NFT", -12600, false, ""),
    ("NOVST", 0, false, "Asia/Novosibirsk"),
    ("NOVT", 0, false, "Asia/Novosibirsk"),
    ("NPT", 20700, false, ""),
    ("NST", -12600, false, ""),
    ("NUT", 0, false, "Pacific/Niue"),
    ("NZDT", 46800, true, ""),
    ("NZST", 43200, false, ""),
    ("NZT", 43200, false, ""),
    ("OMSST", 0, false, "Asia/Omsk"),
    ("OMST", 0, false, "Asia/Omsk"),
    ("PDT", -25200, true, ""),
    ("PET", -18000, false, ""),
    ("PETST", 0, false, "Asia/Kamchatka"),
    ("PETT", 0, false, "Asia/Kamchatka"),
    ("PGT", 36000, false, ""),
    ("PHT", 28800, false, ""),
    ("PKST", 21600, true, ""),
    ("PKT", 18000, false, ""),
    ("PMDT", -7200, true, ""),
    ("PMST", -10800, false, ""),
    ("PONT", 39600, false, ""),
    ("PST", -28800, false, ""),
    ("PWT", 32400, false, ""),
    ("PYST", -10800, true, ""),
    ("PYT", 0, false, "America/Asuncion"),
    ("RET", 14400, false, ""),
    ("SADT", 37800, true, ""),
    ("SAST", 7200, false, ""),
    ("SCT", 14400, false, ""),
    ("SGT", 0, false, "Asia/Singapore"),
    ("TAHT", -36000, false, ""),
    ("TFT", 18000, false, ""),
    ("TJT", 18000, false, ""),
    ("TKT", 0, false, "Pacific/Fakaofo"),
    ("TMT", 0, false, "Asia/Ashgabat"),
    ("TOT", 46800, false, ""),
    ("TRUT", 36000, false, ""),
    ("TVT", 43200, false, ""),
    ("UCT", 0, false, ""),
    ("ULAST", 32400, true, ""),
    ("ULAT", 0, false, "Asia/Ulaanbaatar"),
    ("UT", 0, false, ""),
    ("UTC", 0, false, ""),
    ("UYST", -7200, true, ""),
    ("UYT", -10800, false, ""),
    ("UZST", 21600, true, ""),
    ("UZT", 18000, false, ""),
    ("VET", 0, false, "America/Caracas"),
    ("VLAST", 0, false, "Asia/Vladivostok"),
    ("VLAT", 0, false, "Asia/Vladivostok"),
    ("VOLT", 0, false, "Europe/Volgograd"),
    ("VUT", 39600, false, ""),
    ("WADT", 28800, true, ""),
    ("WAKT", 43200, false, ""),
    ("WAST", 25200, false, ""),
    ("WAT", 3600, false, ""),
    ("WDT", 32400, true, ""),
    ("WET", 0, false, ""),
    ("WETDST", 3600, true, ""),
    ("WFT", 43200, false, ""),
    ("WGST", -7200, true, ""),
    ("WGT", -10800, false, ""),
    ("XJT", 21600, false, ""),
    ("YAKST", 0, false, "Asia/Yakutsk"),
    ("YAKT", 0, false, "Asia/Yakutsk"),
    ("YAPT", 36000, false, ""),
    ("YEKST", 21600, true, ""),
    ("YEKT", 0, false, "Asia/Yekaterinburg"),
    ("Z", 0, false, ""),
    ("ZULU", 0, false, ""),
];
