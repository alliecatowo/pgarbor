//! Datetime field interpretation: PG `DecodeDateTime`, `DecodeTimeOnly`, `DecodeDate`,
//! `DecodeTime`, `DecodeNumber`, `DecodeNumberField`, `DecodeSpecial`, `ValidateDate`
//! (TYPE-06). Lease TYP-23 (sonnet).
//!
//! PG18 reference: `src/backend/utils/adt/datetime.c` (+ keyword table `datetktbl[]` and `deltatktbl[]`
//! for units). Port the algorithms faithfully, including:
//! - DateStyle field order (`IoConfig::date_order`: MDY/DMY/YMD) for ambiguous numeric dates
//!   (`01/02/2024` = Jan 2 under MDY); ISO `yyyy-mm-dd` always works; `yyyymmdd` / `yymmdd` concatenated
//!   forms; Julian `J2451545`; ISO 8601 `T` separator (`2024-02-29T13:01:02Z`); month/day names
//!   (`jan`, `january`, `mon`...); `AD`/`BC`; `AM`/`PM`; `allballs`; `epoch`, `infinity`, `-infinity`,
//!   `now`, `today`, `tomorrow`, `yesterday` (`IoCtx::now` supplies the transaction timestamp; if `None`
//!   these four → 0A000 via `PgError::unimplemented("TYP-23", ...)`), `z`/`zulu`/`utc`/`gmt` zones,
//!   numeric zones `+hh`, `+hhmm`, `+hh:mm`, `+hh:mm:ss` (|offset| > 15:59:59 → `DtErr::TzDispOverflow`),
//!   zone abbreviations and names via `tz::lookup_zone_in_set` (unknown alpha zone → `DtErr::BadTimezone(name)`).
//! - Range validation: month 1..12, day valid for month (`2020-13-01` → `MdFieldOverflow` when the
//!   ambiguity hint applies, as PG; `2023-02-29` → FieldOverflow), hour 0..24 (24 only with 0 min/sec),
//!   minute 0..59, second 0..60 (60 is a leap second that rolls over, PG accepts `23:59:60`).
//!   Oracle: `'25:00'::time` → `date/time field value out of range: "25:00"` (22008);
//!   `'2020-13-01'::date` → same message + HINT `Perhaps you need a different "DateStyle" setting.`;
//!   `'x'::date` → 22007 `invalid input syntax for type date: "x"`.
//! - BC years: `0001-01-01 BC` → astronomical year 0. Year 0 in input → FieldOverflow.
//! - Fractional seconds are rounded to microseconds (`rint`).
//!
//! Implementation notes (PGArbor specifics):
//! - `Decoded::tz` is `Some` only when the input carried an explicit zone; the session-zone fallback
//!   (`DetermineTimeZoneOffset`) is the caller's job (`tz::offset_at_local`).
//! - `now` returns `DateTimeKind::Now` with `tm` / `tz` already filled from `IoCtx::now` in the session
//!   zone; `today` / `tomorrow` / `yesterday` return `Date` with only the date fields from `IoCtx::now`.
//! - Zone words that name an IANA region (no rules shipped) are reported as
//!   `DtErr::UnsupportedTimezone` at the point where PG would compute the offset.
//! - Numeric zones are decoded by a private port of `DecodeTimezone` (same result as
//!   `tz::parse_numeric_offset`, but sign-flipped to PG's "seconds west" and tolerant of the
//!   `hhmmss-zz` run-together form PG supports).
use super::calendar::date2j;
use super::lexer::{parse_datetime, Field, FieldKind};
use super::tz::{lookup_tzset_in_set, region_offset_at_local_in, ZoneSpec};
use super::{dt_parse_error, DateTimeKind, DtErr, Tm};
use crate::context::IoCtx;
use pgarbor_common::{PgError, Result};

#[path = "decode_fields.rs"]
mod fields;
#[path = "decode_helpers.rs"]
mod helpers;
#[path = "decode_time_only.rs"]
mod time_only;
#[cfg(test)]
#[path = "decode_tests.rs"]
mod tests;

pub use self::fields::decode_numeric_zone;
pub use self::time_only::decode_time_only;
use self::fields::{
    apply_meridian, decode_date, decode_number, decode_number_field, decode_time,
    decode_timezone, first_is_digit, number_after_prefix, validate_date,
};
use self::helpers::{
    at, atoi, classify, decode_special, dt2time, local_micros, local_now, parse_fraction,
    parse_fractional_second, set_ymd, strtoi64, strtoint, time_overflows, Kw, Mer, Ptype, Resv,
};

/// Decoded value: kind, broken-down fields, and the zone that appeared in the input (seconds WEST,
/// PG sign) if any. For `DateTimeKind::Date` all `tm` fields are set (missing time fields = 0).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub kind: DateTimeKind,
    pub tm: Tm,
    /// Explicit zone from the input (`+02`, `PST`, `UTC`), seconds WEST of UTC.
    pub tz: Option<i32>,
}

// ---------------------------------------------------------------------------------------------
// Field-type bit masks (PG `DTK_M(type)` with the `utils/datetime.h` type numbers).
// ---------------------------------------------------------------------------------------------
pub(super) const M_MONTH: u32 = 1 << 1;
pub(super) const M_YEAR: u32 = 1 << 2;
pub(super) const M_DAY: u32 = 1 << 3;
pub(super) const M_TZ: u32 = 1 << 5;
pub(super) const M_DTZ: u32 = 1 << 6;
pub(super) const M_AMPM: u32 = 1 << 9;
const M_HOUR: u32 = 1 << 10;
const M_MINUTE: u32 = 1 << 11;
const M_ALL_SECS: u32 = (1 << 12) | (1 << 13) | (1 << 14);
pub(super) const M_DOY: u32 = 1 << 15;
const M_DOW: u32 = 1 << 16;
pub(super) const M_ADBC: u32 = 1 << 18;
pub(super) const M_DTZMOD: u32 = 1 << 28;
pub(super) const DATE_M: u32 = M_YEAR | M_MONTH | M_DAY;
pub(super) const TIME_M: u32 = M_HOUR | M_MINUTE | M_ALL_SECS;
pub(super) const YM_M: u32 = M_YEAR | M_MONTH;
pub(super) const MD_M: u32 = M_MONTH | M_DAY;

/// Maximum number of sub-fields in a DATE field (PG `MAXDATEFIELDS`).
pub(super) const MAXDATEFIELDS: usize = 25;

/// Internal error: input error (`DtErr`) or engine error (`PgError`).
pub(super) enum E {
    Dt(DtErr),
    Eng(PgError),
}
impl From<DtErr> for E {
    fn from(e: DtErr) -> E {
        E::Dt(e)
    }
}
impl From<PgError> for E {
    fn from(e: PgError) -> E {
        E::Eng(e)
    }
}
pub(super) type R<T> = std::result::Result<T, E>;

pub(super) fn bad_format<T>() -> R<T> {
    Err(E::Dt(DtErr::BadFormat))
}
pub(super) fn field_overflow<T>() -> R<T> {
    Err(E::Dt(DtErr::FieldOverflow))
}

pub(super) fn finish(r: R<Decoded>) -> Result<std::result::Result<Decoded, DtErr>> {
    match r {
        Ok(d) => Ok(Ok(d)),
        Err(E::Dt(e)) => Ok(Err(e)),
        Err(E::Eng(e)) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// DecodeDateTime
// ---------------------------------------------------------------------------------------------

/// PG `DecodeDateTime`: fields of a date / timestamp / timestamptz literal.
/// Outer `Err` = engine error; inner `Err` = input error (see `dt_parse_error`).
// CONTRACT
pub fn decode_date_time(fields: &[Field], ctx: &IoCtx) -> Result<std::result::Result<Decoded, DtErr>> {
    finish(decode_date_time_inner(fields, ctx))
}

fn decode_date_time_inner(fields: &[Field], ctx: &IoCtx) -> R<Decoded> {
    let order = ctx.config.date_order;
    let mut fmask = 0u32;
    let mut ptype = Ptype::None;
    let mut kind = DateTimeKind::Date;
    let mut is_now = false;
    let mut tm = Tm::default();
    let mut fsec = 0i32;
    let mut tzv = 0i32;
    let mut mer = Mer::Hr24;
    let mut have_text_month = false;
    let mut isjulian = false;
    let mut is2digits = false;
    let mut bc = false;
    let mut region: Option<String> = None;

    for f in fields {
        let text = f.text.as_str();
        let tmask: u32;
        match f.kind {
            FieldKind::Date => {
                if ptype == Ptype::Julian {
                    // Integral julian day with attached time zone.
                    let (jday, cp, er) = strtoint(text.as_bytes());
                    if er || jday < 0 {
                        return field_overflow();
                    }
                    set_ymd(&mut tm, jday);
                    isjulian = true;
                    tzv = decode_timezone(&text[cp..])?;
                    tmask = DATE_M | TIME_M | M_TZ;
                    ptype = Ptype::None;
                } else if ptype != Ptype::None || (fmask & MD_M) == MD_M {
                    // Already have a date: a zone name with punctuation or hhmmss-zz.
                    if first_is_digit(text) || ptype != Ptype::None {
                        if ptype != Ptype::None {
                            if ptype != Ptype::Time {
                                return bad_format();
                            }
                            ptype = Ptype::None;
                        }
                        if (fmask & TIME_M) == TIME_M {
                            return bad_format();
                        }
                        let cp = match text.find('-') {
                            Some(c) => c,
                            None => return bad_format(),
                        };
                        tzv = decode_timezone(&text[cp..])?;
                        let m = decode_number_field(&text[..cp], fmask, &mut tm, &mut fsec, &mut is2digits)?;
                        tmask = m | M_TZ;
                    } else {
                        match lookup_tzset_in_set(&ctx.config.time_zone, ctx.config.timezone_abbreviations, text)? {
                            Ok(ZoneSpec::Fixed { secs_east, .. }) => tzv = -secs_east,
                            Ok(ZoneSpec::Region(n)) => region = Some(n),
                            Err(e) => return Err(e.into()),
                        }
                        tmask = M_TZ;
                    }
                } else {
                    tmask = decode_date(text, fmask, order, &mut is2digits, &mut tm)?;
                }
            }
            FieldKind::Time => {
                if ptype != Ptype::None {
                    if ptype != Ptype::Time {
                        return bad_format();
                    }
                    ptype = Ptype::None;
                }
                tmask = decode_time(text, &mut tm, &mut fsec)?;
                if time_overflows(tm.hour, tm.min, tm.sec, fsec) {
                    return field_overflow();
                }
            }
            FieldKind::Tz => {
                tzv = decode_timezone(text)?;
                tmask = M_TZ;
            }
            FieldKind::Number => {
                if ptype != Ptype::None {
                    tmask = number_after_prefix(text, ptype, fmask, &mut tm, &mut fsec, &mut is2digits, &mut isjulian)?;
                    ptype = Ptype::None;
                    kind = DateTimeKind::Date;
                } else {
                    let flen = text.len();
                    let dot = text.find('.');
                    if dot.is_some() && fmask & DATE_M == 0 {
                        // Embedded decimal and no date yet.
                        tmask = decode_date(text, fmask, order, &mut is2digits, &mut tm)?;
                    } else if dot.is_some_and(|d| d > 2) {
                        // Embedded decimal and several digits before: concatenated date or time.
                        tmask = decode_number_field(text, fmask, &mut tm, &mut fsec, &mut is2digits)?;
                    } else if flen >= 6 && (fmask & DATE_M == 0 || fmask & TIME_M == 0) {
                        tmask = decode_number_field(text, fmask, &mut tm, &mut fsec, &mut is2digits)?;
                    } else {
                        tmask =
                            decode_number(text, have_text_month, fmask, order, &mut tm, &mut fsec, &mut is2digits)?;
                    }
                }
            }
            FieldKind::String | FieldKind::Special => {
                let mut tm_: u32;
                match classify(&ctx.config.time_zone, ctx.config.timezone_abbreviations, text)? {
                    Kw::Ignore => continue,
                    Kw::Reserv(r) => match r {
                        Resv::Now => {
                            let (n, west) = local_now(ctx)?;
                            tm_ = DATE_M | TIME_M | M_TZ;
                            kind = DateTimeKind::Date;
                            is_now = true;
                            tm.year = n.year;
                            tm.mon = n.mon;
                            tm.mday = n.mday;
                            tm.hour = n.hour;
                            tm.min = n.min;
                            tm.sec = n.sec;
                            fsec = n.fsec;
                            tzv = west;
                        }
                        Resv::Yesterday | Resv::Today | Resv::Tomorrow => {
                            let (n, _) = local_now(ctx)?;
                            tm_ = DATE_M;
                            kind = DateTimeKind::Date;
                            let jd = date2j(n.year, n.mon, n.mday);
                            let jd = match r {
                                Resv::Yesterday => jd - 1,
                                Resv::Tomorrow => jd + 1,
                                _ => jd,
                            };
                            set_ymd(&mut tm, jd);
                        }
                        Resv::Zulu => {
                            tm_ = TIME_M | M_TZ;
                            kind = DateTimeKind::Date;
                            tm.hour = 0;
                            tm.min = 0;
                            tm.sec = 0;
                            tzv = 0;
                        }
                        Resv::Epoch | Resv::Late | Resv::Early => {
                            tm_ = DATE_M | TIME_M | M_TZ;
                            kind = match r {
                                Resv::Epoch => DateTimeKind::Epoch,
                                Resv::Late => DateTimeKind::Late,
                                _ => DateTimeKind::Early,
                            };
                        }
                    },
                    Kw::Month(val) => {
                        tm_ = M_MONTH;
                        // Already have a (numeric) month? Then see if we can substitute.
                        if fmask & M_MONTH != 0
                            && !have_text_month
                            && fmask & M_DAY == 0
                            && tm.mon >= 1
                            && tm.mon <= 31
                        {
                            tm.mday = tm.mon;
                            tm_ = M_DAY;
                        }
                        have_text_month = true;
                        tm.mon = val;
                    }
                    Kw::DtzMod => {
                        tm_ = M_DTZMOD | M_DTZ;
                        tzv -= 3600;
                    }
                    Kw::Tz(east) => {
                        tm_ = M_TZ;
                        tzv = -east;
                    }
                    Kw::Region(n) => {
                        tm_ = M_TZ;
                        region = Some(n);
                    }
                    Kw::AmPm(m) => {
                        tm_ = M_AMPM;
                        mer = m;
                    }
                    Kw::AdBc(b) => {
                        tm_ = M_ADBC;
                        bc = b;
                    }
                    Kw::Dow(v) => {
                        tm_ = M_DOW;
                        tm.wday = v;
                    }
                    Kw::Units(p) => {
                        tm_ = 0;
                        if ptype != Ptype::None {
                            return bad_format();
                        }
                        ptype = p;
                    }
                    Kw::IsoTime => {
                        tm_ = 0;
                        // Filler "t": requires a preceding date.
                        if fmask & DATE_M != DATE_M {
                            return bad_format();
                        }
                        if ptype != Ptype::None {
                            return bad_format();
                        }
                        ptype = Ptype::Time;
                    }
                    Kw::Unknown => return bad_format(),
                }
                tmask = tm_;
            }
        }
        if tmask & fmask != 0 {
            return bad_format();
        }
        fmask |= tmask;
    }

    // Reject if a prefix type appeared and was never handled.
    if ptype != Ptype::None {
        return bad_format();
    }

    let mut tz = None;
    if kind == DateTimeKind::Date {
        validate_date(fmask, isjulian, is2digits, bc, &mut tm)?;
        apply_meridian(mer, &mut tm)?;
        if fmask & DATE_M != DATE_M {
            // Incomplete input (PG returns a positive code that prints as bad syntax).
            return bad_format();
        }
        if let Some(word) = &region {
            if fmask & M_DTZMOD != 0 {
                return bad_format();
            }
            tzv = -region_offset_at_local_in(ctx.config.timezone_abbreviations, word, local_micros(&tm)?)?;
        }
        if fmask & M_TZ == 0 && fmask & M_DTZMOD != 0 {
            return bad_format();
        }
        if fmask & M_TZ != 0 {
            tz = Some(tzv);
        }
    }
    tm.fsec = fsec;
    tm.tz = tz;
    let kind = if is_now && kind == DateTimeKind::Date { DateTimeKind::Now } else { kind };
    Ok(Decoded { kind, tm, tz })
}

// ---------------------------------------------------------------------------------------------
// Convenience wrappers
// ---------------------------------------------------------------------------------------------

/// Convenience: lex + decode a full date/timestamp string, mapping failures to PG errors with
/// `type_name` (e.g. "timestamp with time zone").
// CONTRACT
pub fn parse_date_time(input: &str, ctx: &IoCtx, type_name: &str) -> Result<Decoded> {
    let fields = match parse_datetime(input)? {
        Ok(f) => f,
        Err(e) => return Err(dt_parse_error(&e, input, type_name)),
    };
    match decode_date_time(&fields, ctx)? {
        Ok(d) => Ok(d),
        Err(e) => Err(dt_parse_error(&e, input, type_name)),
    }
}

/// Convenience: lex + decode a time/timetz string.
// CONTRACT
pub fn parse_time_only(input: &str, ctx: &IoCtx, type_name: &str) -> Result<Decoded> {
    let fields = match parse_datetime(input)? {
        Ok(f) => f,
        Err(e) => return Err(dt_parse_error(&e, input, type_name)),
    };
    match decode_time_only(&fields, ctx)? {
        Ok(d) => Ok(d),
        Err(e) => Err(dt_parse_error(&e, input, type_name)),
    }
}
