use super::*;
use crate::catalog_data::ImplModule;
use crate::context::{IoConfig, TestSession};
use crate::registry;

#[test]
fn date_interval_infinities_follow_timestamp_rules() {
    let date = Datum::Date(DATE_INFINITY);
    let finite = Datum::Interval(Interval::new(0, 1, 0));
    assert_eq!(
        call(date_pl_interval, &[date.clone(), finite]).expect("add finite interval"),
        Datum::Timestamp(TIMESTAMP_INFINITY),
    );
    let opposite = Datum::Interval(Interval::NEG_INFINITY);
    let err = call(date_pl_interval, &[date.clone(), opposite]).expect_err("opposite infinities");
    assert_eq!(err.sqlstate, SqlState::DATETIME_VALUE_OUT_OF_RANGE);
    let same = Datum::Interval(Interval::INFINITY);
    let err = call(date_mi_interval, &[date, same]).expect_err("subtract matching infinities");
    assert_eq!(err.sqlstate, SqlState::DATETIME_VALUE_OUT_OF_RANGE);
}

fn parse(s: &str) -> Datum {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(env, &cfg);
    input(&ctx, TypeId::DATE, s).expect("date input")
}

fn render(d: &Datum) -> String {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(env, &cfg);
    output(&ctx, TypeId::DATE, d).expect("date output")
}

fn call(f: ScalarFn, args: &[Datum]) -> Result<Datum> {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::DATE,
        collation: 0,
    };
    f(args, &ctx)
}

fn err_parts(r: Result<Datum>) -> (String, String) {
    let e = r.expect_err("expected an error").into_inner();
    (e.sqlstate.code().to_string(), e.message)
}

#[test]
fn leap_day_round_trip() {
    let d = parse("2024-02-29");
    assert_eq!(render(&d), "2024-02-29");
}

#[test]
fn out_of_range_input() {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(env, &cfg);
    let e = input(&ctx, TypeId::DATE, "5874898-01-01").expect_err("out of range");
    assert_eq!(e.sqlstate.code(), "22008");
    assert_eq!(e.message, "date out of range: \"5874898-01-01\"");
}

#[test]
fn infinity_specials() {
    assert_eq!(parse("infinity"), Datum::Date(DATE_INFINITY));
    assert_eq!(parse("-infinity"), Datum::Date(DATE_NEG_INFINITY));
    assert_eq!(render(&Datum::Date(DATE_INFINITY)), "infinity");
    assert_eq!(render(&Datum::Date(DATE_NEG_INFINITY)), "-infinity");
}

#[test]
fn plus_one_day_crosses_leap_day() {
    let r = call(date_pli, &[parse("2024-02-29"), Datum::Int4(1)]).expect("date + 1");
    assert_eq!(r, parse("2024-03-01"));
}

#[test]
fn subtract_dates_gives_days() {
    let r = call(date_mi, &[parse("2024-03-01"), parse("2024-02-01")]).expect("date - date");
    assert_eq!(r, Datum::Int4(29));
}

#[test]
fn subtract_infinite_dates_fails() {
    let (code, msg) = err_parts(call(date_mi, &[Datum::Date(DATE_INFINITY), parse("2024-02-01")]));
    assert_eq!(code, "22008");
    assert_eq!(msg, "cannot subtract infinite dates");
}

#[test]
fn infinity_plus_days_stays_infinity() {
    let r = call(date_pli, &[Datum::Date(DATE_INFINITY), Datum::Int4(1)]).expect("infinity + 1");
    assert_eq!(r, Datum::Date(DATE_INFINITY));
}

#[test]
fn make_date_rejects_feb_30() {
    let (code, msg) = err_parts(call(
        make_date,
        &[Datum::Int4(2024), Datum::Int4(2), Datum::Int4(30)],
    ));
    assert_eq!(code, "22008");
    assert_eq!(msg, "date field value out of range: 2024-02-30");
}

#[test]
fn make_date_rejects_year_zero() {
    let (code, msg) = err_parts(call(
        make_date,
        &[Datum::Int4(0), Datum::Int4(1), Datum::Int4(1)],
    ));
    assert_eq!(code, "22008");
    assert_eq!(msg, "date field value out of range: 0-01-01");
}

#[test]
fn make_date_bc_year_is_astronomical() {
    // 44 BC March 15 is astronomical year -43.
    let r = call(make_date, &[Datum::Int4(-44), Datum::Int4(3), Datum::Int4(15)]).expect("44 BC");
    assert_eq!(render(&r), "0044-03-15 BC");
}

#[test]
fn send_epoch_offset_one_day() {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(env, &cfg);
    let bytes = send(&ctx, TypeId::DATE, &parse("2000-01-02")).expect("send");
    assert_eq!(bytes, vec![0, 0, 0, 1]);
}

#[test]
fn recv_rejects_wrong_length() {
    let env = registry::builtin_env();
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(env, &cfg);
    let e = recv(&ctx, TypeId::DATE, &[0, 0, 1]).expect_err("short buffer");
    assert_eq!(e.sqlstate.code(), "08P01");
}

#[test]
fn infinite_date_equals_infinite_timestamp() {
    let r = call(
        date_eq_timestamp,
        &[Datum::Date(DATE_INFINITY), Datum::Timestamp(TIMESTAMP_INFINITY)],
    )
    .expect("compare");
    assert_eq!(r, Datum::Bool(true));
}

#[test]
fn every_date_module_proc_is_dispatched() {
    for p in crate::catalog_data::PROCS.iter() {
        if matches!(p.module, ImplModule::Date) {
            assert!(lookup(p).is_some(), "no implementation for {}", p.name);
        }
    }
}
