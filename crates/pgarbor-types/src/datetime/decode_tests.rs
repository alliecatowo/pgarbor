use super::*;
use crate::context::{DateOrder, IoConfig};
use crate::registry::builtin_env;

fn run_dt(s: &str, order: DateOrder, now: Option<i64>) -> std::result::Result<Decoded, DtErr> {
    let cfg = IoConfig { date_order: order, ..IoConfig::default() };
    let mut ctx = IoCtx::new(builtin_env(), &cfg);
    ctx.now = now;
    let fields = parse_datetime(s).unwrap().unwrap();
    decode_date_time(&fields, &ctx).unwrap()
}
fn dt(s: &str) -> std::result::Result<Decoded, DtErr> {
    run_dt(s, DateOrder::Mdy, None)
}
fn tmo(s: &str) -> std::result::Result<Decoded, DtErr> {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    let fields = parse_datetime(s).unwrap().unwrap();
    decode_time_only(&fields, &ctx).unwrap()
}

#[test]
fn dateless_abbreviation_of_the_session_zone() {
    let timezone = crate::datetime::tz::parse_timezone_setting("America/New_York").unwrap();
    let cfg = IoConfig { time_zone: timezone, ..IoConfig::default() };
    let mut ctx = IoCtx::new(builtin_env(), &cfg);
    ctx.now = Some(0);
    let fields = parse_datetime("12:00 EST").unwrap().unwrap();
    assert_eq!(decode_time_only(&fields, &ctx).unwrap().unwrap().tz, Some(5 * 3600));
}

#[test]
fn iso_date() {
    let d = dt("2024-02-29").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (2024, 2, 29));
    assert_eq!(d.tz, None);
    assert_eq!(d.kind, DateTimeKind::Date);
}

#[test]
fn month_overflow() {
    assert_eq!(dt("2020-13-01"), Err(DtErr::MdFieldOverflow));
    assert_eq!(dt("2023-02-29"), Err(DtErr::FieldOverflow));
}

#[test]
fn bad_syntax() {
    assert_eq!(dt("x"), Err(DtErr::BadFormat));
    assert_eq!(tmo("x"), Err(DtErr::BadFormat));
}

#[test]
fn time_range() {
    assert_eq!(tmo("25:00"), Err(DtErr::FieldOverflow));
    assert!(tmo("24:00:00").is_ok());
    assert_eq!(tmo("24:00:01"), Err(DtErr::FieldOverflow));
    assert!(tmo("23:59:60").is_ok());
}

#[test]
fn date_order() {
    let d = run_dt("01/02/2024", DateOrder::Mdy, None).unwrap();
    assert_eq!((d.tm.mon, d.tm.mday, d.tm.year), (1, 2, 2024));
    let d = run_dt("01/02/2024", DateOrder::Dmy, None).unwrap();
    assert_eq!((d.tm.mon, d.tm.mday, d.tm.year), (2, 1, 2024));
    let d = run_dt("24/01/02", DateOrder::Ymd, None).unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (2024, 1, 2));
}

#[test]
fn iso_t_zulu() {
    let d = dt("2024-02-29T13:01:02Z").unwrap();
    assert_eq!(d.tz, Some(0));
    assert_eq!((d.tm.hour, d.tm.min, d.tm.sec), (13, 1, 2));
}

#[test]
fn numeric_zone_sign_is_west() {
    let d = dt("2024-02-29 13:01:02.5+02").unwrap();
    assert_eq!(d.tz, Some(-7200));
    assert_eq!(d.tm.fsec, 500_000);
    let d = dt("1999-01-08 04:05:06 -8:00").unwrap();
    assert_eq!(d.tz, Some(8 * 3600));
    assert_eq!(dt("2020-01-01 00:00 +16:00"), Err(DtErr::TzDispOverflow));
}

#[test]
fn numeric_zone_strings_follow_decode_timezone() {
    // PG `make_timestamptz` accepts the trailing-colon and bare-minute forms (seconds WEST).
    assert_eq!(decode_numeric_zone("+1:").unwrap(), Ok(-3600));
    assert_eq!(decode_numeric_zone("+1:0").unwrap(), Ok(-3600));
    assert_eq!(decode_numeric_zone("+100").unwrap(), Ok(-3600));
    assert_eq!(decode_numeric_zone("+10:00:1").unwrap(), Ok(-(10 * 3600 + 1)));
    assert_eq!(decode_numeric_zone("+16").unwrap(), Err(DtErr::TzDispOverflow));
    assert_eq!(decode_numeric_zone("PST8PDT").unwrap(), Err(DtErr::BadFormat));
}

#[test]
fn bc_year() {
    let d = dt("0044-03-15 BC").unwrap();
    assert_eq!(d.tm.year, -43);
    assert_eq!(dt("0000-01-01"), Err(DtErr::FieldOverflow));
    assert_eq!(dt("0001-01-01 BC").unwrap().tm.year, 0);
}

#[test]
fn meridian() {
    assert_eq!(tmo("12:00 pm").unwrap().tm.hour, 12);
    assert_eq!(tmo("12:00 am").unwrap().tm.hour, 0);
    assert_eq!(tmo("01:30 pm").unwrap().tm.hour, 13);
    assert_eq!(tmo("13:00 pm"), Err(DtErr::FieldOverflow));
}

#[test]
fn unknown_zone_name() {
    assert_eq!(dt("2020-01-01 00:00 Mars/Base"), Err(DtErr::BadTimezone("mars/base".to_string())));
}

#[test]
fn specials() {
    assert_eq!(dt("epoch").unwrap().kind, DateTimeKind::Epoch);
    assert_eq!(dt("infinity").unwrap().kind, DateTimeKind::Late);
    assert_eq!(dt("-infinity").unwrap().kind, DateTimeKind::Early);
    assert_eq!(dt("epoch 2020-01-01"), Err(DtErr::BadFormat));
}

#[test]
fn now_needs_clock() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    let fields = parse_datetime("today").unwrap().unwrap();
    let e = decode_date_time(&fields, &ctx).unwrap_err();
    assert!(e.is_unimplemented());
}

#[test]
fn today_tomorrow_yesterday() {
    // now = 2000-01-01 00:00:00 UTC
    let t = run_dt("today", DateOrder::Mdy, Some(0)).unwrap();
    assert_eq!((t.tm.year, t.tm.mon, t.tm.mday), (2000, 1, 1));
    let t = run_dt("tomorrow", DateOrder::Mdy, Some(0)).unwrap();
    assert_eq!((t.tm.year, t.tm.mon, t.tm.mday), (2000, 1, 2));
    let t = run_dt("yesterday", DateOrder::Mdy, Some(0)).unwrap();
    assert_eq!((t.tm.year, t.tm.mon, t.tm.mday), (1999, 12, 31));
    let n = run_dt("now", DateOrder::Mdy, Some(0)).unwrap();
    assert_eq!(n.kind, DateTimeKind::Now);
    assert_eq!(n.tz, Some(0));
}

#[test]
fn text_months() {
    let d = dt("January 8, 1999").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (1999, 1, 8));
    let d = dt("8-Jan-1999").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (1999, 1, 8));
    let d = dt("1999-Jan-08").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (1999, 1, 8));
}

#[test]
fn concatenated_forms() {
    let d = dt("19990108").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (1999, 1, 8));
    let d = dt("990108").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (1999, 1, 8));
    let d = dt("20011225T040506").unwrap();
    assert_eq!((d.tm.year, d.tm.hour, d.tm.min, d.tm.sec), (2001, 4, 5, 6));
    let d = dt("1999-01-08 040506").unwrap();
    assert_eq!((d.tm.hour, d.tm.min, d.tm.sec), (4, 5, 6));
}

#[test]
fn day_of_year_and_julian() {
    let d = dt("2024.060").unwrap();
    assert_eq!((d.tm.mon, d.tm.mday), (2, 29));
    let d = dt("J2451545").unwrap();
    assert_eq!((d.tm.year, d.tm.mon, d.tm.mday), (2000, 1, 1));
}

#[test]
fn two_digit_year() {
    assert_eq!(dt("1/2/69").unwrap().tm.year, 2069);
    assert_eq!(dt("1/2/70").unwrap().tm.year, 1970);
}

#[test]
fn fraction_rounds() {
    let d = dt("2020-01-01 00:00:00.123456789").unwrap();
    assert_eq!(d.tm.fsec, 123_457);
}

#[test]
fn allballs() {
    let d = tmo("allballs").unwrap();
    assert_eq!((d.tm.hour, d.tm.min, d.tm.sec), (0, 0, 0));
    assert_eq!(d.tz, Some(0));
}

#[test]
fn time_without_date_is_bad_for_datetime() {
    assert_eq!(dt("12:00"), Err(DtErr::BadFormat));
}

#[test]
fn timezone_decoder() {
    assert_eq!(decode_timezone("+05:30").ok(), Some(-19800));
    assert_eq!(decode_timezone("-0800").ok(), Some(28800));
    assert_eq!(decode_timezone("+5").ok(), Some(-18000));
    assert!(decode_timezone("+16").is_err());
    assert!(decode_timezone("05").is_err());
}
