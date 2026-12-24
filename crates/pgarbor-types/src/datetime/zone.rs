//! IANA time zone rules: the embedded tzdata snapshot (see `zoneinfo/index.rs`, generated from the
//! pinned oracle), POSIX TZ rules for instants past the last recorded transition, and PostgreSQL's
//! rules for resolving a local time or an abbreviation (`DetermineTimeZoneOffset`,
//! `DetermineTimeZoneAbbrevOffset`). All instants here are Unix seconds; offsets are seconds EAST.
use super::calendar::{date2j, j2date};
use std::sync::OnceLock;

#[path = "zoneinfo/index.rs"]
mod index;
pub use index::TZDATA_VERSION;

static BLOB: &[u8] = include_bytes!("zoneinfo/tzdata.bin");

const SECS_PER_DAY: i64 = 86_400;
/// Julian day of 1970-01-01.
const UNIX_EPOCH_JDATE: i64 = 2_440_588;

/// One local time type: offset, daylight flag, abbreviation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalType {
    pub east: i32,
    pub dst: bool,
    pub abbrev: String,
}

/// A day-of-year rule of a POSIX TZ string.
#[derive(Clone, Copy, Debug)]
enum RuleDay {
    /// `Jn`: day 1..=365, February 29 never counted.
    Julian(i32),
    /// `n`: day 0..=365, February 29 counted.
    Ordinal(i32),
    /// `Mm.w.d`: weekday `d` of week `w` (5 = last) of month `m`.
    Month { month: i32, week: i32, weekday: i32 },
}

#[derive(Debug)]
struct Daylight {
    local: LocalType,
    start: (RuleDay, i64),
    end: (RuleDay, i64),
}

#[derive(Debug)]
struct PosixRule {
    std: LocalType,
    daylight: Option<Daylight>,
}

/// A zone's full history.
#[derive(Debug)]
pub struct Zone {
    types: Vec<LocalType>,
    /// Transition instants, ascending, and the type in effect from each.
    transitions: Vec<(i64, u8)>,
    rule: Option<PosixRule>,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(out)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.at += usize::from(hit);
        hit
    }
    fn number(&mut self) -> Option<i64> {
        let start = self.at;
        let mut value = 0i64;
        while let Some(c @ b'0'..=b'9') = self.peek() {
            value = value.checked_mul(10)?.checked_add(i64::from(c - b'0'))?;
            self.at += 1;
        }
        (self.at > start).then_some(value)
    }
    /// `[+-]hh[:mm[:ss]]`, as written (POSIX offsets are positive WEST).
    fn hms(&mut self) -> Option<i64> {
        let negative = self.eat(b'-');
        if !negative {
            self.eat(b'+');
        }
        let hours = self.number()?;
        if hours > 167 {
            return None;
        }
        let mut total = hours * 3600;
        for unit in [60, 1] {
            if !self.eat(b':') {
                break;
            }
            let part = self.number()?;
            if part > 59 {
                return None;
            }
            total += part * unit;
        }
        Some(if negative { -total } else { total })
    }
    /// A zone name: `<...>`, or any run of bytes up to a digit, sign or comma. It may be empty
    /// (`123` is 123 hours west), as in PostgreSQL's copy of the tz code.
    fn name(&mut self) -> Option<String> {
        let start;
        let end;
        if self.eat(b'<') {
            start = self.at;
            while self.peek()? != b'>' {
                self.at += 1;
            }
            end = self.at;
            self.at += 1;
        } else {
            start = self.at;
            while self.peek().is_some_and(|c| !(c.is_ascii_digit() || matches!(c, b',' | b'+' | b'-'))) {
                self.at += 1;
            }
            end = self.at;
        }
        Some(String::from_utf8_lossy(&self.bytes[start..end]).into_owned())
    }
    fn rule_day(&mut self) -> Option<(RuleDay, i64)> {
        let day = if self.eat(b'J') || self.eat(b'j') {
            RuleDay::Julian(i32::try_from(self.number()?).ok().filter(|d| (1..=365).contains(d))?)
        } else if self.eat(b'M') || self.eat(b'm') {
            let month = self.number()?;
            self.eat(b'.').then_some(())?;
            let week = self.number()?;
            self.eat(b'.').then_some(())?;
            let weekday = self.number()?;
            if !(1..=12).contains(&month) || !(1..=5).contains(&week) || !(0..=6).contains(&weekday) {
                return None;
            }
            RuleDay::Month { month: month as i32, week: week as i32, weekday: weekday as i32 }
        } else {
            RuleDay::Ordinal(i32::try_from(self.number()?).ok().filter(|d| (0..=365).contains(d))?)
        };
        let time = if self.eat(b'/') { self.hms()? } else { 7200 };
        Some((day, time))
    }
}

fn parse_rule(text: &str) -> Option<PosixRule> {
    // A leading colon names a file, never a rule.
    if text.starts_with(':') {
        return None;
    }
    let mut c = Cursor { bytes: text.as_bytes(), at: 0 };
    let name = c.name()?;
    let offset = c.hms()?;
    let std = LocalType { east: i32::try_from(-offset).ok()?, dst: false, abbrev: name };
    if c.peek().is_none() {
        return Some(PosixRule { std, daylight: None });
    }
    let abbrev = c.name()?;
    if abbrev.is_empty() {
        return None;
    }
    let east = if c.peek() == Some(b',') || c.peek().is_none() {
        std.east.checked_add(3600)?
    } else {
        i32::try_from(-c.hms()?).ok()?
    };
    let (start, end) = if c.eat(b',') {
        let start = c.rule_day()?;
        c.eat(b',').then_some(())?;
        (start, c.rule_day()?)
    } else {
        // PostgreSQL's default rule: the current US one.
        let us = |month, week| (RuleDay::Month { month, week, weekday: 0 }, 7200);
        (us(3, 2), us(11, 1))
    };
    let local = LocalType { east, dst: true, abbrev };
    c.peek().is_none().then_some(PosixRule { std, daylight: Some(Daylight { local, start, end }) })
}

/// Unix day number of a rule day in `year`.
fn day_in_year(day: RuleDay, year: i32) -> i64 {
    let jan1 = i64::from(date2j(year, 1, 1)) - UNIX_EPOCH_JDATE;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match day {
        RuleDay::Julian(n) => jan1 + i64::from(n - 1) + i64::from(leap && n >= 60),
        RuleDay::Ordinal(n) => jan1 + i64::from(n),
        RuleDay::Month { month, week, weekday } => {
            let first = i64::from(date2j(year, month, 1)) - UNIX_EPOCH_JDATE;
            let next = if month == 12 { date2j(year + 1, 1, 1) } else { date2j(year, month + 1, 1) };
            let length = i64::from(next) - UNIX_EPOCH_JDATE - first;
            // 1970-01-01 was a Thursday.
            let first_weekday = (first + 4).rem_euclid(7);
            let mut offset = (i64::from(weekday) - first_weekday).rem_euclid(7) + i64::from(week - 1) * 7;
            while offset >= length {
                offset -= 7;
            }
            first + offset
        }
    }
}

impl PosixRule {
    /// The transitions of `year`, ascending: (instant, becomes daylight).
    fn transitions(&self, d: &Daylight, year: i32) -> [(i64, bool); 2] {
        let start = day_in_year(d.start.0, year) * SECS_PER_DAY + d.start.1 - i64::from(self.std.east);
        let end = day_in_year(d.end.0, year) * SECS_PER_DAY + d.end.1 - i64::from(d.local.east);
        let mut out = [(start, true), (end, false)];
        out.sort_unstable();
        out
    }

    fn kind<'a>(&'a self, d: &'a Daylight, dst: bool) -> &'a LocalType {
        if dst { &d.local } else { &self.std }
    }

    /// Transitions around instant `t`, ascending.
    fn around(&self, d: &Daylight, t: i64) -> impl Iterator<Item = (i64, bool)> {
        // The bounds cover every timestamp (4713 BC to 294276 AD) and keep the date arithmetic in range.
        let days = t.div_euclid(SECS_PER_DAY).clamp(-2_440_000, 110_000_000);
        let (year, _, _) = j2date((days + UNIX_EPOCH_JDATE) as i32);
        (year - 1..=year + 1).flat_map(move |y| self.transitions(d, y))
    }

    fn at(&self, t: i64) -> &LocalType {
        match &self.daylight {
            None => &self.std,
            Some(d) => {
                let last = self.around(d, t).take_while(|&(at, _)| at <= t).last();
                last.map_or(&self.std, |(_, dst)| self.kind(d, dst))
            }
        }
    }
}

impl Zone {
    fn parse(data: &[u8]) -> Option<Zone> {
        let mut c = Cursor { bytes: data, at: 0 };
        let header = c.take(20)?;
        if &header[..4] != b"TZif" {
            return None;
        }
        let counts: [usize; 6] = {
            let mut out = [0; 6];
            for slot in &mut out {
                *slot = c.u32()? as usize;
            }
            out
        };
        let [isut, isstd, leap, times, types, chars] = counts;
        let instants = c.take(times.checked_mul(8)?)?;
        let kinds = c.take(times)?;
        let raw_types = c.take(types.checked_mul(6)?)?;
        let names = c.take(chars)?;
        c.take(leap.checked_mul(12)?.checked_add(isstd)?.checked_add(isut)?)?;
        let footer = std::str::from_utf8(c.take(data.len() - c.at)?).ok()?.trim_matches('\n');
        let types: Vec<LocalType> = raw_types
            .chunks_exact(6)
            .map(|t| {
                let rest = names.get(usize::from(t[5])..)?;
                let end = rest.iter().position(|&b| b == 0)?;
                Some(LocalType {
                    east: i32::from_be_bytes(t[..4].try_into().ok()?),
                    dst: t[4] != 0,
                    abbrev: String::from_utf8_lossy(&rest[..end]).into_owned(),
                })
            })
            .collect::<Option<_>>()?;
        let transitions = instants
            .chunks_exact(8)
            .zip(kinds)
            .map(|(at, &k)| {
                (usize::from(k) < types.len()).then_some((i64::from_be_bytes(at.try_into().ok()?), k))
            })
            .collect::<Option<_>>()?;
        if types.is_empty() {
            return None;
        }
        Some(Zone { types, transitions, rule: parse_rule(footer) })
    }

    /// A zone described only by a POSIX TZ string.
    pub fn posix(text: &str) -> Option<Zone> {
        let rule = parse_rule(text)?;
        Some(Zone { types: vec![rule.std.clone()], transitions: Vec::new(), rule: Some(rule) })
    }

    /// The local time type in effect at instant `t`.
    pub fn at(&self, t: i64) -> &LocalType {
        let after = self.transitions.partition_point(|&(at, _)| at <= t);
        match (&self.rule, after) {
            (Some(rule), n) if n == self.transitions.len() => rule.at(t),
            (_, 0) => &self.types[0],
            (_, n) => &self.types[usize::from(self.transitions[n - 1].1)],
        }
    }

    /// The first transition after `t`: (instant, type before, type from then on).
    fn next_boundary(&self, t: i64) -> Option<(i64, &LocalType, &LocalType)> {
        let i = self.transitions.partition_point(|&(at, _)| at <= t);
        if let Some(&(at, kind)) = self.transitions.get(i) {
            let before = match i {
                0 => &self.types[0],
                _ => &self.types[usize::from(self.transitions[i - 1].1)],
            };
            return Some((at, before, &self.types[usize::from(kind)]));
        }
        let rule = self.rule.as_ref()?;
        let d = rule.daylight.as_ref()?;
        let (at, dst) = rule.around(d, t).find(|&(at, _)| at > t)?;
        Some((at, rule.kind(d, !dst), rule.kind(d, dst)))
    }

    /// The type that applies to local wall-clock time `local` (seconds, as if UTC). A time skipped
    /// by a spring-forward takes the earlier offset; an ambiguous one takes the later.
    pub fn at_local(&self, local: i64) -> &LocalType {
        let previous = local.saturating_sub(SECS_PER_DAY);
        let Some((boundary, before, after)) = self.next_boundary(previous) else {
            return self.at(previous);
        };
        let before_time = local.saturating_sub(i64::from(before.east));
        let after_time = local.saturating_sub(i64::from(after.east));
        if before_time < boundary && after_time < boundary {
            before
        } else if before_time > boundary && after_time >= boundary {
            after
        } else if before_time > after_time {
            before
        } else {
            after
        }
    }

    pub(crate) fn all_types(&self) -> impl Iterator<Item = &LocalType> {
        let rule = self.rule.iter().flat_map(|r| std::iter::once(&r.std).chain(r.daylight.iter().map(|d| &d.local)));
        self.types.iter().chain(rule)
    }

    /// The offset of a zone that has never had another.
    pub fn fixed_east(&self) -> Option<i32> {
        let east = self.types.first()?.east;
        self.all_types().all(|t| t.east == east).then_some(east)
    }

    /// Whether the zone ever used `abbrev` (ASCII case-insensitive).
    pub fn knows_abbrev(&self, abbrev: &str) -> bool {
        self.all_types().any(|t| t.abbrev.eq_ignore_ascii_case(abbrev))
    }

    /// The distinct abbreviations of the zone, in the order its data lists them.
    pub fn abbrevs(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for t in self.all_types() {
            if !out.contains(&t.abbrev.as_str()) {
                out.push(&t.abbrev);
            }
        }
        out
    }

    /// What `abbrev` meant at instant `t`: its latest meaning at or before `t`, else its first one.
    pub fn abbrev_at(&self, abbrev: &str, t: i64) -> Option<&LocalType> {
        let matches = |kind: &&LocalType| kind.abbrev.eq_ignore_ascii_case(abbrev);
        if let Some(current) = Some(self.at(t)).filter(matches) {
            return Some(current);
        }
        let split = self.transitions.partition_point(|&(at, _)| at <= t);
        let kind_of = |&(_, k): &(i64, u8)| &self.types[usize::from(k)];
        self.transitions[..split]
            .iter()
            .rev()
            .map(kind_of)
            .find(matches)
            .or_else(|| self.types.first().filter(matches))
            .or_else(|| self.transitions[split..].iter().map(kind_of).find(matches))
            .or_else(|| self.all_types().find(matches))
    }
}

fn position(name: &str) -> Option<usize> {
    let fold = |s: &str| s.bytes().map(|c| c.to_ascii_lowercase()).collect::<Vec<_>>();
    let wanted = fold(name);
    index::ZONES.binary_search_by(|(z, _, _)| fold(z).cmp(&wanted)).ok()
}

/// Names a PostgreSQL installation's zone directory links to another zone: the server's local time
/// (UTC here) and the rules POSIX strings default to. The pinned server reads the system's zone directory,
/// which has no `PST8PDT` or `EST5EDT`: those are POSIX strings to it.
const LINKS: [(&str, &str); 2] = [("localtime", "UTC"), ("posixrules", "America/New_York")];

fn link(name: &str) -> Option<&'static (&'static str, &'static str)> {
    LINKS.iter().find(|(alias, _)| alias.eq_ignore_ascii_case(name))
}

/// The canonical spelling of a zone name, matched ASCII case-insensitively.
pub fn canonical_name(name: &str) -> Option<&'static str> {
    link(name).map(|l| l.0).or_else(|| position(name).map(|i| index::ZONES[i].0))
}

/// The names of all embedded zones.
pub fn names() -> impl Iterator<Item = &'static str> {
    index::ZONES.iter().map(|(name, _, _)| *name).chain(LINKS.iter().map(|(name, _)| *name))
}

/// The rules of a named zone.
pub fn zone(name: &str) -> Option<&'static Zone> {
    static CACHE: [OnceLock<Option<Zone>>; index::ZONES.len()] = [const { OnceLock::new() }; index::ZONES.len()];
    let i = position(link(name).map_or(name, |l| l.1))?;
    CACHE[i]
        .get_or_init(|| {
            let (_, offset, len) = index::ZONES[i];
            BLOB.get(offset as usize..(offset + len) as usize).and_then(Zone::parse)
        })
        .as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(y: i32, m: i32, d: i32, h: i64) -> i64 {
        (i64::from(date2j(y, m, d)) - UNIX_EPOCH_JDATE) * SECS_PER_DAY + h * 3600
    }

    #[test]
    fn every_embedded_zone_parses() {
        for (name, _, _) in index::ZONES {
            assert!(zone(name).is_some(), "{name}");
        }
    }

    /// Values checked against the PostgreSQL 18.7 server, whose image carries tzdata 2026f.
    #[test]
    fn tzdata_2026f_changes() {
        assert_eq!(TZDATA_VERSION, "2026f");
        // Cuba stays on daylight time into November 2026.
        assert_eq!(zone("america/havana").unwrap().at(unix(2026, 11, 2, 12)).east, -4 * 3600);
        // Northwest Territories and Manitoba are on year-round offsets from November 2026.
        assert_eq!(zone("america/inuvik").unwrap().at(unix(2027, 1, 15, 12)).east, -6 * 3600);
        assert_eq!(zone("america/winnipeg").unwrap().at(unix(2027, 1, 15, 12)).east, -5 * 3600);
        // Historical offsets that 2026c had wrong.
        assert_eq!(zone("asia/tehran").unwrap().at(unix(1979, 5, 26, 12)).east, 16_200);
        assert_eq!(zone("america/bogota").unwrap().at(unix(1992, 5, 2, 12)).east, -4 * 3600);
        assert_eq!(zone("america/sao_paulo").unwrap().at(unix(1965, 3, 31, 2)).east, -2 * 3600);
        assert_eq!(zone("europe/dublin").unwrap().at(unix(1925, 9, 20, 12)).east, 0);
    }

    #[test]
    fn transitions_and_rules() {
        let ny = zone("america/new_york").unwrap();
        assert_eq!(ny.at(unix(2024, 1, 1, 0)).abbrev, "EST");
        assert_eq!(ny.at(unix(2024, 7, 1, 0)).east, -4 * 3600);
        // Far past the recorded transitions the footer rule applies.
        assert_eq!(ny.at(unix(2500, 7, 1, 0)).abbrev, "EDT");
        assert_eq!(ny.at(unix(280_000, 7, 1, 0)).abbrev, "EDT");
        assert_eq!(ny.at(unix(1800, 1, 1, 0)).abbrev, "LMT");
        // Spring-forward gap keeps the standard offset; the fall-back overlap is standard too.
        assert_eq!(ny.at_local(unix(2024, 3, 10, 2) + 1800).abbrev, "EST");
        assert_eq!(ny.at_local(unix(2024, 11, 3, 1) + 1800).abbrev, "EST");
        let custom = Zone::posix("XYZ3ABC,M3.2.0,M11.1.0").unwrap();
        assert_eq!(custom.at(unix(2024, 7, 1, 0)).east, -2 * 3600);
        // The rule markers J and M match in either case, as PostgreSQL's zone parser does.
        for spec in ["EST5EDT,J60,J300", "est5edt,j60,j300", "EST5EDT,j60,J300"] {
            let zone = Zone::posix(spec).unwrap();
            assert_eq!(zone.at(unix(2024, 3, 5, 12)).east, -4 * 3600, "{spec}");
            assert_eq!(zone.at(unix(2024, 10, 30, 12)).east, -5 * 3600, "{spec}");
        }
        for spec in ["EST5EDT,M3.2.0,M11.1.0", "est5edt,m3.2.0,m11.1.0"] {
            let zone = Zone::posix(spec).unwrap();
            assert_eq!(zone.at(unix(2024, 3, 5, 12)).east, -5 * 3600, "{spec}");
            assert_eq!(zone.at(unix(2024, 10, 30, 12)).east, -4 * 3600, "{spec}");
        }
    }
}
