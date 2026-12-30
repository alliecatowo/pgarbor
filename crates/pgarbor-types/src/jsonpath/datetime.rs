//! SQL/JSON datetime items: the ISO formats PG's `executeDateTimeMethod` recognizes, casts between
//! them and comparison.
use crate::text::locale::Ctype;
use crate::context::{IoConfig, TzAbbrevSet};
use crate::datum::{Datum, TypeId};
use crate::datetime::{calendar, tz, Tm, END_TIMESTAMP, POSTGRES_EPOCH_JDATE};
use crate::json::build::{push_date, push_xsd_zone, xsd_tm};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

const USECS_PER_SEC: i64 = 1_000_000;
const USECS_PER_DAY: i64 = 86_400 * USECS_PER_SEC;

/// A datetime item. Zones are seconds WEST of UTC, as in [`Datum::TimeTz`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dt {
    Date(i32),
    Time(i64),
    TimeTz(i64, i32),
    Timestamp(i64),
    TimestampTz(i64, i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Date,
    Time,
    TimeTz,
    Timestamp,
    TimestampTz,
}

impl Kind {
    pub fn sql_name(self) -> &'static str {
        match self {
            Kind::Date => "date",
            Kind::Time => "time",
            Kind::TimeTz => "timetz",
            Kind::Timestamp => "timestamp",
            Kind::TimestampTz => "timestamptz",
        }
    }
}

/// Session facts datetime casts depend on. `use_tz` is true for the `*_tz` functions.
#[derive(Clone, Copy)]
pub struct Zone<'a> {
    pub io: &'a IoConfig,
    pub use_tz: bool,
    /// Character classes of the database's default collation, which `like_regex` runs under.
    pub ctype: Ctype,
}

fn out_of_range() -> PgError {
    PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "datetime value out of range")
}

fn need_tz(z: &Zone, from: Kind, to: Kind) -> Result<()> {
    if z.use_tz {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("cannot convert value from {} to {} without time zone usage", from.sql_name(), to.sql_name()),
    )
    .with_hint("Use *_tz() function for time zone support."))
}

fn west_at_local(z: &Zone, local: i64) -> Result<i32> {
    Ok(tz::offset_at_local(&z.io.time_zone, local)?.wrapping_neg())
}

fn shift(t: i64, secs: i32) -> Result<i64> {
    t.checked_add(i64::from(secs) * USECS_PER_SEC).ok_or_else(out_of_range)
}

fn day_start(d: i32) -> Result<i64> {
    i64::from(d).checked_mul(USECS_PER_DAY).ok_or_else(out_of_range)
}

impl Dt {
    pub fn kind(&self) -> Kind {
        match self {
            Dt::Date(_) => Kind::Date,
            Dt::Time(_) => Kind::Time,
            Dt::TimeTz(..) => Kind::TimeTz,
            Dt::Timestamp(_) => Kind::Timestamp,
            Dt::TimestampTz(..) => Kind::TimestampTz,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Dt::Date(_) => "date",
            Dt::Time(_) => "time without time zone",
            Dt::TimeTz(..) => "time with time zone",
            Dt::Timestamp(_) => "timestamp without time zone",
            Dt::TimestampTz(..) => "timestamp with time zone",
        }
    }

    pub fn datum(&self) -> (Datum, TypeId) {
        match *self {
            Dt::Date(d) => (Datum::Date(d), TypeId::of(crate::oids::DATE)),
            Dt::Time(t) => (Datum::Time(t), TypeId::of(crate::oids::TIME)),
            Dt::TimeTz(t, z) => (Datum::TimeTz(t, z), TypeId::of(crate::oids::TIMETZ)),
            Dt::Timestamp(t) => (Datum::Timestamp(t), TypeId::of(crate::oids::TIMESTAMP)),
            Dt::TimestampTz(t, _) => (Datum::TimestampTz(t), TypeId::of(crate::oids::TIMESTAMPTZ)),
        }
    }

    pub fn from_datum(d: &Datum) -> Result<Option<Dt>> {
        Ok(Some(match *d {
            Datum::Date(v) => Dt::Date(v),
            Datum::Time(t) => Dt::Time(t),
            Datum::TimeTz(t, w) => Dt::TimeTz(t, w),
            Datum::Timestamp(t) => Dt::Timestamp(t),
            // PG `JsonItemFromDatum` sets the item's time zone to 0: JSON shows the instant in UTC. The text
            // output and the zone-reading casts take the session zone, not this offset.
            Datum::TimestampTz(t) => Dt::TimestampTz(t, 0),
            _ => return Ok(None),
        }))
    }

    /// `.datetime(template)`: the template's fields pick the type.
    pub fn parse_template(input: &str, template: &str) -> Result<Dt> {
        Self::parse_template_in(input, template, TzAbbrevSet::Default)
    }

    /// `.datetime(template)` using `abbrev_set` for time zone abbreviation lookup.
    pub fn parse_template_in(input: &str, template: &str, abbrev_set: TzAbbrevSet) -> Result<Dt> {
        // The jsonpath walker carries no session zone, so only the UTC zone is consulted for TZ names here.
        let p = crate::formatting::parse_templated(input, template, &crate::context::TimeZoneSetting::Utc, abbrev_set)?;
        let (year, mon, mday) = p.date;
        let (hour, min, sec, fsec) = p.time;
        let tm = Tm { year, mon, mday, hour, min, sec, fsec, ..Tm::default() };
        let time = (i64::from(hour * 3600 + min * 60 + sec)) * 1_000_000 + i64::from(fsec);
        let dt = match (p.dated, p.timed, p.zoned) {
            (true, false, _) => {
                let days = calendar::tm2timestamp(&tm, None)?.div_euclid(USECS_PER_DAY);
                Dt::Date(i32::try_from(days).map_err(|_| out_of_range())?)
            }
            (true, _, true) => Dt::TimestampTz(calendar::tm2timestamp(&tm, Some(p.west))?, p.west),
            (true, _, false) => Dt::Timestamp(calendar::tm2timestamp(&tm, None)?),
            (false, _, true) => Dt::TimeTz(time, p.west),
            (false, _, false) => Dt::Time(time),
        };
        Ok(match u32::try_from(p.precision) {
            Ok(precision) if precision > 0 => dt.round(precision),
            _ => dt,
        })
    }

    /// Cast as the `.date()`, `.time()`, ... methods do; `None` when PG has no such conversion.
    pub fn cast(self, to: Kind, z: &Zone) -> Result<Option<Dt>> {
        let from = self.kind();
        if from == to {
            return Ok(Some(self));
        }
        Ok(Some(match (self, to) {
            (Dt::Date(d), Kind::Timestamp) => Dt::Timestamp(day_start(d)?),
            (Dt::Date(d), Kind::TimestampTz) => {
                need_tz(z, from, to)?;
                let local = day_start(d)?;
                let west = west_at_local(z, local)?;
                Dt::TimestampTz(shift(local, west)?, west)
            }
            (Dt::Timestamp(t), Kind::Date) => Dt::Date(i32::try_from(t.div_euclid(USECS_PER_DAY)).map_err(|_| out_of_range())?),
            (Dt::Timestamp(t), Kind::Time) => Dt::Time(t.rem_euclid(USECS_PER_DAY)),
            (Dt::Timestamp(t), Kind::TimestampTz) => {
                need_tz(z, from, to)?;
                let west = west_at_local(z, t)?;
                Dt::TimestampTz(shift(t, west)?, west)
            }
            (Dt::TimestampTz(t, _), Kind::Date | Kind::Time | Kind::Timestamp | Kind::TimeTz) => {
                // PG converts to `timetz` without asking for the `_tz` functions.
                if to != Kind::TimeTz {
                    need_tz(z, from, to)?;
                }
                let west = tz::offset_at_utc(&z.io.time_zone, t)?.wrapping_neg();
                let local = shift(t, -west)?;
                match to {
                    Kind::Date => Dt::Date(i32::try_from(local.div_euclid(USECS_PER_DAY)).map_err(|_| out_of_range())?),
                    Kind::Time => Dt::Time(local.rem_euclid(USECS_PER_DAY)),
                    Kind::TimeTz => Dt::TimeTz(local.rem_euclid(USECS_PER_DAY), west),
                    _ => Dt::Timestamp(local),
                }
            }
            (Dt::Time(t), Kind::TimeTz) => {
                need_tz(z, from, to)?;
                Dt::TimeTz(t, west_at_local(z, 0)?)
            }
            (Dt::TimeTz(t, _), Kind::Time) => {
                need_tz(z, from, to)?;
                Dt::Time(t)
            }
            _ => return Ok(None),
        }))
    }

    /// Apply a fractional-seconds precision (round half up, as `AdjustTimestampForTypmod`).
    pub fn round(self, precision: u32) -> Dt {
        let unit = 10i64.pow(6 - precision.min(6));
        let r = |t: i64| (t + if t >= 0 { unit / 2 } else { -(unit / 2) }) / unit * unit;
        match self {
            Dt::Date(d) => Dt::Date(d),
            Dt::Time(t) => Dt::Time(r(t)),
            Dt::TimeTz(t, z) => Dt::TimeTz(r(t), z),
            Dt::Timestamp(t) => Dt::Timestamp(r(t)),
            Dt::TimestampTz(t, z) => Dt::TimestampTz(r(t), z),
        }
    }

    /// PG `compareDatetime`: `None` when the two types cannot be compared at all.
    pub fn compare(self, other: Dt, z: &Zone) -> Result<Option<Ordering>> {
        let (a, b) = (self.kind(), other.kind());
        let target = if a == b {
            a
        } else {
            match (a, b) {
                (Kind::Time | Kind::TimeTz, Kind::Time | Kind::TimeTz) => Kind::TimeTz,
                (Kind::Time | Kind::TimeTz, _) | (_, Kind::Time | Kind::TimeTz) => return Ok(None),
                (Kind::TimestampTz, _) | (_, Kind::TimestampTz) => Kind::TimestampTz,
                _ => Kind::Timestamp,
            }
        };
        // A date past the timestamp range compares above every timestamp instead of failing
        // to convert (PG `date_cmp_timestamp_internal`).
        let past = |d: Dt, vs: Kind| {
            matches!(d, Dt::Date(days) if i128::from(days) * i128::from(USECS_PER_DAY) >= i128::from(END_TIMESTAMP))
                && (vs == Kind::Timestamp || (vs == Kind::TimestampTz && z.use_tz))
        };
        if past(self, b) {
            return Ok(Some(Ordering::Greater));
        }
        if past(other, a) {
            return Ok(Some(Ordering::Less));
        }
        let (Some(a), Some(b)) = (self.cast(target, z)?, other.cast(target, z)?) else { return Ok(None) };
        Ok(Some(match (a, b) {
            (Dt::Date(x), Dt::Date(y)) => x.cmp(&y),
            (Dt::Time(x), Dt::Time(y))
            | (Dt::Timestamp(x), Dt::Timestamp(y))
            | (Dt::TimestampTz(x, _), Dt::TimestampTz(y, _)) => x.cmp(&y),
            (Dt::TimeTz(x, xz), Dt::TimeTz(y, yz)) => {
                let key = |t: i64, w: i32| t + i64::from(w) * USECS_PER_SEC;
                key(x, xz).cmp(&key(y, yz)).then(xz.cmp(&yz))
            }
            _ => return Ok(None),
        }))
    }

    /// The text of the item inside JSON (ISO 8601 as PG `JsonEncodeDateTime`).
    pub fn format(&self) -> Result<String> {
        let time = |out: &mut String, t: i64| {
            let secs = t / USECS_PER_SEC;
            out.push_str(&format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60));
            let frac = t % USECS_PER_SEC;
            if frac != 0 {
                let f = format!("{frac:06}");
                out.push('.');
                out.push_str(f.trim_end_matches('0'));
            }
        };
        let mut s = String::new();
        match *self {
            Dt::Date(d) => {
                let jd = d.checked_add(POSTGRES_EPOCH_JDATE).ok_or_else(out_of_range)?;
                let (y, m, dd) = calendar::j2date(jd);
                if push_date(&mut s, y, m, dd) {
                    s.push_str(" BC");
                }
            }
            Dt::Time(t) => time(&mut s, t),
            Dt::TimeTz(t, w) => {
                time(&mut s, t);
                push_xsd_zone(&mut s, w);
            }
            Dt::Timestamp(t) => s = xsd_tm(&calendar::timestamp2tm(t, None)?, None),
            Dt::TimestampTz(t, w) => s = xsd_tm(&calendar::timestamp2tm(t, Some(w))?, Some(w)),
        }
        Ok(s)
    }

    /// Recognize `yyyy-mm-dd`, `hh:mi:ss[.us][tz]` and their combination with ` ` or `T`.
    pub fn parse(s: &str) -> Option<Dt> {
        Self::parse_in(s, TzAbbrevSet::Default)
    }

    /// Recognize `yyyy-mm-dd`, `hh:mi:ss[.us][tz]` and their combination with ` ` or `T` using
    /// `abbrev_set` for time zone abbreviation lookup.
    pub fn parse_in(s: &str, abbrev_set: TzAbbrevSet) -> Option<Dt> {
        fn number(b: &[u8], at: &mut usize, max: usize) -> Option<i64> {
            let start = *at;
            let mut v = 0i64;
            while *at < b.len() && *at - start < max && b[*at].is_ascii_digit() {
                v = v * 10 + i64::from(b[*at] - b'0');
                *at += 1;
            }
            (*at > start).then_some(v)
        }
        fn expect(b: &[u8], at: &mut usize, c: u8) -> Option<()> {
            (b.get(*at) == Some(&c)).then(|| *at += 1)
        }
        let b = s.as_bytes();
        let mut at = 0;
        let first = number(b, &mut at, 7)?;
        let mut date = None;
        let mut hour = first;
        if b.get(at) == Some(&b'-') {
            at += 1;
            let month = number(b, &mut at, 2)?;
            expect(b, &mut at, b'-')?;
            let day = number(b, &mut at, 2)?;
            let (y, m, d) = (i32::try_from(first).ok()?, i32::try_from(month).ok()?, i32::try_from(day).ok()?);
            if y < 1 || !(1..=12).contains(&m) || d < 1 {
                return None;
            }
            let jd = calendar::date2j(y, m, d);
            if calendar::j2date(jd) != (y, m, d) {
                return None;
            }
            let days = jd.checked_sub(POSTGRES_EPOCH_JDATE)?;
            if at == b.len() {
                return Some(Dt::Date(days));
            }
            if !matches!(b[at], b' ' | b'T') {
                return None;
            }
            at += 1;
            date = Some(days);
            hour = number(b, &mut at, 2)?;
        }
        expect(b, &mut at, b':')?;
        let minute = number(b, &mut at, 2)?;
        expect(b, &mut at, b':')?;
        let second = number(b, &mut at, 2)?;
        if hour > 24 || minute > 59 || second > 60 {
            return None;
        }
        let mut t = (hour * 3600 + minute * 60 + second) * USECS_PER_SEC;
        if b.get(at) == Some(&b'.') {
            at += 1;
            let start = at;
            let frac = number(b, &mut at, 6)?;
            let mut us = frac * 10i64.pow(6 - (at - start) as u32);
            if b.get(at).is_some_and(u8::is_ascii_digit) {
                us += i64::from(b[at] >= b'5');
                while b.get(at).is_some_and(u8::is_ascii_digit) {
                    at += 1;
                }
            }
            t += us;
        }
        if t > USECS_PER_DAY {
            return None;
        }
        if b.get(at) == Some(&b' ') {
            at += 1;
        }
        let zone = match b.get(at) {
            None => None,
            Some(b'Z' | b'z') => {
                at += 1;
                Some(0)
            }
            Some(&sign @ (b'+' | b'-')) => {
                at += 1;
                let h = number(b, &mut at, 2)?;
                let mut m = 0;
                if b.get(at) == Some(&b':') {
                    at += 1;
                    m = number(b, &mut at, 2)?;
                }
                if h > 15 || m > 59 {
                    return None;
                }
                let east = (h * 3600 + m * 60) as i32;
                Some(if sign == b'+' { -east } else { east })
            }
            // A time zone abbreviation; one with a history needs the date to say its offset.
            Some(c) if c.is_ascii_alphabetic() => {
                let word = s.get(at..)?;
                let local = match date {
                    Some(d) => Some(i64::from(d).checked_mul(USECS_PER_DAY)?.checked_add(t)?),
                    None => None,
                };
                let east = crate::datetime::tz::abbrev_offset_with(abbrev_set, word, local)?;
                at = b.len();
                Some(-east)
            }
            _ => return None,
        };
        if at != b.len() {
            return None;
        }
        Some(match (date, zone) {
            (None, None) => Dt::Time(t),
            (None, Some(w)) => Dt::TimeTz(t, w),
            (Some(d), None) => Dt::Timestamp(i64::from(d).checked_mul(USECS_PER_DAY)?.checked_add(t)?),
            (Some(d), Some(w)) => {
                let local = i64::from(d).checked_mul(USECS_PER_DAY)?.checked_add(t)?;
                Dt::TimestampTz(local.checked_add(i64::from(w) * USECS_PER_SEC)?, w)
            }
        })
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;

    #[test]
    fn template_fields_pick_the_type_and_matching_is_strict() {
        let dt = Dt::parse_template("03:04 2015-02-01", "HH24:MI YYYY-MM-DD").unwrap();
        assert!(matches!(dt, Dt::Timestamp(_)));
        let dt = Dt::parse_template("12:30 +02", "HH24:MI TZH").unwrap();
        assert!(matches!(dt, Dt::TimeTz(_, -7200)));
        let message = |input, template| Dt::parse_template(input, template).unwrap_err().into_inner().message;
        assert_eq!(message("2015/02/01", "YYYY-MM-DD"), "unmatched format separator \"-\"");
        assert_eq!(message("2015-02-01 x", "YYYY-MM-DD"), "trailing characters remain in input string after datetime format");
        assert_eq!(message("2015-02", "YYYY-MM-DD"), "input string is too short for datetime format");
    }

    /// A PASSING timestamptz is an item in UTC (PG `JsonItemFromDatum` sets tz = 0), whatever the session zone.
    #[test]
    fn passing_timestamptz_item_is_utc() {
        let t = 0i64;
        assert_eq!(Dt::from_datum(&Datum::TimestampTz(t)).unwrap(), Some(Dt::TimestampTz(t, 0)));
    }
}
