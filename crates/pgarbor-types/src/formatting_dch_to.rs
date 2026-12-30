use super::keywords::{DCH_KEYWORDS, Dch, Node, parse_dch_format};
use super::{
    DAYS_FULL, DAYS_SHORT, MONTHS_ABBR, MONTHS_FULL, RM_MONTHS_LOWER, RM_MONTHS_UPPER, S_FM, S_TM,
    apply_th, arg, arg_text, asc_initcap_like, fmt_err, zpad,
};
use crate::context::FuncCtx;
use crate::datetime::{Tm, calendar};
use crate::datum::{Datum, type_mismatch};
use pgarbor_common::{PgError, Result};

// ---------------------------------------------------------------------------------------------
// Datetime to_char (`DCH_to_char`)
// ---------------------------------------------------------------------------------------------

/// Broken-down input of `DCH_to_char` (`TmToChar`).
#[derive(Clone, Debug, Default)]
struct TmToChar {
    year: i32,
    mon: i32,
    mday: i32,
    hour: i64,
    min: i32,
    sec: i32,
    yday: i32,
    wday: i32,
    /// Seconds EAST of UTC.
    gmtoff: i32,
    fsec: i32,
    tzn: Option<String>,
}

impl TmToChar {
    fn zero() -> TmToChar {
        TmToChar {
            mon: 1,
            mday: 1,
            ..TmToChar::default()
        }
    }
    fn from_tm(t: &Tm) -> TmToChar {
        TmToChar {
            year: t.year,
            mon: t.mon,
            mday: t.mday,
            hour: i64::from(t.hour),
            min: t.min,
            sec: t.sec,
            yday: t.yday,
            wday: t.wday,
            gmtoff: 0,
            fsec: t.fsec,
            tzn: None,
        }
    }
}

/// ISO week-numbering year, week and day of that year for the fields of an interval, which name
/// no calendar date: PostgreSQL runs its Julian arithmetic on them unchecked.
fn interval_iso_date(year: i32, mon: i32, mday: i32) -> (i32, i32, i32) {
    // Julian day of the Monday of week 1.
    let week1 = |year: i32| {
        let day4 = calendar::date2j(year, 1, 4);
        day4.wrapping_sub(day4.rem_euclid(7))
    };
    let day = calendar::date2j(year, mon, mday);
    let mut iso_year = year;
    if day < week1(year) {
        iso_year = year.wrapping_sub(1);
    } else if day.wrapping_sub(week1(year)) / 7 >= 51 && day >= week1(year.wrapping_add(1)) {
        iso_year = year.wrapping_add(1);
    }
    let since = day.wrapping_sub(week1(iso_year));
    (iso_year, since / 7 + 1, since.wrapping_add(1))
}

/// `ADJUST_YEAR`.
fn adjust_year(year: i32, is_interval: bool) -> i32 {
    if is_interval {
        year
    } else if year <= 0 {
        year.wrapping_sub(1).wrapping_neg()
    } else {
        year
    }
}

fn invalid_for_interval() -> PgError {
    fmt_err("invalid format specification for an interval value")
        .with_hint("Intervals are not tied to specific calendar dates.")
}

/// Fixed-width number helper: width for FM / non-negative / negative values.
fn fixed_width(fm: bool, neg_ok: bool, pos: usize, neg: usize) -> usize {
    if fm {
        0
    } else if neg_ok {
        pos
    } else {
        neg
    }
}

fn ensure_not_interval(is_interval: bool) -> Result<()> {
    if is_interval {
        return Err(invalid_for_interval());
    }
    Ok(())
}

fn dch_to_char(nodes: &[Node], is_interval: bool, tm: &TmToChar) -> Result<String> {
    let mut out = String::new();
    let pm = tm.hour % 24 >= 12;
    for n in nodes {
        let (ki, sfx) = match n {
            Node::Lit { text, .. } => {
                out.push_str(text);
                continue;
            }
            Node::Action { key, suffix } => (*key, *suffix),
        };
        let id = DCH_KEYWORDS[ki].id;
        let fm = sfx & S_FM != 0;
        let tmode = sfx & S_TM != 0;
        match id {
            Dch::A_M | Dch::P_M => out.push_str(if pm { "P.M." } else { "A.M." }),
            Dch::AM | Dch::PM => out.push_str(if pm { "PM" } else { "AM" }),
            Dch::a_m | Dch::p_m => out.push_str(if pm { "p.m." } else { "a.m." }),
            Dch::am | Dch::pm => out.push_str(if pm { "pm" } else { "am" }),
            Dch::HH | Dch::HH12 => {
                let h = tm.hour % 12;
                let v = if h == 0 { 12 } else { h };
                let t = zpad(v, fixed_width(fm, tm.hour >= 0, 2, 3));
                out.push_str(&apply_th(sfx, t)?);
            }
            Dch::HH24 => {
                let t = zpad(tm.hour, fixed_width(fm, tm.hour >= 0, 2, 3));
                out.push_str(&apply_th(sfx, t)?);
            }
            Dch::MI => {
                let t = zpad(i64::from(tm.min), fixed_width(fm, tm.min >= 0, 2, 3));
                out.push_str(&apply_th(sfx, t)?);
            }
            Dch::SS => {
                let t = zpad(i64::from(tm.sec), fixed_width(fm, tm.sec >= 0, 2, 3));
                out.push_str(&apply_th(sfx, t)?);
            }
            Dch::FF1 => out.push_str(&apply_th(sfx, format!("{:01}", tm.fsec / 100_000))?),
            Dch::FF2 => out.push_str(&apply_th(sfx, format!("{:02}", tm.fsec / 10_000))?),
            Dch::FF3 | Dch::MS => out.push_str(&apply_th(sfx, format!("{:03}", tm.fsec / 1_000))?),
            Dch::FF4 => out.push_str(&apply_th(sfx, format!("{:04}", tm.fsec / 100))?),
            Dch::FF5 => out.push_str(&apply_th(sfx, format!("{:05}", tm.fsec / 10))?),
            Dch::FF6 | Dch::US => out.push_str(&apply_th(sfx, format!("{:06}", tm.fsec))?),
            Dch::SsssUpper => {
                let v = tm.hour * 3600 + i64::from(tm.min) * 60 + i64::from(tm.sec);
                out.push_str(&apply_th(sfx, v.to_string())?);
            }
            Dch::tz => {
                ensure_not_interval(is_interval)?;
                if let Some(z) = &tm.tzn {
                    out.push_str(&z.to_ascii_lowercase());
                }
            }
            Dch::TZ => {
                ensure_not_interval(is_interval)?;
                if let Some(z) = &tm.tzn {
                    out.push_str(z);
                }
            }
            Dch::TzhUpper => {
                ensure_not_interval(is_interval)?;
                let sign = if tm.gmtoff >= 0 { '+' } else { '-' };
                out.push_str(&format!("{}{:02}", sign, tm.gmtoff.unsigned_abs() / 3600));
            }
            Dch::TzmUpper => {
                ensure_not_interval(is_interval)?;
                out.push_str(&format!("{:02}", (tm.gmtoff.unsigned_abs() % 3600) / 60));
            }
            Dch::OF => {
                ensure_not_interval(is_interval)?;
                let sign = if tm.gmtoff >= 0 { '+' } else { '-' };
                let width = if fm { 0 } else { 2 };
                let a = tm.gmtoff.unsigned_abs();
                out.push(sign);
                out.push_str(&format!("{:0width$}", a / 3600, width = width));
                if !a.is_multiple_of(3600) {
                    out.push_str(&format!(":{:02}", (a % 3600) / 60));
                }
            }
            Dch::A_D
            | Dch::B_C
            | Dch::AD
            | Dch::BC
            | Dch::a_d
            | Dch::b_c
            | Dch::ad
            | Dch::bc
            | Dch::MonthUpper
            | Dch::Month
            | Dch::month
            | Dch::MonUpper
            | Dch::Mon
            | Dch::mon
            | Dch::MM
            | Dch::DayUpper
            | Dch::Day
            | Dch::day
            | Dch::DY
            | Dch::Dy
            | Dch::dy
            | Dch::DddUpper
            | Dch::IdddUpper
            | Dch::DD
            | Dch::D
            | Dch::ID
            | Dch::WW
            | Dch::IW
            | Dch::Q
            | Dch::CC
            | Dch::Y_YYY
            | Dch::YyyyUpper
            | Dch::IyyyUpper
            | Dch::YyyUpper
            | Dch::IyyUpper
            | Dch::YY
            | Dch::IY
            | Dch::Y
            | Dch::I
            | Dch::RM
            | Dch::rm
            | Dch::W
            | Dch::J
            | Dch::FX => dch_to_char_date_field(id, sfx, fm, tmode, is_interval, tm, &mut out)?,
        }
    }
    Ok(out)
}

fn dch_to_char_date_field(
    id: Dch,
    sfx: u8,
    fm: bool,
    tmode: bool,
    is_interval: bool,
    tm: &TmToChar,
    out: &mut String,
) -> Result<()> {
    match id {
        Dch::A_D | Dch::B_C => {
            ensure_not_interval(is_interval)?;
            out.push_str(if tm.year <= 0 { "B.C." } else { "A.D." });
        }
        Dch::AD | Dch::BC => {
            ensure_not_interval(is_interval)?;
            out.push_str(if tm.year <= 0 { "BC" } else { "AD" });
        }
        Dch::a_d | Dch::b_c => {
            ensure_not_interval(is_interval)?;
            out.push_str(if tm.year <= 0 { "b.c." } else { "a.d." });
        }
        Dch::ad | Dch::bc => {
            ensure_not_interval(is_interval)?;
            out.push_str(if tm.year <= 0 { "bc" } else { "ad" });
        }
        Dch::MonthUpper | Dch::Month | Dch::month => {
            ensure_not_interval(is_interval)?;
            if tm.mon == 0 {
                return Ok(());
            }
            let Some(name) = MONTHS_FULL.get((tm.mon - 1) as usize) else {
                return Ok(());
            };
            let mode = match id {
                Dch::MonthUpper => 0,
                Dch::Month => 1,
                _ => 2,
            };
            let t = asc_initcap_like(name, mode);
            if fm || tmode {
                out.push_str(&t);
            } else {
                out.push_str(&format!("{t:<9}"));
            }
        }
        Dch::MonUpper | Dch::Mon | Dch::mon => {
            ensure_not_interval(is_interval)?;
            if tm.mon == 0 {
                return Ok(());
            }
            let Some(name) = MONTHS_ABBR.get((tm.mon - 1) as usize) else {
                return Ok(());
            };
            let mode = match id {
                Dch::MonUpper => 0,
                Dch::Mon => 1,
                _ => 2,
            };
            out.push_str(&asc_initcap_like(name, mode));
        }
        Dch::MM => {
            let t = zpad(i64::from(tm.mon), fixed_width(fm, tm.mon >= 0, 2, 3));
            out.push_str(&apply_th(sfx, t)?);
        }
        Dch::DayUpper | Dch::Day | Dch::day => {
            ensure_not_interval(is_interval)?;
            let Some(name) = DAYS_FULL.get(tm.wday as usize) else {
                return Ok(());
            };
            let mode = match id {
                Dch::DayUpper => 0,
                Dch::Day => 1,
                _ => 2,
            };
            let t = asc_initcap_like(name, mode);
            if fm || tmode {
                out.push_str(&t);
            } else {
                out.push_str(&format!("{t:<9}"));
            }
        }
        Dch::DY | Dch::Dy | Dch::dy => {
            ensure_not_interval(is_interval)?;
            let Some(name) = DAYS_SHORT.get(tm.wday as usize) else {
                return Ok(());
            };
            let mode = match id {
                Dch::DY => 0,
                Dch::Dy => 1,
                _ => 2,
            };
            out.push_str(&asc_initcap_like(name, mode));
        }
        Dch::DddUpper | Dch::IdddUpper => {
            let v = if id == Dch::DddUpper {
                tm.yday
            } else if is_interval {
                interval_iso_date(tm.year, tm.mon, tm.mday).2
            } else {
                calendar::iso_fields(tm.year, tm.mon, tm.mday).2 as i32
            };
            out.push_str(&apply_th(sfx, zpad(i64::from(v), if fm { 0 } else { 3 }))?);
        }
        Dch::DD => {
            out.push_str(&apply_th(
                sfx,
                zpad(i64::from(tm.mday), if fm { 0 } else { 2 }),
            )?);
        }
        Dch::D => {
            ensure_not_interval(is_interval)?;
            out.push_str(&apply_th(sfx, (tm.wday + 1).to_string())?);
        }
        Dch::ID => {
            ensure_not_interval(is_interval)?;
            let v = if tm.wday == 0 { 7 } else { tm.wday };
            out.push_str(&apply_th(sfx, v.to_string())?);
        }
        Dch::WW => {
            let v = tm.yday.wrapping_sub(1) / 7 + 1;
            out.push_str(&apply_th(sfx, zpad(i64::from(v), if fm { 0 } else { 2 }))?);
        }
        Dch::IW => {
            let v = if is_interval {
                interval_iso_date(tm.year, tm.mon, tm.mday).1
            } else {
                calendar::date2isoweek(tm.year, tm.mon, tm.mday)?
            };
            out.push_str(&apply_th(sfx, zpad(i64::from(v), if fm { 0 } else { 2 }))?);
        }
        Dch::Q => {
            if tm.mon == 0 {
                return Ok(());
            }
            out.push_str(&apply_th(
                sfx,
                (tm.mon.wrapping_sub(1) / 3 + 1).to_string(),
            )?);
        }
        Dch::CC => {
            let i = if is_interval {
                tm.year / 100
            } else if tm.year > 0 {
                (tm.year - 1) / 100 + 1
            } else {
                tm.year / 100 - 1
            };
            let t = if (-99..=99).contains(&i) {
                zpad(i64::from(i), fixed_width(fm, i >= 0, 2, 3))
            } else {
                i.to_string()
            };
            out.push_str(&apply_th(sfx, t)?);
        }
        Dch::Y_YYY => {
            let y = adjust_year(tm.year, is_interval);
            let i = y / 1000;
            let t = format!("{},{:03}", i, y - i * 1000);
            out.push_str(&apply_th(sfx, t)?);
        }
        Dch::YyyyUpper
        | Dch::IyyyUpper
        | Dch::YyyUpper
        | Dch::IyyUpper
        | Dch::YY
        | Dch::IY
        | Dch::Y
        | Dch::I => {
            let iso = matches!(id, Dch::IyyyUpper | Dch::IyyUpper | Dch::IY | Dch::I);
            let y = if iso && is_interval {
                interval_iso_date(tm.year, tm.mon, tm.mday).0
            } else if iso {
                adjust_year(
                    calendar::date2isoyear(tm.year, tm.mon, tm.mday)?,
                    is_interval,
                )
            } else {
                adjust_year(tm.year, is_interval)
            };
            let adj_pos = adjust_year(tm.year, is_interval) >= 0;
            let t = match id {
                Dch::YyyyUpper | Dch::IyyyUpper => zpad(i64::from(y), fixed_width(fm, adj_pos, 4, 5)),
                Dch::YyyUpper | Dch::IyyUpper => {
                    zpad(i64::from(y % 1000), fixed_width(fm, adj_pos, 3, 4))
                }
                Dch::YY | Dch::IY => zpad(i64::from(y % 100), fixed_width(fm, adj_pos, 2, 3)),
                _ => format!("{}", y % 10),
            };
            out.push_str(&apply_th(sfx, t)?);
        }
        Dch::RM | Dch::rm => {
            if tm.mon == 0 && tm.year == 0 {
                return Ok(());
            }
            let months: &[&str; 12] = if id == Dch::RM {
                &RM_MONTHS_UPPER
            } else {
                &RM_MONTHS_LOWER
            };
            let mon = if tm.mon == 0 {
                if tm.year >= 0 { 0 } else { 11 }
            } else if tm.mon < 0 {
                (-(tm.mon + 1)) as usize
            } else {
                (12 - tm.mon) as usize
            };
            let Some(name) = months.get(mon) else {
                return Ok(());
            };
            if fm {
                out.push_str(name);
            } else {
                out.push_str(&format!("{name:<4}"));
            }
        }
        Dch::W => {
            out.push_str(&apply_th(
                sfx,
                (tm.mday.wrapping_sub(1) / 7 + 1).to_string(),
            )?);
        }
        Dch::J => {
            out.push_str(&apply_th(
                sfx,
                calendar::date2j(tm.year, tm.mon, tm.mday).to_string(),
            )?);
        }
        Dch::FX => {}
        _ => {}
    }
    Ok(())
}

fn timestamp_arg(args: &[Datum], i: usize, tz: bool) -> Result<i64> {
    match (arg(args, i)?, tz) {
        (Datum::Timestamp(v), false) => Ok(*v),
        (Datum::TimestampTz(v), true) => Ok(*v),
        (other, false) => Err(type_mismatch("timestamp", other)),
        (other, true) => Err(type_mismatch("timestamptz", other)),
    }
}

pub(super) fn timestamp_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let ts = timestamp_arg(args, 0, false)?;
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() || ts == i64::MAX || ts == i64::MIN {
        return Ok(Datum::Null);
    }
    let t = calendar::timestamp2tm(ts, None)?;
    let tc = TmToChar::from_tm(&t);
    let nodes = parse_dch_format(fmt)?;
    Ok(Datum::Text(dch_to_char(&nodes, false, &tc)?))
}

pub(super) fn timestamptz_to_char(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = timestamp_arg(args, 0, true)?;
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() || ts == i64::MAX || ts == i64::MIN {
        return Ok(Datum::Null);
    }
    let east = crate::datetime::tz::offset_at_utc(&ctx.io.time_zone, ts)?;
    let abbrev = crate::datetime::tz::abbrev_at_utc(&ctx.io.time_zone, ts)?;
    let t = calendar::timestamp2tm(ts, Some(-east))?;
    let mut tc = TmToChar::from_tm(&t);
    tc.gmtoff = east;
    tc.tzn = Some(abbrev);
    let nodes = parse_dch_format(fmt)?;
    Ok(Datum::Text(dch_to_char(&nodes, false, &tc)?))
}

pub(super) fn interval_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let iv = match arg(args, 0)? {
        Datum::Interval(v) => *v,
        other => return Err(type_mismatch("interval", other)),
    };
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() || iv.is_infinite() {
        return Ok(Datum::Null);
    }
    let itm = calendar::interval2itm(&iv)?;
    let mut tc = TmToChar::zero();
    tc.fsec = itm.usec;
    tc.sec = itm.sec;
    tc.min = itm.min;
    tc.hour = itm.hour;
    tc.mday = itm.mday;
    tc.mon = itm.mon;
    tc.year = itm.year;
    // wday is meaningless, yday approximates the total span in days.
    tc.yday = ((i64::from(itm.year) * 12 + i64::from(itm.mon)) * 30 + i64::from(itm.mday)) as i32;
    let nodes = parse_dch_format(fmt)?;
    Ok(Datum::Text(dch_to_char(&nodes, true, &tc)?))
}
