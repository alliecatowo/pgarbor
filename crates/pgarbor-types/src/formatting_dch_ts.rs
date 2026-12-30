use super::dch_from::dch_from_char;
use super::dch_parse::FromChar;
use super::keywords::{DCH_KEYWORDS, DateMode, Dch, Node, parse_dch_format, parse_format};
use super::{arg_text, fmt_err};
use crate::context::{FuncCtx, TimeZoneSetting, TzAbbrevSet};
use crate::datetime::calendar;
use crate::datetime::timestamp::adjust_timestamp_precision;
use crate::datetime::tz;
use crate::datetime::{
    DATE_END_JULIAN, DATETIME_MIN_JULIAN, DtErr, POSTGRES_EPOCH_JDATE, Tm, dt_parse_error,
};
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};

/// Result of `do_to_timestamp`.
#[derive(Clone, Debug)]
struct ParsedDateTime {
    year: i32,
    mon: i32,
    mday: i32,
    hour: i32,
    min: i32,
    sec: i32,
    fsec: i64,
    has_tz: bool,
    /// Seconds WEST of UTC when `has_tz`.
    tz_west: i32,
    /// A TZ abbreviation whose offset depends on the time (`(word, session)`), resolved by `to_timestamp`.
    dyn_tz: Option<(String, bool)>,
    fprec: i32,
}

const FM_YEAR: u32 = 1;
const FM_MONTH: u32 = 2;
const FM_DAY: u32 = 4;

fn field_overflow(date_str: &str) -> PgError {
    dt_parse_error(&DtErr::FieldOverflow, date_str, "timestamp")
}

fn isoweekdate2date(isoweek: i32, wday: i32, year: i32) -> Result<(i32, i32, i32)> {
    let mut jday = calendar::isoweek2j(year, isoweek)?;
    // Gregorian week start (Sunday=1) to ISO week start (Monday=1).
    if wday > 1 {
        jday = jday.wrapping_add(wday.wrapping_sub(2));
    } else {
        jday = jday.wrapping_add(6);
    }
    Ok(calendar::j2date(jday))
}

/// Port of `do_to_timestamp` (non-standard mode).
fn do_to_timestamp(
    date_str: &str,
    fmt: &str,
    setting: &TimeZoneSetting,
    abbrev_set: TzAbbrevSet,
) -> Result<ParsedDateTime> {
    let nodes = if fmt.is_empty() { Vec::new() } else { parse_dch_format(fmt)? };
    timestamp_from_nodes(date_str, &nodes, false, setting, abbrev_set)
}

/// A value read with a format template in standard mode (PG `parse_datetime`): the format's fields
/// decide which of date, time and time zone it has.
pub(crate) struct Templated {
    pub dated: bool,
    pub timed: bool,
    pub zoned: bool,
    pub date: (i32, i32, i32),
    pub time: (i32, i32, i32, i32),
    /// Seconds west of UTC, when the input carried a zone.
    pub west: i32,
    pub precision: i32,
}

pub(crate) fn parse_templated(
    input: &str,
    fmt: &str,
    setting: &TimeZoneSetting,
    abbrev_set: TzAbbrevSet,
) -> Result<Templated> {
    let nodes = parse_format(fmt, true, true, &mut |_| Ok(()))?;
    let (mut dated, mut timed, mut zoned) = (false, false, false);
    for node in &nodes {
        let Node::Action { key, .. } = node else { continue };
        match DCH_KEYWORDS[*key].id {
            Dch::FX | Dch::Q => {}
            Dch::A_M | Dch::P_M | Dch::a_m | Dch::p_m | Dch::AM | Dch::PM | Dch::am | Dch::pm => timed = true,
            Dch::HH | Dch::HH12 | Dch::HH24 | Dch::MI | Dch::SS | Dch::SsssUpper | Dch::MS | Dch::US => timed = true,
            Dch::FF1 | Dch::FF2 | Dch::FF3 | Dch::FF4 | Dch::FF5 | Dch::FF6 => timed = true,
            Dch::TZ | Dch::OF | Dch::TzhUpper | Dch::TzmUpper => zoned = true,
            _ => dated = true,
        }
    }
    let p = timestamp_from_nodes(input, &nodes, true, setting, abbrev_set)?;
    let invalid = |msg: &str| PgError::new(SqlState::INVALID_DATETIME_FORMAT, msg);
    if !dated && !timed {
        return Err(invalid("datetime format is not dated and not timed"));
    }
    if zoned && !timed {
        return Err(invalid("datetime format is zoned but not timed"));
    }
    Ok(Templated {
        dated,
        timed,
        zoned,
        date: (p.year, p.mon, p.mday),
        time: (p.hour, p.min, p.sec, p.fsec as i32),
        west: p.tz_west,
        precision: p.fprec,
    })
}

fn resolve_year_field(tmfc: &mut FromChar, date_str: &str) -> Result<Option<i32>> {
    if tmfc.year != 0 {
        // If CC and YY (or Y) are provided, use YY as 2 low-order digits for the year in the century.
        let mut tm_year;
        if tmfc.cc != 0 && tmfc.yysz <= 2 {
            if tmfc.bc != 0 {
                tmfc.cc = tmfc.cc.wrapping_neg();
            }
            tm_year = tmfc.year % 100;
            if tm_year != 0 {
                if tmfc.cc >= 0 {
                    let tmp = (tmfc.cc - 1)
                        .checked_mul(100)
                        .and_then(|t| tm_year.checked_add(t));
                    tm_year = tmp.ok_or_else(|| field_overflow(date_str))?;
                } else {
                    let tmp = (tmfc.cc + 1)
                        .checked_mul(100)
                        .and_then(|t| t.checked_sub(tm_year))
                        .and_then(|t| t.checked_add(1));
                    tm_year = tmp.ok_or_else(|| field_overflow(date_str))?;
                }
            } else {
                // Century year for dates ending in "00".
                tm_year = tmfc
                    .cc
                    .wrapping_mul(100)
                    .wrapping_add(if tmfc.cc >= 0 { 0 } else { 1 });
            }
        } else {
            // A 4-digit year wins over CC.
            tm_year = tmfc.year;
            if tmfc.bc != 0 {
                tm_year = tm_year.wrapping_neg();
            }
            if tm_year < 0 {
                tm_year += 1;
            }
        }
        Ok(Some(tm_year))
    } else if tmfc.cc != 0 {
        // Use the first year of the century.
        if tmfc.bc != 0 {
            tmfc.cc = tmfc.cc.wrapping_neg();
        }
        let tm_year = if tmfc.cc >= 0 {
            let t = (tmfc.cc - 1)
                .checked_mul(100)
                .and_then(|t| t.checked_add(1));
            t.ok_or_else(|| field_overflow(date_str))?
        } else {
            let t = tmfc.cc.checked_mul(100).and_then(|t| t.checked_add(1));
            t.ok_or_else(|| field_overflow(date_str))?
        };
        Ok(Some(tm_year))
    } else {
        Ok(None)
    }
}

fn resolve_doy(
    tmfc: &FromChar,
    tm_year: &mut i32,
    tm_mon: &mut i32,
    tm_mday: &mut i32,
    fmask: &mut u32,
) -> Result<()> {
    // The month and day have not been set: use the day-of-year field to populate them.
    if *tm_year == 0 && tmfc.bc == 0 {
        return Err(fmt_err(
            "cannot calculate day of year without year information",
        ));
    }
    if tmfc.mode == Some(DateMode::IsoWeek) {
        let j0 = calendar::isoweek2j(*tm_year, 1)? - 1;
        let (y, m, d) = calendar::j2date(j0.wrapping_add(tmfc.ddd));
        *tm_year = y;
        *tm_mon = m;
        *tm_mday = d;
        *fmask |= FM_YEAR | FM_MONTH | FM_DAY;
    } else {
        const YSUM: [[i32; 13]; 2] = [
            [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365],
            [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335, 366],
        ];
        let y = &YSUM[usize::from(calendar::is_leap(*tm_year))];
        let mut i = 1usize;
        while i <= 12 {
            if tmfc.ddd <= y[i] {
                break;
            }
            i += 1;
        }
        if *tm_mon <= 1 {
            *tm_mon = i as i32;
        }
        if *tm_mday <= 1 {
            *tm_mday = tmfc.ddd - y[i - 1];
        }
        *fmask |= FM_MONTH | FM_DAY;
    }
    Ok(())
}

struct ResolvedTz {
    has_tz: bool,
    tz_west: i32,
    dyn_tz: Option<(String, bool)>,
}

fn resolve_tz(tmfc: &FromChar, date_str: &str) -> Result<ResolvedTz> {
    if tmfc.tzsign != 0 {
        // TZH and/or TZM fields.
        if tmfc.tzh < 0 || tmfc.tzh > 15 || tmfc.tzm < 0 || tmfc.tzm >= 60 {
            return Err(dt_parse_error(
                &DtErr::TzDispOverflow,
                date_str,
                "timestamp",
            ));
        }
        let mut tz_west = (tmfc.tzh * 60 + tmfc.tzm) * 60;
        if tmfc.tzsign > 0 {
            tz_west = -tz_west;
        }
        Ok(ResolvedTz {
            has_tz: true,
            tz_west,
            dyn_tz: None,
        })
    } else if tmfc.has_tz {
        Ok(ResolvedTz {
            has_tz: true,
            tz_west: -tmfc.gmtoffset,
            dyn_tz: tmfc.dyn_tz.clone(),
        })
    } else {
        Ok(ResolvedTz {
            has_tz: false,
            tz_west: 0,
            dyn_tz: None,
        })
    }
}

fn timestamp_from_nodes(
    date_str: &str,
    nodes: &[Node],
    std: bool,
    setting: &TimeZoneSetting,
    abbrev_set: TzAbbrevSet,
) -> Result<ParsedDateTime> {
    let mut tm_year = 0i32;
    let mut tm_mon = 1i32;
    let mut tm_mday = 1i32;
    let mut tm_hour = 0i32;
    let mut tm_min = 0i32;
    let mut tm_sec = 0i32;
    let mut fsec: i64 = 0;
    let mut fmask: u32 = 0;
    let mut tmfc = FromChar::default();

    if !nodes.is_empty() {
        tmfc = dch_from_char(nodes, date_str.as_bytes(), std, setting, abbrev_set)?;
    }

    if tmfc.ssss != 0 {
        let mut x = tmfc.ssss;
        tm_hour = x / 3600;
        x %= 3600;
        tm_min = x / 60;
        x %= 60;
        tm_sec = x;
    }
    if tmfc.ss != 0 {
        tm_sec = tmfc.ss;
    }
    if tmfc.mi != 0 {
        tm_min = tmfc.mi;
    }
    if tmfc.hh != 0 {
        tm_hour = tmfc.hh;
    }

    if tmfc.clock12 {
        if !(1..=12).contains(&tm_hour) {
            return Err(fmt_err(format!(
                "hour \"{tm_hour}\" is invalid for the 12-hour clock"
            ))
            .with_hint("Use the 24-hour clock, or give an hour between 1 and 12."));
        }
        if tmfc.pm != 0 && tm_hour < 12 {
            tm_hour += 12;
        } else if tmfc.pm == 0 && tm_hour == 12 {
            tm_hour = 0;
        }
    }

    if let Some(y) = resolve_year_field(&mut tmfc, date_str)? {
        tm_year = y;
        fmask |= FM_YEAR;
    }

    if tmfc.j != 0 {
        let (y, m, d) = calendar::j2date(tmfc.j);
        tm_year = y;
        tm_mon = m;
        tm_mday = d;
        fmask |= FM_YEAR | FM_MONTH | FM_DAY;
    }

    if tmfc.ww != 0 {
        if tmfc.mode == Some(DateMode::IsoWeek) {
            // Without a day of week the date is left at the Monday of the ISO week.
            let (y, m, d) = if tmfc.d != 0 {
                isoweekdate2date(tmfc.ww, tmfc.d, tm_year)?
            } else {
                calendar::j2date(calendar::isoweek2j(tm_year, tmfc.ww)?)
            };
            tm_year = y;
            tm_mon = m;
            tm_mday = d;
            fmask |= FM_YEAR | FM_MONTH | FM_DAY;
        } else {
            let t = tmfc
                .ww
                .checked_sub(1)
                .and_then(|t| t.checked_mul(7))
                .and_then(|t| t.checked_add(1));
            tmfc.ddd = t.ok_or_else(|| field_overflow(date_str))?;
        }
    }

    if tmfc.w != 0 {
        let t = tmfc
            .w
            .checked_sub(1)
            .and_then(|t| t.checked_mul(7))
            .and_then(|t| t.checked_add(1));
        tmfc.dd = t.ok_or_else(|| field_overflow(date_str))?;
    }
    if tmfc.dd != 0 {
        tm_mday = tmfc.dd;
        fmask |= FM_DAY;
    }
    if tmfc.mm != 0 {
        tm_mon = tmfc.mm;
        fmask |= FM_MONTH;
    }

    if tmfc.ddd != 0 && (tm_mon <= 1 || tm_mday <= 1) {
        resolve_doy(&tmfc, &mut tm_year, &mut tm_mon, &mut tm_mday, &mut fmask)?;
    }

    if tmfc.ms != 0 {
        let t = tmfc
            .ms
            .checked_mul(1000)
            .and_then(|t| i32::try_from(i64::from(t) + fsec).ok());
        fsec = i64::from(t.ok_or_else(|| field_overflow(date_str))?);
    }
    if tmfc.us != 0 {
        fsec += i64::from(tmfc.us);
    }
    let fprec = tmfc.ff;

    // Range-check date fields according to the bit mask computed above (ValidateDate, isjulian).
    if fmask != 0 {
        let bad = (fmask & FM_MONTH != 0 && !(1..=12).contains(&tm_mon))
            || (fmask & FM_DAY != 0 && !(1..=31).contains(&tm_mday))
            || (fmask & (FM_YEAR | FM_MONTH | FM_DAY) == (FM_YEAR | FM_MONTH | FM_DAY)
                && tm_mday > calendar::days_in_month(tm_year, tm_mon));
        if bad {
            return Err(field_overflow(date_str));
        }
    }

    // Range-check time fields too.
    if !(0..24).contains(&tm_hour)
        || !(0..60).contains(&tm_min)
        || !(0..60).contains(&tm_sec)
        || !(0..1_000_000).contains(&fsec)
    {
        return Err(field_overflow(date_str));
    }

    let tz = resolve_tz(&tmfc, date_str)?;

    Ok(ParsedDateTime {
        year: tm_year,
        mon: tm_mon,
        mday: tm_mday,
        hour: tm_hour,
        min: tm_min,
        sec: tm_sec,
        fsec,
        has_tz: tz.has_tz,
        tz_west: tz.tz_west,
        dyn_tz: tz.dyn_tz,
        fprec,
    })
}

pub(super) fn to_timestamp(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let date_str = arg_text(args, 0)?;
    let fmt = arg_text(args, 1)?;
    let p = do_to_timestamp(date_str, fmt, &ctx.io.time_zone, ctx.io.timezone_abbreviations)?;
    let tm = Tm {
        year: p.year,
        mon: p.mon,
        mday: p.mday,
        hour: p.hour,
        min: p.min,
        sec: p.sec,
        fsec: p.fsec as i32,
        ..Tm::default()
    };
    let west = if let Some((word, session)) = &p.dyn_tz {
        // DetermineTimeZoneAbbrevOffset: what the abbreviation meant at the local time of the fields.
        let local = calendar::tm2timestamp(&tm, None)?;
        -tz::dyn_abbrev_offset_at_local_in(
            &ctx.io.time_zone,
            ctx.io.timezone_abbreviations,
            word,
            *session,
            local,
        )?
    } else if p.has_tz {
        p.tz_west
    } else {
        // DetermineTimeZoneOffset: interpret the fields in the session zone.
        let local = calendar::tm2timestamp(&tm, None)?;
        -tz::offset_at_local(&ctx.io.time_zone, local)?
    };
    let mut result = calendar::tm2timestamp(&tm, Some(west))?;
    if p.fprec != 0 {
        result = adjust_timestamp_precision(result, p.fprec)?;
    }
    Ok(Datum::TimestampTz(result))
}

pub(super) fn to_date(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let date_str = arg_text(args, 0)?;
    let fmt = arg_text(args, 1)?;
    let p = do_to_timestamp(date_str, fmt, &ctx.io.time_zone, ctx.io.timezone_abbreviations)?;
    let out_of_range_date = || {
        PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            format!("date out of range: \"{date_str}\""),
        )
    };
    // IS_VALID_JULIAN: prevent overflow in the Julian-day routines.
    let (y, m) = (p.year, p.mon);
    let valid_julian =
        (y > -4713 || (y == -4713 && m >= 11)) && (y < 5_874_898 || (y == 5_874_898 && m < 6));
    if !valid_julian {
        return Err(out_of_range_date());
    }
    let result = calendar::date2j(p.year, p.mon, p.mday) - POSTGRES_EPOCH_JDATE;
    // IS_VALID_DATE
    if !((DATETIME_MIN_JULIAN - POSTGRES_EPOCH_JDATE)..(DATE_END_JULIAN - POSTGRES_EPOCH_JDATE)).contains(&result)
    {
        return Err(out_of_range_date());
    }
    Ok(Datum::Date(result))
}
