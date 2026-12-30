use super::*;
use super::funcs::{justify_days, justify_hours, justify_interval};
use crate::context::{IoConfig, TestSession};
use crate::registry::builtin_env;

fn parse(s: &str) -> Result<Interval> {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    parse_interval(s, &ctx)
}

fn parse_ty(s: &str, typmod: i32) -> Result<Interval> {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    match input(&ctx, TypeId::new(crate::oids::INTERVAL, typmod), s)? {
        Datum::Interval(v) => Ok(v),
        other => panic!("unexpected {other:?}"),
    }
}

fn show(iv: Interval) -> String {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    output(&ctx, TypeId::INTERVAL, &Datum::Interval(iv)).unwrap()
}

fn p(s: &str) -> Interval {
    parse(s).unwrap()
}

#[test]
fn fractional_years_cascade() {
    assert_eq!(p("1.5 years"), Interval::new(18, 0, 0));
    assert_eq!(show(p("1.5 years")), "1 year 6 mons");
}

#[test]
fn ago_negates() {
    assert_eq!(p("1 day ago"), Interval::new(0, -1, 0));
    assert_eq!(show(p("1 day ago")), "-1 days");
}

#[test]
fn iso8601_designators() {
    let iv = p("P1Y2M3DT4H5M6.7S");
    assert_eq!(iv, Interval::new(14, 3, 4 * 3_600_000_000 + 5 * 60_000_000 + 6_700_000));
    assert_eq!(show(iv), "1 year 2 mons 3 days 04:05:06.7");
}

#[test]
fn iso8601_alternative() {
    let iv = p("P0001-02-03T04:05:06");
    assert_eq!(iv, Interval::new(14, 3, 4 * 3_600_000_000 + 5 * 60_000_000 + 6_000_000));
}

#[test]
fn sql_standard_forms() {
    assert_eq!(show(p("1-2 3 4:05:06")), "1 year 2 mons 3 days 04:05:06");
    assert_eq!(p("1-2"), Interval::new(14, 0, 0));
}

#[test]
fn postgres_syntax() {
    assert_eq!(p("1 year 2 mons 3 days 04:05:06.7"), Interval::new(14, 3, 14_706_700_000));
    assert_eq!(p("@ 1 minute"), Interval::new(0, 0, 60_000_000));
    assert_eq!(p("1 week"), Interval::new(0, 7, 0));
    assert_eq!(p("1 day 02:00"), Interval::new(0, 1, 7_200_000_000));
    assert_eq!(p("2 decades"), Interval::new(240, 0, 0));
    assert_eq!(p("1 century"), Interval::new(1200, 0, 0));
    assert_eq!(p("5 ms"), Interval::new(0, 0, 5_000));
}

#[test]
fn infinities() {
    assert_eq!(p("infinity"), Interval::INFINITY);
    assert_eq!(p("-infinity"), Interval::NEG_INFINITY);
    assert_eq!(show(Interval::INFINITY), "infinity");
    assert_eq!(show(Interval::NEG_INFINITY), "-infinity");
}

#[test]
fn junk_is_22007() {
    let e = parse("x").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_DATETIME_FORMAT);
    assert_eq!(e.message, "invalid input syntax for type interval: \"x\"");
    assert!(parse("1 day day").is_err());
    assert!(parse("1 day 2 days").is_err());
    assert!(parse("").is_err());
}

#[test]
fn overflow_is_22015() {
    let e = parse("99999999999 years").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INTERVAL_FIELD_OVERFLOW);
}

#[test]
fn typmod_second_precision() {
    let tm = (fld::SECOND << 16) | 2;
    let iv = parse_ty("1 day 02:03:04.5678", tm).unwrap();
    assert_eq!(show(iv), "1 day 02:03:04.57");
}

#[test]
fn typmod_year_truncates() {
    let tm = (fld::YEAR << 16) | fld::FULL_PRECISION;
    let iv = parse_ty("1 year 2 months", tm).unwrap();
    assert_eq!(iv, Interval::new(12, 0, 0));
}

#[test]
fn typmod_bare_number_uses_last_field() {
    let tm = (fld::HOUR << 16) | fld::FULL_PRECISION;
    assert_eq!(parse_ty("2", tm).unwrap(), Interval::new(0, 0, 7_200_000_000));
}

#[test]
fn multiplication_and_division() {
    assert_eq!(show(mul(&p("1 day"), 1.5).unwrap()), "1 day 12:00:00");
    assert_eq!(show(div(&p("1 mon"), 3.0).unwrap()), "10 days");
    assert_eq!(show(div(&p("1 year"), 7.0).unwrap()), "1 mon 21 days 10:17:08.5344");
    assert_eq!(div(&p("1 day"), 0.0).unwrap_err().sqlstate, SqlState::DIVISION_BY_ZERO);
    assert_eq!(mul(&Interval::new(i32::MAX - 1, 0, 0), 2.0).unwrap_err().sqlstate, SqlState::DATETIME_VALUE_OUT_OF_RANGE);
}

#[test]
fn justify() {
    assert_eq!(show(justify_interval(&p("1 mon -1 day")).unwrap()), "29 days");
    assert_eq!(show(justify_hours(&p("27 hours")).unwrap()), "1 day 03:00:00");
    assert_eq!(show(justify_days(&p("35 days")).unwrap()), "1 mon 5 days");
}

#[test]
fn addition_and_infinity_rules() {
    assert_eq!(add(&p("1 day"), &p("2 days")).unwrap(), Interval::new(0, 3, 0));
    assert!(add(&Interval::INFINITY, &Interval::NEG_INFINITY).is_err());
    assert_eq!(add(&Interval::INFINITY, &p("1 day")).unwrap(), Interval::INFINITY);
    assert!(add(&Interval::new(i32::MAX, 0, 0), &Interval::new(1, 0, 0)).is_err());
}

#[test]
fn comparison_by_span() {
    assert_eq!(p("1 mon").cmp_span(), p("30 days").cmp_span());
}

#[test]
fn binary_roundtrip_order() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    let iv = Interval::new(3, 2, 1);
    let bytes = send(&ctx, TypeId::INTERVAL, &Datum::Interval(iv)).unwrap();
    assert_eq!(bytes, vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3]);
    assert_eq!(recv(&ctx, TypeId::INTERVAL, &bytes).unwrap(), Datum::Interval(iv));
    assert!(recv(&ctx, TypeId::INTERVAL, &bytes[..8]).is_err());
}

#[test]
fn scalar_functions() {
    let cfg = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &session,
        arg_types: &[],
        result_type: TypeId::INTERVAL,
        collation: 0,
    };
    let a = Datum::Interval(Interval::new(0, 1, 0));
    let b = Datum::Interval(Interval::new(0, 0, 90_000_000_000));
    assert_eq!(f_lt(&[a.clone(), b.clone()], &ctx).unwrap(), Datum::Bool(true));
    assert_eq!(f_cmp(&[a.clone(), b.clone()], &ctx).unwrap(), Datum::Int4(-1));
    assert_eq!(f_time(&[Datum::Interval(Interval::new(0, 0, -3_600_000_000))], &ctx).unwrap(), Datum::Time(82_800_000_000));
    assert_eq!(f_finite(&[Datum::Interval(Interval::INFINITY)], &ctx).unwrap(), Datum::Bool(false));
    assert_eq!(
        f_in_range(&[b.clone(), a.clone(), Datum::Interval(Interval::new(0, 0, 1)), Datum::Bool(false), Datum::Bool(false)], &ctx)
            .unwrap(),
        Datum::Bool(true)
    );
}
