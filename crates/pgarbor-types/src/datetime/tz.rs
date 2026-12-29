//! Time zones: the `TimeZone` setting, zone names/abbreviations in input and `AT TIME ZONE`,
//! offsets for timestamptz I/O (TYPE-06). Lease TYP-25.
//!
//! Scope (v1): UTC-family names, fixed offsets, POSIX-style `UTC+3`, and the PG "Default" abbreviation
//! set (`src/timezone/tznames/Default`: e.g. `pst` -08 / `pdt` -07 (dst) / `est` -05 / `edt` -04 /
//! `cst` -06 / `cdt` -05 / `mst` -07 / `mdt` -06 / `cet` +01 / `cest` +02 / `gmt` / `utc` / `z` / `zulu`
//! / `jst` +09 / `ist` +02 (PG Default maps IST to Israel) ...; copy the whole Default list).
//! IANA region names and history-dependent abbreviations resolve through the embedded rules in
//! `super::zone`; anything else unknown is 22023 `time zone "x" not recognized`.
//!
//! `TimeZone` GUC parsing (`parse_timezone_setting`), oracle-verified semantics:
//! - `UTC`, `GMT`, `Etc/UTC`, `Z`, `zulu` (any case) → `TimeZoneSetting::Utc` (SHOW prints `UTC` / as given).
//! - POSIX offsets: `'+05:30'` means 5h30 WEST (POSIX sign!): SHOW `+05:30`, output `...-05:30`.
//!   `'UTC+3'` → 3h west (output `-03`). Number-only `'-8'`/`'8'`: hours, POSIX sign.
//! - `SET TIME ZONE INTERVAL '-08:00' HOUR TO MINUTE` / `SET TIME ZONE -8` (numeric literal) use ISO
//!   sign: 8h WEST, SHOW prints `<-08>+08` (the binder converts these forms before calling
//!   `fixed_offset_setting(secs_east)`).
//! - `LOCAL` / `DEFAULT` → the configured default (UTC).
use super::interval::parse_interval;
use crate::context::{IoConfig, IoCtx};
use super::zone::{self, Zone};
use super::{DtErr, TZDISP_LIMIT};
use crate::context::TimeZoneSetting;
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;
use std::sync::{Mutex, PoisonError};

type DtResult<T> = std::result::Result<T, DtErr>;
/// (abbreviation, seconds east of UTC, daylight flag, zone reference or "").
type AbbrevDef = (&'static str, i32, bool, &'static str);

/// A resolved zone for input / AT TIME ZONE.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneSpec {
    /// Fixed offset in seconds EAST of UTC (abbreviations, numeric offsets, UTC).
    Fixed { secs_east: i32, abbrev: Option<String> },
    /// A zone word whose offset depends on the instant: an IANA zone name, or an abbreviation
    /// tied to a zone's history. Evaluate with [`region_offset_at_utc`] / [`region_offset_at_local`].
    Region(String),
}

/// Parse a `SET TIME ZONE` / `TimeZone` GUC string (see module docs).
// CONTRACT
pub fn parse_timezone_setting(value: &str) -> Result<TimeZoneSetting> {
    if is_zero_offset_word(value) {
        return Ok(TimeZoneSetting::Utc);
    }
    if value.len() >= 8 && value.as_bytes()[..8].eq_ignore_ascii_case(b"interval") {
        return interval_setting(value);
    }
    // PG check_timezone: a bare number is hours with ISO sign (`-8` = 8 hours west).
    if let Some(hours) = strtod_hours(value) {
        if !hours.is_finite() {
            return Err(tz_range_error(value));
        }
        let secs = hours * 3600.0;
        if !secs.is_finite() || secs.abs() >= f64::from(TZDISP_LIMIT) {
            return Err(tz_range_error(value));
        }
        return fixed_setting_checked(secs as i64, value);
    }
    // POSIX TZ string (`+05:30` = 5h30 west, `UTC+3` = 3h west); SHOW keeps the text as given.
    if let Some(east) = posix_east_seconds(value) {
        if east.unsigned_abs() >= u64::from(TZDISP_LIMIT as u32) {
            return Err(tz_range_error(value));
        }
        // PostgreSQL keeps a POSIX string upper-cased, abbreviation included.
        return Ok(TimeZoneSetting::Fixed { name: value.to_ascii_uppercase(), secs_east: east as i32 });
    }
    // PG pg_tzset: a leading colon asks for a zone file by name (tzload skips the colon), and such a
    // name never falls back to a POSIX rule.
    let file_name = value.strip_prefix(':');
    let canonical = zone::canonical_name(file_name.unwrap_or(value));
    // A POSIX TZ string that is not a file name: `<-07>+07`, `PST8PDT`, `CST7CDT,M4.1.0,M10.5.0`.
    if canonical.is_none() && file_name.is_none() {
        let upper = value.to_ascii_uppercase();
        if let Some(rules) = Zone::posix(&upper) {
            return Ok(match rules.fixed_east() {
                Some(secs_east) => TimeZoneSetting::Fixed { name: upper, secs_east },
                None => TimeZoneSetting::Named(upper),
            });
        }
    }
    match canonical {
        Some(canon) => match etc_gmt_offset(canon) {
            Some(secs_east) => Ok(TimeZoneSetting::Fixed { name: canon.to_string(), secs_east }),
            None => Ok(TimeZoneSetting::Named(canon.to_string())),
        },
        None => Err(tz_invalid(value)),
    }
}

/// Setting for an ISO-signed fixed offset (`SET TIME ZONE INTERVAL '-08:00' HOUR TO MINUTE`):
/// name in PG's POSIX-bracket form (`-28800` → `<-08>+08`, `19800` → `<+0530>-0530`).
// CONTRACT
pub fn fixed_offset_setting(secs_east: i32) -> Result<TimeZoneSetting> {
    fixed_setting_checked(i64::from(secs_east), &secs_east.to_string())
}

/// Resolve a zone word appearing in datetime input or `AT TIME ZONE` (already lower-cased).
/// Inner `Err`: `DtErr::BadTimezone(name)` / `DtErr::UnsupportedTimezone(name)`.
// CONTRACT
pub fn lookup_zone(name: &str) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    if let Some((abbrev, secs_east, _dst, zone)) = find_abbrev(name) {
        if zone.is_empty() {
            return Ok(Ok(ZoneSpec::Fixed { secs_east, abbrev: Some(abbrev.to_string()) }));
        }
        return Ok(Ok(ZoneSpec::Region(name.to_string())));
    }
    if is_zero_offset_word(name) {
        return Ok(Ok(ZoneSpec::Fixed { secs_east: 0, abbrev: Some("UTC".to_string()) }));
    }
    // A leading colon asks for a zone file by name.
    if let Some(canon) = zone::canonical_name(name.strip_prefix(':').unwrap_or(name)) {
        return Ok(Ok(match etc_gmt_offset(canon) {
            Some(secs_east) => ZoneSpec::Fixed { secs_east, abbrev: Some(abbrev_text(i64::from(secs_east))) },
            None => ZoneSpec::Region(canon.to_string()),
        }));
    }
    // Anything else may be a POSIX rule string (`utc+3`, `<+02>-2`, `pst8pdt`, `123`).
    if let Some(rules) = Zone::posix(name) {
        return Ok(Ok(match rules.fixed_east() {
            Some(secs_east) => ZoneSpec::Fixed { secs_east, abbrev: None },
            None => ZoneSpec::Region(name.to_string()),
        }));
    }
    Ok(Err(DtErr::BadTimezone(name.to_string())))
}

/// Parse a numeric zone `+hh`, `+hhmm`, `+hh:mm`, `+hh:mm:ss`, `-h` (ISO sign) → seconds EAST.
/// Inner `Err(DtErr::TzDispOverflow)` when |offset| >= `TZDISP_LIMIT`, `BadFormat` when malformed.
// CONTRACT
pub fn parse_numeric_offset(s: &str) -> Result<std::result::Result<i32, DtErr>> {
    Ok(numeric_offset(s))
}

/// Like [`lookup_zone`], but an abbreviation used by the session's zone takes that zone's meaning
/// first (PostgreSQL 18).
pub fn lookup_zone_in(setting: &TimeZoneSetting, name: &str) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    if let TimeZoneSetting::Named(zone_name) = setting {
        let alphabetic = name.bytes().all(|c| c.is_ascii_alphabetic());
        if alphabetic && session_zone(zone_name)?.knows_abbrev(name) {
            return Ok(Ok(ZoneSpec::Region(format!("{zone_name}{ABBREV_SEPARATOR}{name}"))));
        }
    }
    if let TimeZoneSetting::Fixed { name: zone_name, secs_east } = setting {
        if !name.is_empty() && fixed_abbrev(zone_name, *secs_east).eq_ignore_ascii_case(name) {
            return Ok(Ok(ZoneSpec::Fixed { secs_east: *secs_east, abbrev: Some(name.to_ascii_uppercase()) }));
        }
    }
    lookup_zone(name)
}

/// Like [`lookup_zone_in`] for a word with digits or punctuation, which PostgreSQL hands to `pg_tzset`:
/// a POSIX TZ string such as `e3` also names a zone.
pub(crate) fn lookup_tzset_in(setting: &TimeZoneSetting, name: &str) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    Ok(match lookup_zone_in(setting, name)? {
        Err(_) if Zone::posix(name).is_some() => Ok(ZoneSpec::Region(name.to_string())),
        found => found,
    })
}

/// Separates the zone and the abbreviation in a [`ZoneSpec::Region`] from [`lookup_zone_in`].
const ABBREV_SEPARATOR: char = '\u{1}';

/// Seconds between the Unix and PostgreSQL (2000-01-01) epochs.
const PG_EPOCH_UNIX: i64 = 946_684_800;

fn unix_seconds(ts: i64) -> i64 {
    ts.div_euclid(1_000_000) + PG_EPOCH_UNIX
}

/// The rules behind a `TimeZoneSetting::Named`.
fn session_zone(name: &str) -> Result<&'static Zone> {
    if let Some(found) = zone::zone(name) {
        return Ok(found);
    }
    // POSIX rule strings are parsed once each and kept: a process uses very few of them.
    static CUSTOM: Mutex<Vec<(String, &'static Zone)>> = Mutex::new(Vec::new());
    let mut custom = CUSTOM.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, found)) = custom.iter().find(|(n, _)| n == name) {
        return Ok(found);
    }
    let parsed = Zone::posix(name).ok_or_else(|| tz_invalid(name))?;
    if custom.len() >= MAX_CUSTOM_ZONES {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many distinct POSIX time zones"));
    }
    let parsed: &'static Zone = Box::leak(Box::new(parsed));
    custom.push((name.to_string(), parsed));
    Ok(parsed)
}

const MAX_CUSTOM_ZONES: usize = 1024;

/// The zone and, for an abbreviation, the abbreviation a [`ZoneSpec::Region`] word stands for.
fn region(word: &str) -> Result<(&'static Zone, Option<&str>)> {
    if let Some((zone_name, abbrev)) = word.split_once(ABBREV_SEPARATOR) {
        return Ok((session_zone(zone_name)?, Some(abbrev)));
    }
    if let Some((_, _, _, reference)) = find_abbrev(word) {
        if !reference.is_empty() {
            return Ok((session_zone(reference)?, Some(word)));
        }
    }
    Ok((session_zone(word)?, None))
}

/// The zone a region word stands for: the word itself when it names a zone, else the zone whose
/// history gives the abbreviation its meaning (PG `lookup_timezone`).
pub fn region_zone_name(word: &str) -> &str {
    if let Some((zone_name, _)) = word.split_once(ABBREV_SEPARATOR) {
        return zone_name;
    }
    match find_abbrev(word) {
        Some((_, _, _, reference)) if !reference.is_empty() => reference,
        _ => word,
    }
}

/// Whether a region word names a zone (rather than an abbreviation).
pub fn region_is_zone(word: &str) -> bool {
    !word.contains(ABBREV_SEPARATOR) && find_abbrev(word).is_none_or(|(_, _, _, reference)| reference.is_empty())
}

/// Offset (seconds EAST) of a region word at a UTC instant.
pub fn region_offset_at_utc(word: &str, utc_ts: i64) -> Result<i32> {
    let (rules, abbrev) = region(word)?;
    let t = unix_seconds(utc_ts);
    Ok(abbrev.and_then(|a| rules.abbrev_at(a, t)).unwrap_or_else(|| rules.at(t)).east)
}

/// Offset (seconds EAST) of a region word for a local wall-clock time.
pub fn region_offset_at_local(word: &str, local_ts: i64) -> Result<i32> {
    let (rules, abbrev) = region(word)?;
    Ok(zone_abbrev_east_at_local(rules, abbrev, unix_seconds(local_ts)))
}

/// PG `DetermineTimeZoneAbbrevOffset`: the zone's offset (seconds east) for a local time, or, when the
/// zone used `abbrev` at the instant that local time implies, what `abbrev` meant then.
fn zone_abbrev_east_at_local(rules: &Zone, abbrev: Option<&str>, local: i64) -> i32 {
    let by_zone = rules.at_local(local);
    let instant = local - i64::from(by_zone.east);
    abbrev.and_then(|a| rules.abbrev_at(a, instant)).unwrap_or(by_zone).east
}

/// What the session zone's history says about a time zone abbreviation (PG `TimeZoneAbbrevIsKnown`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAbbrev {
    /// The session zone never used the abbreviation.
    Unknown,
    /// Every type of the zone that carries it has this offset (seconds east) and DST flag.
    Fixed(i32),
    /// Its types disagree on the offset or DST flag, so the offset depends on the time.
    Dynamic,
}

/// The zone of the session setting, `None` for a fixed offset (which has no history).
fn session_rules(setting: &TimeZoneSetting) -> Result<Option<&'static Zone>> {
    match setting {
        TimeZoneSetting::Utc => session_zone("UTC").map(Some),
        TimeZoneSetting::Fixed { .. } => Ok(None),
        TimeZoneSetting::Named(name) => session_zone(name).map(Some),
    }
}

/// How the session zone knows `word` (any case), for `to_timestamp`'s TZ field (PG checks the session zone
/// before the abbreviation tables).
pub fn session_abbrev(setting: &TimeZoneSetting, word: &str) -> Result<SessionAbbrev> {
    let Some(rules) = session_rules(setting)? else { return Ok(SessionAbbrev::Unknown) };
    let mut first: Option<(i32, bool)> = None;
    let mut differs = false;
    for kind in rules.all_types().filter(|k| k.abbrev.eq_ignore_ascii_case(word)) {
        match first {
            None => first = Some((kind.east, kind.dst)),
            Some(seen) => differs |= seen != (kind.east, kind.dst),
        }
    }
    Ok(match first {
        None => SessionAbbrev::Unknown,
        Some(_) if differs => SessionAbbrev::Dynamic,
        Some((east, _)) => SessionAbbrev::Fixed(east),
    })
}

/// Offset (seconds EAST) of a dynamic abbreviation `word` for a LOCAL wall-clock time. With `session`, the
/// zone is the session zone; otherwise the zone the abbreviation belongs to (PG `DetermineTimeZoneAbbrevOffset`).
pub fn dyn_abbrev_offset_at_local(setting: &TimeZoneSetting, word: &str, session: bool, local_ts: i64) -> Result<i32> {
    let local = unix_seconds(local_ts);
    if !session {
        let (rules, abbrev) = region(word)?;
        return Ok(zone_abbrev_east_at_local(rules, abbrev, local));
    }
    let rules = session_rules(setting)?.ok_or_else(|| PgError::internal("a fixed offset session has no abbreviation history"))?;
    Ok(zone_abbrev_east_at_local(rules, Some(word), local))
}

/// The offset of a region word that has only ever had one (PG `pg_get_timezone_offset`).
pub fn region_fixed_offset(word: &str) -> Result<Option<i32>> {
    let (rules, abbrev) = region(word)?;
    Ok(match abbrev {
        Some(_) => None,
        None => rules.fixed_east(),
    })
}

/// [`region_fixed_offset`] of the session zone.
pub fn fixed_offset(setting: &TimeZoneSetting) -> Result<Option<i32>> {
    match setting {
        TimeZoneSetting::Utc => Ok(Some(0)),
        TimeZoneSetting::Fixed { secs_east, .. } => Ok(Some(*secs_east)),
        TimeZoneSetting::Named(name) => Ok(session_zone(name)?.fixed_east()),
    }
}

/// UTC offset (seconds EAST) of the session zone at UTC instant `utc_ts` (timestamptz output).
// CONTRACT
pub fn offset_at_utc(setting: &TimeZoneSetting, utc_ts: i64) -> Result<i32> {
    match setting {
        TimeZoneSetting::Utc => Ok(0),
        TimeZoneSetting::Fixed { secs_east, .. } => Ok(*secs_east),
        TimeZoneSetting::Named(name) => Ok(session_zone(name)?.at(unix_seconds(utc_ts)).east),
    }
}

/// UTC offset (seconds EAST) of the session zone for LOCAL wall-clock time `local_ts` (input without
/// explicit zone; for DST gaps/overlaps follow PG `DetermineTimeZoneOffset`).
// CONTRACT
pub fn offset_at_local(setting: &TimeZoneSetting, local_ts: i64) -> Result<i32> {
    match setting {
        TimeZoneSetting::Utc => Ok(0),
        TimeZoneSetting::Fixed { secs_east, .. } => Ok(*secs_east),
        TimeZoneSetting::Named(name) => Ok(session_zone(name)?.at_local(unix_seconds(local_ts)).east),
    }
}

/// A row of `pg_timezone_names`, or without `name` of the two halves of `pg_timezone_abbrevs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoneListing {
    pub name: &'static str,
    pub abbrev: String,
    pub secs_east: i32,
    pub is_dst: bool,
}

impl ZoneListing {
    fn new(name: &'static str, abbrev: &str, meaning: &zone::LocalType) -> ZoneListing {
        ZoneListing { name, abbrev: abbrev.to_string(), secs_east: meaning.east, is_dst: meaning.dst }
    }
}

/// Every zone with its local time type at `utc_ts`.
pub fn zones_at(utc_ts: i64) -> Result<Vec<ZoneListing>> {
    let t = unix_seconds(utc_ts);
    zone::names()
        .map(|name| {
            let now = session_zone(name)?.at(t);
            Ok(ZoneListing::new(name, &now.abbrev, now))
        })
        .collect()
}

/// The alphabetic abbreviations the session zone defines, with their meaning at `utc_ts`.
pub fn session_abbrevs_at(setting: &TimeZoneSetting, utc_ts: i64) -> Result<Vec<ZoneListing>> {
    let rules = match setting {
        TimeZoneSetting::Utc => session_zone("UTC")?,
        // The abbreviation of a bare offset is the offset itself (`+05`).
        TimeZoneSetting::Fixed { .. } => return Ok(Vec::new()),
        TimeZoneSetting::Named(name) => session_zone(name)?,
    };
    let t = unix_seconds(utc_ts);
    Ok(rules
        .abbrevs()
        .into_iter()
        .filter(|a| a.bytes().all(|c| c.is_ascii_uppercase()))
        .filter_map(|a| rules.abbrev_at(a, t).map(|meaning| ZoneListing::new("", a, meaning)))
        .collect())
}

/// The `timezone_abbreviations` set, with the meaning at `utc_ts` of those that follow a zone.
pub fn default_abbrevs_at(utc_ts: i64) -> Result<Vec<ZoneListing>> {
    let t = unix_seconds(utc_ts);
    DEFAULT_ABBREVS
        .iter()
        .map(|&(abbrev, secs_east, is_dst, reference)| {
            if reference.is_empty() {
                return Ok(ZoneListing { name: "", abbrev: abbrev.to_string(), secs_east, is_dst });
            }
            let rules = session_zone(reference)?;
            Ok(ZoneListing::new("", abbrev, rules.abbrev_at(abbrev, t).unwrap_or_else(|| rules.at(t))))
        })
        .collect()
}

/// Zone abbreviation printed by non-ISO DateStyles.
// CONTRACT
pub fn abbrev_at_utc(setting: &TimeZoneSetting, utc_ts: i64) -> Result<String> {
    match setting {
        TimeZoneSetting::Utc => Ok("UTC".to_string()),
        TimeZoneSetting::Fixed { name, secs_east } => Ok(fixed_abbrev(name, *secs_east)),
        TimeZoneSetting::Named(name) => Ok(session_zone(name)?.at(unix_seconds(utc_ts)).abbrev.clone()),
    }
}

/// The abbreviation of a fixed setting is the name its POSIX string gives: `<+0530>-5:30` prints
/// `+0530`, `UTC+3` prints `UTC`, and a bare `+05:30` has none.
fn fixed_abbrev(name: &str, secs_east: i32) -> String {
    if etc_gmt_offset(name).is_none() {
        if let Some(rules) = Zone::posix(name) {
            return rules.at(0).abbrev.clone();
        }
    }
    abbrev_text(i64::from(secs_east))
}

/// `SHOW timezone` text for a setting.
pub fn setting_display(setting: &TimeZoneSetting) -> String {
    match setting {
        TimeZoneSetting::Utc => "UTC".to_string(),
        TimeZoneSetting::Fixed { name, .. } => name.clone(),
        TimeZoneSetting::Named(n) => n.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Names PG resolves to a zero offset (abbreviations and zero-offset links), compared ASCII case-insensitively.
const ZERO_OFFSET_NAMES: &[&str] = &[
    "utc", "gmt", "z", "zulu", "uct", "universal", "greenwich", "gmt0", "gmt+0", "gmt-0", "etc/utc", "etc/gmt",
    "etc/uct", "etc/zulu", "etc/universal", "etc/greenwich", "etc/gmt0", "etc/gmt+0", "etc/gmt-0",
];

fn is_zero_offset_word(name: &str) -> bool {
    ZERO_OFFSET_NAMES.iter().any(|w| w.eq_ignore_ascii_case(name))
}

/// ASCII case-insensitive ordering; both tables are sorted by this order.
fn fold_cmp(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn find_abbrev(name: &str) -> Option<AbbrevDef> {
    DEFAULT_ABBREVS.binary_search_by(|e| fold_cmp(e.0, name)).ok().map(|i| DEFAULT_ABBREVS[i])
}

/// Seconds east for a time zone abbreviation (not a zone name). One tied to a zone's history
/// needs the local timestamp it applies to.
pub(crate) fn abbrev_offset(word: &str, local_ts: Option<i64>) -> Option<i32> {
    let (_, secs_east, _, zone) = find_abbrev(word)?;
    if zone.is_empty() {
        return Some(secs_east);
    }
    match lookup_zone(word).ok()?.ok()? {
        ZoneSpec::Fixed { secs_east, .. } => Some(secs_east),
        ZoneSpec::Region(region) => region_offset_at_local(&region, local_ts?).ok(),
    }
}

/// `Etc/GMT+3` is UTC-3, so the sign is inverted. Returns seconds east for the `Etc/GMT±n` zones.
fn etc_gmt_offset(canon: &str) -> Option<i32> {
    let rest = canon.strip_prefix("Etc/GMT")?;
    let (sign, digits) = match rest.as_bytes().first()? {
        b'+' => (-1, &rest[1..]),
        b'-' => (1, &rest[1..]),
        _ => return None,
    };
    let hours = digits_in(digits.as_bytes(), 1, 2).ok()?;
    Some(sign * hours * 3600)
}

fn tz_invalid(value: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"TimeZone\": \"{value}\""))
}

fn tz_range_error(value: &str) -> PgError {
    tz_invalid(value).with_detail("UTC timezone offset is out of range.")
}

fn fixed_setting_checked(secs_east: i64, value: &str) -> Result<TimeZoneSetting> {
    if secs_east.unsigned_abs() >= u64::from(TZDISP_LIMIT as u32) {
        return Err(tz_range_error(value));
    }
    let secs = secs_east as i32;
    Ok(TimeZoneSetting::Fixed { name: posix_bracket_name(i64::from(secs)), secs_east: secs })
}

/// `interval '...'` setting values (PG `check_timezone`): one quoted literal and nothing after it,
/// read as interval input, ISO-signed.
fn interval_setting(value: &str) -> Result<TimeZoneSetting> {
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
fn strtod_hours(value: &str) -> Option<f64> {
    if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.' | b'e' | b'E')) {
        return None;
    }
    value.parse::<f64>().ok()
}

/// POSIX TZ offset text: optional alphabetic std name (3+ letters), optional sign, `hh[:mm[:ss]]`.
/// Returns seconds EAST (POSIX sign: `+` is west, no sign after a name is west too, `-` is east).
fn posix_east_seconds(value: &str) -> Option<i64> {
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
fn numeric_offset(s: &str) -> DtResult<i32> {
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
        if rem % 60 != 0 {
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
fn abbrev_text(secs_east: i64) -> String {
    format!("{}{}", east_sign(secs_east), hms_text(secs_east.unsigned_abs()))
}

/// PG 18.6 "Default" abbreviation set (`src/timezone/tznames/Default`), sorted case-insensitively.
/// Fields: abbreviation, seconds EAST of UTC, daylight flag, zone reference (non-empty = the abbreviation
/// maps through that IANA zone's history, which PGArbor cannot evaluate: 0A000).
const DEFAULT_ABBREVS: &[AbbrevDef] = &[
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

#[cfg(test)]
mod tests {
    use super::{
        abbrev_at_utc, fixed_offset_setting, lookup_zone, offset_at_utc, parse_numeric_offset, parse_timezone_setting,
        DtErr, TimeZoneSetting, ZoneSpec, DEFAULT_ABBREVS, fold_cmp,
    };
    use pgarbor_common::SqlState;
    use std::cmp::Ordering;

    fn fixed(name: &str, secs: i32) -> TimeZoneSetting {
        TimeZoneSetting::Fixed { name: name.to_string(), secs_east: secs }
    }

    #[test]
    fn utc_family_settings() {
        for w in ["UTC", "utc", "GMT", "Etc/UTC", "Z", "zulu"] {
            assert_eq!(parse_timezone_setting(w).expect("utc"), TimeZoneSetting::Utc);
        }
    }

    #[test]
    fn posix_rule_strings_resolve() {
        // Accepted and refused like PostgreSQL 18.6 `AT TIME ZONE`.
        for name in ["<+02>-2", "utc+3", "123", "pst8pdt", "ab+3", "<a>1", "x/y+3", "utc+3 junk"] {
            assert!(lookup_zone(name).unwrap().is_ok(), "{name}");
        }
        for name in ["168", "abc", "<+02>", "foo/bar", "3,x", "gmt+200"] {
            assert!(lookup_zone(name).unwrap().is_err(), "{name}");
        }
    }

    #[test]
    fn fixed_posix_settings_name_their_abbreviation() {
        // PostgreSQL 18.6 `to_char(ts, 'TZ')`.
        for (value, abbrev) in [("<+0530>-5:30", "+0530"), ("utc+3", "UTC"), ("+05:30", ""), ("-8", "-08"), ("foo-5:30", "FOO")] {
            let setting = parse_timezone_setting(value).unwrap();
            assert_eq!(super::abbrev_at_utc(&setting, 0).unwrap(), abbrev, "{value}");
        }
    }

    #[test]
    fn posix_numeric_and_interval_settings() {
        assert_eq!(parse_timezone_setting("+05:30").expect("posix"), fixed("+05:30", -19800));
        assert_eq!(parse_timezone_setting("UTC+3").expect("posix"), fixed("UTC+3", -10800));
        // a colon-prefixed name is a zone file only: the file's own name is the canonical one
        assert_eq!(parse_timezone_setting(":UTC").expect("file"), TimeZoneSetting::Named("UTC".into()));
        assert!(parse_timezone_setting(":UTC+3").is_err());
        assert!(parse_timezone_setting("::UTC").is_err());
        assert!(parse_timezone_setting(":").is_err());
        assert_eq!(parse_timezone_setting("UTC-3").expect("posix"), fixed("UTC-3", 10800));
        assert_eq!(parse_timezone_setting("-8").expect("numeric"), fixed("<-08>+08", -28800));
        assert_eq!(parse_timezone_setting("8").expect("numeric"), fixed("<+08>-08", 28800));
        assert_eq!(parse_timezone_setting("interval '-08:00'").expect("interval"), fixed("<-08>+08", -28800));
    }

    #[test]
    fn interval_settings_reject_trailing_text() {
        assert!(parse_timezone_setting("INTERVAL '02:00' nonsense").is_err());
        assert!(parse_timezone_setting("INTERVAL '02:00' HOUR TO MINUTE").is_err());
        assert_eq!(parse_timezone_setting("INTERVAL '1 hour'").expect("unit"), fixed("<+01>-01", 3600));
    }

    #[test]
    fn fixed_offset_names() {
        assert_eq!(fixed_offset_setting(-28800).expect("fixed"), fixed("<-08>+08", -28800));
        assert_eq!(fixed_offset_setting(19800).expect("fixed"), fixed("<+05:30>-05:30", 19800));
        assert_eq!(offset_at_utc(&fixed("x", -28800), 0).expect("offset"), -28800);
        assert_eq!(abbrev_at_utc(&fixed("<-08>+08", -28800), 0).expect("abbrev"), "-08");
        assert_eq!(abbrev_at_utc(&fixed("UTC+4", -14400), 0).expect("abbrev"), "UTC");
        assert_eq!(abbrev_at_utc(&fixed("+05:30", -19800), 0).expect("abbrev"), "");
        assert_eq!(abbrev_at_utc(&TimeZoneSetting::Utc, 0).expect("abbrev"), "UTC");
    }

    #[test]
    fn iana_names_and_errors() {
        assert_eq!(
            parse_timezone_setting("america/new_york").expect("iana"),
            TimeZoneSetting::Named("America/New_York".to_string())
        );
        assert_eq!(parse_timezone_setting("Etc/GMT+3").expect("iana"), fixed("Etc/GMT+3", -10800));
        let err = parse_timezone_setting("Mars/Base").expect_err("unknown zone");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "invalid value for parameter \"TimeZone\": \"Mars/Base\"");
        let range = parse_timezone_setting("+16").expect_err("out of range");
        assert_eq!(range.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        for huge in ["-1e30", "1e30", "1e309", "-1e309", "99999999999999999999"] {
            let err = parse_timezone_setting(huge).expect_err(huge);
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "{huge}");
            assert_eq!(err.detail.as_deref(), Some("UTC timezone offset is out of range."), "{huge}");
        }
        assert!(super::fixed_setting_checked(i64::MIN, "min").is_err());
        assert!(super::fixed_setting_checked(i64::MAX, "max").is_err());
    }

    #[test]
    fn an_abbreviation_with_history_stands_for_its_zone() {
        assert_eq!(super::region_zone_name("MSK"), "Europe/Moscow");
        assert_eq!(super::region_zone_name("Asia/Tokyo"), "Asia/Tokyo");
    }

    #[test]
    fn abbreviations_rejected_as_session_zone() {
        // Oracle (PG 18.6): SET TIME ZONE 'PST' / 'EST' -> 22023; abbreviations stay valid in input.
        for name in ["PST", "EST", "MST", "HST"] {
            let err = parse_timezone_setting(name).expect_err("abbreviation is not a session zone");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
            assert_eq!(err.message, format!("invalid value for parameter \"TimeZone\": \"{name}\""));
        }
        assert_eq!(
            parse_timezone_setting("PST8PDT").expect("posix-style zone"),
            TimeZoneSetting::Named("PST8PDT".to_string())
        );
        assert_eq!(
            lookup_zone("est").expect("lookup"),
            Ok(ZoneSpec::Fixed { secs_east: -18000, abbrev: Some("EST".to_string()) })
        );
    }

    #[test]
    fn zone_lookup() {
        assert_eq!(
            lookup_zone("pst").expect("lookup"),
            Ok(ZoneSpec::Fixed { secs_east: -28800, abbrev: Some("PST".to_string()) })
        );
        assert_eq!(
            lookup_zone("gmt").expect("lookup"),
            Ok(ZoneSpec::Fixed { secs_east: 0, abbrev: Some("GMT".to_string()) })
        );
        assert_eq!(
            lookup_zone("america/new_york").expect("lookup"),
            Ok(ZoneSpec::Region("America/New_York".to_string()))
        );
        assert_eq!(lookup_zone("art").expect("lookup"), Ok(ZoneSpec::Region("art".to_string())));
        assert_eq!(lookup_zone("mars/base").expect("lookup"), Err(DtErr::BadTimezone("mars/base".to_string())));
    }

    #[test]
    fn posix_rule_strings_read_their_capitals() {
        // PostgreSQL 18.6 accepts the rule markers in either case: `timezone` and `AT TIME ZONE` give
        // 2024-07-01 12:00 UTC as 05:00 for PST8PDT, M3.2.0, M11.1.0 and for the lowercase spelling.
        let written = "PST8PDT,M3.2.0,M11.1.0";
        assert_eq!(lookup_zone(written).expect("lookup"), Ok(ZoneSpec::Region(written.to_string())));
        let lower = written.to_ascii_lowercase();
        assert_eq!(lookup_zone(&lower).expect("lookup"), Ok(ZoneSpec::Region(lower.clone())));
    }

    #[test]
    fn numeric_offsets() {
        assert_eq!(parse_numeric_offset("+05:30").expect("offset"), Ok(19800));
        assert_eq!(parse_numeric_offset("+0530").expect("offset"), Ok(19800));
        assert_eq!(parse_numeric_offset("-8").expect("offset"), Ok(-28800));
        assert_eq!(parse_numeric_offset("+16:00").expect("offset"), Err(DtErr::TzDispOverflow));
        assert_eq!(parse_numeric_offset("+05:60").expect("offset"), Err(DtErr::TzDispOverflow));
        assert_eq!(parse_numeric_offset("05:30").expect("offset"), Err(DtErr::BadFormat));
    }

    #[test]
    fn tables_are_sorted_and_unique() {
        assert!(DEFAULT_ABBREVS.windows(2).all(|w| fold_cmp(w[0].0, w[1].0) == Ordering::Less));
    }
}

#[cfg(test)]
mod dyn_abbrev_tests {
    use super::*;

    /// 2011-12-18 00:00 as a local PostgreSQL timestamp (microseconds since 2000-01-01).
    const DEC_18_2011: i64 = (1_324_166_400 - 946_684_800) * 1_000_000;

    #[test]
    fn session_zone_knows_its_lmt_as_a_fixed_offset() {
        // America/Los_Angeles LMT is -07:52:58 and was used once, so the abbreviation is fixed (PG isfixed).
        let pacific = TimeZoneSetting::Named("America/Los_Angeles".to_string());
        assert_eq!(session_abbrev(&pacific, "lmt").unwrap(), SessionAbbrev::Fixed(-28_378));
        assert_eq!(session_abbrev(&pacific, "zzz").unwrap(), SessionAbbrev::Unknown);
        // PST8PDT is a POSIX string to PostgreSQL 18.6, which knows no LMT for it.
        let posix = TimeZoneSetting::Named("PST8PDT".to_string());
        assert_eq!(session_abbrev(&posix, "lmt").unwrap(), SessionAbbrev::Unknown);
    }

    #[test]
    fn zone_abbreviation_follows_its_zone_at_the_local_time() {
        // MSK belongs to Europe/Moscow, which was at +04 in December 2011.
        assert_eq!(dyn_abbrev_offset_at_local(&TimeZoneSetting::Utc, "msk", false, DEC_18_2011).unwrap(), 14_400);
    }
}
