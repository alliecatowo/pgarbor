use super::*;
use crate::datetime::interval;
use crate::datum::TypeId;
use crate::func::ScalarFn;
use crate::numeric::Numeric;
use bigdecimal::BigDecimal;
use num_bigint::BigInt;
use crate::context::{IoConfig, IoCtx, TestSession};
use crate::datetime::{date, time, timestamp};
use crate::registry;

fn call(f: ScalarFn, args: &[Datum]) -> Result<Datum> {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx { env, io: &cfg, session: &sess, arg_types: &[], result_type: TypeId::TEXT, collation: 0 };
    f(args, &ctx)
}

fn io<T>(f: impl FnOnce(&IoCtx) -> T) -> T {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(env, &cfg);
    f(&ctx)
}

fn txt(s: &str) -> Datum {
    Datum::Text(s.to_string())
}
fn ts(s: &str) -> Datum {
    io(|c| timestamp::input(c, TypeId::TIMESTAMP, s)).expect("timestamp")
}
fn tstz(s: &str) -> Datum {
    io(|c| timestamp::input(c, TypeId::TIMESTAMPTZ, s)).expect("timestamptz")
}
fn dt(s: &str) -> Datum {
    io(|c| date::input(c, TypeId::DATE, s)).expect("date")
}
fn tm(s: &str) -> Datum {
    io(|c| time::input(c, TypeId::TIME, s)).expect("time")
}
fn show_ts(d: &Datum) -> String {
    io(|c| timestamp::output(c, TypeId::TIMESTAMP, d)).expect("output")
}
fn show_tstz(d: &Datum) -> String {
    io(|c| timestamp::output(c, TypeId::TIMESTAMPTZ, d)).expect("output")
}
fn show_iv(d: &Datum) -> String {
    io(|c| interval::output(c, TypeId::INTERVAL, d)).expect("output")
}
fn iv(months: i32, days: i32, micros: i64) -> Datum {
    Datum::Interval(Interval::new(months, days, micros))
}
fn num(d: &Datum) -> (Numeric, i64) {
    match d {
        Datum::Numeric(n) => (n.clone(), n.dscale()),
        other => panic!("expected numeric, got {other:?}"),
    }
}
fn err(r: Result<Datum>) -> (String, String) {
    let e = r.expect_err("expected error").into_inner();
    (e.sqlstate.code().to_string(), e.message)
}

#[test]
fn extract_epoch_timestamptz() {
    let r = call(extract_timestamptz, &[txt("epoch"), tstz("2024-01-01 00:00:00+00")]).expect("ok");
    let (n, scale) = num(&r);
    assert_eq!(n, Numeric::from_i64(1704067200));
    assert_eq!(scale, 6);
}

#[test]
fn extract_second_time_scale() {
    let r = call(extract_time, &[txt("second"), tm("1:2:3.5")]).expect("ok");
    let (n, scale) = num(&r);
    assert_eq!(scale, 6);
    assert_eq!(n, Numeric::Finite(BigDecimal::new(BigInt::from(35), 1)));
}

#[test]
fn extract_date_fields() {
    let r = call(extract_date, &[txt("year"), dt("2024-02-29")]).expect("ok");
    assert_eq!(num(&r), (Numeric::from_i64(2024), 0));
    let r = call(extract_date, &[txt("julian"), dt("2024-01-01")]).expect("ok");
    assert_eq!(num(&r), (Numeric::from_i64(2460311), 0));
    let r = call(extract_date, &[txt("DOW"), dt("2024-02-29")]).expect("ok");
    assert_eq!(num(&r), (Numeric::from_i64(4), 0));
}

#[test]
fn extract_unknown_unit() {
    let (code, msg) = err(call(extract_date, &[txt("foo"), dt("2024-02-29")]));
    assert_eq!(code, "22023");
    assert_eq!(msg, "unit \"foo\" not recognized for type date");
    let (code, msg) = err(call(extract_date, &[txt("hour"), dt("2024-02-29")]));
    assert_eq!(code, "0A000");
    assert_eq!(msg, "unit \"hour\" not supported for type date");
}

#[test]
fn date_part_dow() {
    let r = call(date_part_date, &[txt("dow"), dt("2024-02-29")]).expect("ok");
    assert_eq!(r, Datum::Float8(4.0));
}

#[test]
fn trunc_month() {
    let r = call(timestamp_trunc, &[txt("month"), ts("2024-02-29 13:01")]).expect("ok");
    assert_eq!(show_ts(&r), "2024-02-01 00:00:00");
    let r = call(timestamp_trunc, &[txt("week"), ts("2024-02-29 13:01")]).expect("ok");
    assert_eq!(show_ts(&r), "2024-02-26 00:00:00");
    let r = call(timestamp_trunc, &[txt("century"), ts("2024-02-29 13:01")]).expect("ok");
    assert_eq!(show_ts(&r), "2001-01-01 00:00:00");
}

#[test]
fn age_basic() {
    let r = call(timestamp_age, &[ts("2024-02-29"), ts("2023-03-31")]).expect("ok");
    assert_eq!(show_iv(&r), "10 mons 29 days");
    let r = call(timestamp_age, &[ts("2023-03-31"), ts("2024-02-29")]).expect("ok");
    assert_eq!(show_iv(&r), "-10 mons -29 days");
}

#[test]
fn bin_basic() {
    let r = call(
        timestamp_bin,
        &[iv(0, 0, 15 * 60 * 1_000_000), ts("2024-02-29 13:07"), ts("2000-01-01")],
    )
    .expect("ok");
    assert_eq!(show_ts(&r), "2024-02-29 13:00:00");
    let (code, msg) = err(call(timestamp_bin, &[iv(1, 0, 0), ts("2024-02-29 13:07"), ts("2000-01-01")]));
    assert_eq!(code, "0A000");
    assert_eq!(msg, "timestamps cannot be binned into intervals containing months or years");
}

#[test]
fn at_time_zone() {
    let r = call(timestamptz_zone, &[txt("+05"), tstz("2024-02-29 12:00+00")]).expect("ok");
    assert_eq!(show_ts(&r), "2024-02-29 07:00:00");
    let r = call(timestamptz_zone, &[txt("PST"), tstz("2024-02-29 12:00+00")]).expect("ok");
    assert_eq!(show_ts(&r), "2024-02-29 04:00:00");
    let r = call(timestamp_zone, &[txt("UTC"), ts("2024-02-29 12:00")]).expect("ok");
    assert_eq!(show_tstz(&r), "2024-02-29 12:00:00+00");
    let (code, msg) = err(call(timestamptz_zone, &[txt("Mars/Base"), tstz("2024-02-29 12:00+00")]));
    assert_eq!(code, "22023");
    assert_eq!(msg, "time zone \"Mars/Base\" not recognized");
}

#[test]
fn explicit_zone_interval_arithmetic() {
    let added = call(
        timestamptz_pl_interval_at_zone,
        &[tstz("2024-01-31 23:00+00"), iv(1, 1, USECS_PER_SEC), txt("-02")],
    )
    .expect("calendar addition");
    // The starting wall clock is February 1 in the specified zone.
    assert_eq!(show_tstz(&added), "2024-03-01 23:00:01+00");
    let subtracted = call(
        timestamptz_mi_interval_at_zone,
        &[added, iv(1, 1, USECS_PER_SEC), txt("-02")],
    )
    .expect("calendar subtraction");
    assert_eq!(show_tstz(&subtracted), "2024-01-31 23:00:00+00");

    let ts = tstz("2024-01-31 23:00+00");
    let args = [ts.clone(), iv(0, 1, 0), txt("Mars/Base")];
    assert_eq!(err(call(timestamptz_pl_interval_at_zone, &args)).0, "22023");
    // One calendar day across the spring transition in Warsaw is 23 hours.
    let args = [tstz("2024-03-30 12:00+00"), iv(0, 1, 0), txt("Europe/Warsaw")];
    let shifted = call(timestamptz_pl_interval_at_zone, &args).expect("named zone");
    assert_eq!(show_tstz(&shifted), "2024-03-31 11:00:00+00");
}

#[test]
fn explicit_zone_interval_checks_utc_range() {
    let zone = txt("-01");
    for span in [iv(0, 1, 0), iv(0, 0, USECS_PER_DAY)] {
        let start = Datum::TimestampTz(END_TIMESTAMP - USECS_PER_DAY - 1);
        let result =
            call(timestamptz_pl_interval_at_zone, &[start, span, zone.clone()]).expect("last UTC microsecond");
        assert_eq!(result, Datum::TimestampTz(END_TIMESTAMP - 1));
    }
    let args = [Datum::TimestampTz(END_TIMESTAMP - 1), iv(0, 0, 1), zone];
    assert_eq!(err(call(timestamptz_pl_interval_at_zone, &args)).0, "22008");
}

#[test]
fn to_timestamp_ranges() {
    let r = call(float8_timestamptz, &[Datum::Float8(0.0)]).expect("ok");
    assert_eq!(show_tstz(&r), "1970-01-01 00:00:00+00");
    let (code, msg) = err(call(float8_timestamptz, &[Datum::Float8(-1e20)]));
    assert_eq!(code, "22008");
    assert_eq!(msg, "timestamp out of range: \"-1e+20\"");
    let (_, msg) = err(call(float8_timestamptz, &[Datum::Float8(f64::NAN)]));
    assert_eq!(msg, "timestamp cannot be NaN");
}

#[test]
fn make_things() {
    let r = call(
        make_timestamp,
        &[Datum::Int4(2024), Datum::Int4(2), Datum::Int4(29), Datum::Int4(13), Datum::Int4(1), Datum::Float8(2.5)],
    )
    .expect("ok");
    assert_eq!(show_ts(&r), "2024-02-29 13:01:02.5");
    let r = call(
        make_interval,
        &[
            Datum::Int4(1),
            Datum::Int4(2),
            Datum::Int4(1),
            Datum::Int4(3),
            Datum::Int4(4),
            Datum::Int4(5),
            Datum::Float8(6.5),
        ],
    )
    .expect("ok");
    assert_eq!(show_iv(&r), "1 year 2 mons 10 days 04:05:06.5");
    let (code, msg) = err(call(
        make_timestamp,
        &[Datum::Int4(2024), Datum::Int4(2), Datum::Int4(30), Datum::Int4(0), Datum::Int4(0), Datum::Float8(0.0)],
    ));
    assert_eq!(code, "22008");
    assert_eq!(msg, "date field value out of range: 2024-02-30");
}

#[test]
fn overlaps_nulls() {
    let a = ts("2024-01-01");
    let b = ts("2024-01-10");
    let c = ts("2024-01-05");
    let d = ts("2024-01-20");
    let r = call(overlaps_timestamp, &[a.clone(), b.clone(), c.clone(), d.clone()]).expect("ok");
    assert_eq!(r, Datum::Bool(true));
    let r = call(overlaps_timestamp, &[a.clone(), c.clone(), b.clone(), d.clone()]).expect("ok");
    assert_eq!(r, Datum::Bool(false));
    let r = call(overlaps_timestamp, &[a, Datum::Null, b, d]).expect("ok");
    assert_eq!(r, Datum::Null);
}

#[test]
fn g_format() {
    assert_eq!(fmt_g(-1e20), "-1e+20");
    // PostgreSQL's own printf spells the special values like this.
    assert_eq!((fmt_g(f64::NAN), fmt_g(f64::NEG_INFINITY)), ("NaN".to_string(), "-Infinity".to_string()));
    assert_eq!(fmt_g(61.0), "61");
    assert_eq!(fmt_g(0.5), "0.5");
    assert_eq!(fmt_g(1234567.0), "1.23457e+06");
    assert_eq!(fmt_g(0.0001), "0.0001");
}
