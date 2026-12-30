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
use super::zone::{self, Zone};
use super::{DtErr, TZDISP_LIMIT};
use crate::context::{TimeZoneSetting, TzAbbrevSet};
use pgarbor_common::{PgError, Result, SqlState};
use std::sync::{Mutex, PoisonError};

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

/// Resolve a zone word appearing in datetime input or `AT TIME ZONE` (already lower-cased) using
/// the configured `timezone_abbreviations` set.
/// Inner `Err`: `DtErr::BadTimezone(name)` / `DtErr::UnsupportedTimezone(name)`.
pub fn lookup_zone_with(set: TzAbbrevSet, name: &str) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    if let Some((abbrev, secs_east, _dst, zone)) = find_abbrev_in(set, name) {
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

/// Resolve a zone word appearing in datetime input or `AT TIME ZONE` (already lower-cased).
/// Inner `Err`: `DtErr::BadTimezone(name)` / `DtErr::UnsupportedTimezone(name)`.
// CONTRACT
pub fn lookup_zone(name: &str) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    lookup_zone_with(TzAbbrevSet::Default, name)
}

/// Parse a numeric zone `+hh`, `+hhmm`, `+hh:mm`, `+hh:mm:ss`, `-h` (ISO sign) → seconds EAST.
/// Inner `Err(DtErr::TzDispOverflow)` when |offset| >= `TZDISP_LIMIT`, `BadFormat` when malformed.
// CONTRACT
pub fn parse_numeric_offset(s: &str) -> Result<std::result::Result<i32, DtErr>> {
    Ok(numeric_offset(s))
}

/// Like [`lookup_zone_with`], but an abbreviation used by the session's zone takes that zone's
/// meaning first (PostgreSQL 18).
pub fn lookup_zone_in_set(
    setting: &TimeZoneSetting,
    set: TzAbbrevSet,
    name: &str,
) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    if let TimeZoneSetting::Named(zone_name) = setting {
        let alphabetic = name.bytes().all(|c| c.is_ascii_alphabetic());
        if alphabetic && session_zone(zone_name)?.knows_abbrev(name) {
            return Ok(Ok(ZoneSpec::Region(format!("{zone_name}{ABBREV_SEPARATOR}{name}"))));
        }
    }
    if let TimeZoneSetting::Fixed { name: zone_name, secs_east } = setting
        && !name.is_empty() && fixed_abbrev(zone_name, *secs_east).eq_ignore_ascii_case(name) {
            return Ok(Ok(ZoneSpec::Fixed { secs_east: *secs_east, abbrev: Some(name.to_ascii_uppercase()) }));
        }
    lookup_zone_with(set, name)
}

/// Like [`lookup_zone`], but an abbreviation used by the session's zone takes that zone's meaning
/// first (PostgreSQL 18).
pub fn lookup_zone_in(setting: &TimeZoneSetting, name: &str) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    lookup_zone_in_set(setting, TzAbbrevSet::Default, name)
}

/// Like [`lookup_zone_in_set`] for a word with digits or punctuation, which PostgreSQL hands to `pg_tzset`:
/// a POSIX TZ string such as `e3` also names a zone.
pub(crate) fn lookup_tzset_in_set(
    setting: &TimeZoneSetting,
    set: TzAbbrevSet,
    name: &str,
) -> Result<std::result::Result<ZoneSpec, DtErr>> {
    Ok(match lookup_zone_in_set(setting, set, name)? {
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
fn region_in(set: TzAbbrevSet, word: &str) -> Result<(&'static Zone, Option<&str>)> {
    if let Some((zone_name, abbrev)) = word.split_once(ABBREV_SEPARATOR) {
        return Ok((session_zone(zone_name)?, Some(abbrev)));
    }
    if let Some((_, _, _, reference)) = find_abbrev_in(set, word)
        && !reference.is_empty() {
            return Ok((session_zone(reference)?, Some(word)));
        }
    Ok((session_zone(word)?, None))
}

/// The zone a region word stands for under `set`: the word itself when it names a zone, else the
/// zone whose history gives the abbreviation its meaning (PG `lookup_timezone`).
pub fn region_zone_name_in(set: TzAbbrevSet, word: &str) -> &str {
    if let Some((zone_name, _)) = word.split_once(ABBREV_SEPARATOR) {
        return zone_name;
    }
    match find_abbrev_in(set, word) {
        Some((_, _, _, reference)) if !reference.is_empty() => reference,
        _ => word,
    }
}

/// The zone a region word stands for: the word itself when it names a zone, else the zone whose
/// history gives the abbreviation its meaning (PG `lookup_timezone`).
pub fn region_zone_name(word: &str) -> &str {
    region_zone_name_in(TzAbbrevSet::Default, word)
}

/// Whether a region word names a zone (rather than an abbreviation) under `set`.
pub fn region_is_zone_in(set: TzAbbrevSet, word: &str) -> bool {
    !word.contains(ABBREV_SEPARATOR) && find_abbrev_in(set, word).is_none_or(|(_, _, _, reference)| reference.is_empty())
}

/// Whether a region word names a zone (rather than an abbreviation).
pub fn region_is_zone(word: &str) -> bool {
    region_is_zone_in(TzAbbrevSet::Default, word)
}

/// Offset (seconds EAST) of a region word at a UTC instant under `set`.
pub fn region_offset_at_utc_in(set: TzAbbrevSet, word: &str, utc_ts: i64) -> Result<i32> {
    let (rules, abbrev) = region_in(set, word)?;
    let t = unix_seconds(utc_ts);
    Ok(abbrev.and_then(|a| rules.abbrev_at(a, t)).unwrap_or_else(|| rules.at(t)).east)
}

/// Offset (seconds EAST) of a region word at a UTC instant.
pub fn region_offset_at_utc(word: &str, utc_ts: i64) -> Result<i32> {
    region_offset_at_utc_in(TzAbbrevSet::Default, word, utc_ts)
}

/// Offset (seconds EAST) of a region word for a local wall-clock time under `set`.
pub fn region_offset_at_local_in(set: TzAbbrevSet, word: &str, local_ts: i64) -> Result<i32> {
    let (rules, abbrev) = region_in(set, word)?;
    Ok(zone_abbrev_east_at_local(rules, abbrev, unix_seconds(local_ts)))
}

/// Offset (seconds EAST) of a region word for a local wall-clock time.
pub fn region_offset_at_local(word: &str, local_ts: i64) -> Result<i32> {
    region_offset_at_local_in(TzAbbrevSet::Default, word, local_ts)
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

/// Offset (seconds EAST) of a dynamic abbreviation `word` for a LOCAL wall-clock time under `set`.
/// With `session`, the zone is the session zone; otherwise the zone the abbreviation belongs to
/// (PG `DetermineTimeZoneAbbrevOffset`).
pub fn dyn_abbrev_offset_at_local_in(
    setting: &TimeZoneSetting,
    set: TzAbbrevSet,
    word: &str,
    session: bool,
    local_ts: i64,
) -> Result<i32> {
    let local = unix_seconds(local_ts);
    if !session {
        let (rules, abbrev) = region_in(set, word)?;
        return Ok(zone_abbrev_east_at_local(rules, abbrev, local));
    }
    let rules = session_rules(setting)?.ok_or_else(|| PgError::internal("a fixed offset session has no abbreviation history"))?;
    Ok(zone_abbrev_east_at_local(rules, Some(word), local))
}

/// Offset (seconds EAST) of a dynamic abbreviation `word` for a LOCAL wall-clock time. With `session`, the
/// zone is the session zone; otherwise the zone the abbreviation belongs to (PG `DetermineTimeZoneAbbrevOffset`).
pub fn dyn_abbrev_offset_at_local(setting: &TimeZoneSetting, word: &str, session: bool, local_ts: i64) -> Result<i32> {
    dyn_abbrev_offset_at_local_in(setting, TzAbbrevSet::Default, word, session, local_ts)
}

/// The offset of a region word that has only ever had one under `set` (PG `pg_get_timezone_offset`).
pub fn region_fixed_offset_in(set: TzAbbrevSet, word: &str) -> Result<Option<i32>> {
    let (rules, abbrev) = region_in(set, word)?;
    Ok(match abbrev {
        Some(_) => None,
        None => rules.fixed_east(),
    })
}

/// The offset of a region word that has only ever had one (PG `pg_get_timezone_offset`).
pub fn region_fixed_offset(word: &str) -> Result<Option<i32>> {
    region_fixed_offset_in(TzAbbrevSet::Default, word)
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

/// The configured `timezone_abbreviations` set, with `set` overrides applied over `Default` and
/// the meaning at `utc_ts` of those that follow a zone.
pub fn abbrevs_for_set_at(set: TzAbbrevSet, utc_ts: i64) -> Result<Vec<ZoneListing>> {
    let t = unix_seconds(utc_ts);
    let overrides = set_overrides(set);
    let resolve = |&(abbrev, secs_east, is_dst, reference): &(&'static str, i32, bool, &'static str)| -> Result<ZoneListing> {
        if reference.is_empty() {
            return Ok(ZoneListing { name: "", abbrev: abbrev.to_string(), secs_east, is_dst });
        }
        let rules = session_zone(reference)?;
        Ok(ZoneListing::new("", abbrev, rules.abbrev_at(abbrev, t).unwrap_or_else(|| rules.at(t))))
    };
    let mut out = Vec::with_capacity(DEFAULT_ABBREVS.len() + overrides.len());
    for def in DEFAULT_ABBREVS {
        let effective = overrides
            .binary_search_by(|e| fold_cmp(e.0, def.0))
            .map_or(def, |i| &overrides[i]);
        out.push(resolve(effective)?);
    }
    for ov in overrides {
        if DEFAULT_ABBREVS.binary_search_by(|e| fold_cmp(e.0, ov.0)).is_err() {
            out.push(resolve(ov)?);
        }
    }
    out.sort_by(|a, b| fold_cmp(&a.abbrev, &b.abbrev));
    Ok(out)
}

/// Resolve `word` strictly against the session timezone's abbreviations and then the configured
/// `timezone_abbreviations` table (used before `decode_special` in `decode::classify` to match
/// PG 18.7 `datetime.c:1323-1329` `DecodeTimezoneAbbrev`).
pub(super) fn classify_abbrev(setting: &TimeZoneSetting, set: TzAbbrevSet, word: &str) -> Result<Option<ZoneSpec>> {
    if let TimeZoneSetting::Named(zone_name) = setting {
        let alphabetic = word.bytes().all(|c| c.is_ascii_alphabetic());
        if alphabetic && session_zone(zone_name)?.knows_abbrev(word) {
            return Ok(Some(ZoneSpec::Region(format!("{zone_name}{ABBREV_SEPARATOR}{word}"))));
        }
    }
    if let TimeZoneSetting::Fixed { name: zone_name, secs_east } = setting
        && !word.is_empty() && fixed_abbrev(zone_name, *secs_east).eq_ignore_ascii_case(word)
    {
        return Ok(Some(ZoneSpec::Fixed { secs_east: *secs_east, abbrev: Some(word.to_ascii_uppercase()) }));
    }
    let Some((abbrev, secs_east, _dst, zone)) = find_abbrev_in(set, word) else {
        return Ok(None);
    };
    if zone.is_empty() {
        Ok(Some(ZoneSpec::Fixed { secs_east, abbrev: Some(abbrev.to_string()) }))
    } else {
        Ok(Some(ZoneSpec::Region(word.to_string())))
    }
}

/// The `timezone_abbreviations` set, with the meaning at `utc_ts` of those that follow a zone.
pub fn default_abbrevs_at(utc_ts: i64) -> Result<Vec<ZoneListing>> {
    abbrevs_for_set_at(TzAbbrevSet::Default, utc_ts)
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
    if etc_gmt_offset(name).is_none()
        && let Some(rules) = Zone::posix(name) {
            return rules.at(0).abbrev.clone();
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

#[path = "tz_abbrev.rs"]
mod abbrev;

pub(crate) use abbrev::abbrev_offset_with;
use abbrev::{
    abbrev_text, etc_gmt_offset, find_abbrev_in, fixed_setting_checked, fold_cmp, interval_setting,
    is_zero_offset_word, numeric_offset, posix_east_seconds, set_overrides, strtod_hours,
    tz_invalid, tz_range_error, DEFAULT_ABBREVS,
};
#[cfg(test)]
use abbrev::{abbrev_offset, find_abbrev, AUSTRALIA_OVERRIDES, INDIA_OVERRIDES};

#[cfg(test)]
#[path = "tz_tests.rs"]
mod tests;
