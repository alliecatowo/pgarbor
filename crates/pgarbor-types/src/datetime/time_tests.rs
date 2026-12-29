use super::*;
use crate::context::{IoConfig, TestSession};
use crate::registry::builtin_env;

fn io_ctx(cfg: &IoConfig) -> IoCtx<'_> {
    IoCtx::new(builtin_env(), cfg)
}

fn fn_ctx<'a>(cfg: &'a IoConfig, session: &'a TestSession) -> FuncCtx<'a> {
    FuncCtx {
        env: builtin_env(),
        io: cfg,
        session,
        arg_types: &[],
        result_type: TypeId::INTERVAL,
        collation: 0,
    }
}

#[test]
fn precision_rounds_half_away_from_zero() {
    assert_eq!(adjust_time_precision(43_200_123_456, 2).unwrap(), 43_200_120_000);
    assert_eq!(adjust_time_precision(125_000, 2).unwrap(), 130_000);
    assert_eq!(adjust_time_precision(-125_000, 2).unwrap(), -130_000);
    assert_eq!(adjust_time_precision(123, -1).unwrap(), 123);
    assert_eq!(adjust_time_precision(123, 6).unwrap(), 123);
}

#[test]
fn time_input_accepts_24h_and_applies_typmod() {
    let cfg = IoConfig::default();
    let ctx = io_ctx(&cfg);
    assert_eq!(input(&ctx, TypeId::new(oids::TIME, 2), "12:00:00.123456").unwrap(), Datum::Time(43_200_120_000));
    assert_eq!(input(&ctx, TypeId::TIME, "24:00:00").unwrap(), Datum::Time(USECS_PER_DAY));
}

#[test]
fn time_input_out_of_range_is_22008() {
    let cfg = IoConfig::default();
    let ctx = io_ctx(&cfg);
    let err = input(&ctx, TypeId::TIME, "25:00").unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATETIME_FIELD_OVERFLOW);
    assert_eq!(err.message, "date/time field value out of range: \"25:00\"");
}

#[test]
fn time_invalid_literal_uses_input_name_time() {
    let cfg = IoConfig::default();
    let ctx = io_ctx(&cfg);
    for literal in ["bad", ""] {
        let err = input(&ctx, TypeId::TIME, literal).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_DATETIME_FORMAT);
        assert_eq!(err.message, format!("invalid input syntax for type time: \"{literal}\""));
    }
}

#[test]
fn time_output_fraction() {
    let cfg = IoConfig::default();
    let ctx = io_ctx(&cfg);
    // 13:01:02.5
    assert_eq!(output(&ctx, TypeId::TIME, &Datum::Time(46_862_500_000)).unwrap(), "13:01:02.5");
}

#[test]
fn timetz_date_picks_the_offset() {
    let config = crate::context::IoConfig {
        time_zone: tz::parse_timezone_setting("Europe/London").unwrap(),
        ..Default::default()
    };
    let ctx = IoCtx::new(crate::registry::builtin_env(), &config);
    let read = |s: &str| input(&ctx, TypeId::new(oids::TIMETZ, -1), s).unwrap();
    // PostgreSQL 18.6: '2024-07-01 12:00'::timetz is 12:00:00+01, in January +00.
    assert_eq!(read("2024-07-01 12:00"), Datum::TimeTz(43_200_000_000, -3600));
    assert_eq!(read("2024-01-01 12:00"), Datum::TimeTz(43_200_000_000, 0));
}

#[test]
fn timetz_roundtrip_keeps_zone() {
    let cfg = IoConfig::default();
    let ctx = io_ctx(&cfg);
    let d = input(&ctx, TypeId::TIMETZ, "12:34:56.789+05:30").unwrap();
    assert_eq!(d, Datum::TimeTz(45_296_789_000, -19_800));
    assert_eq!(output(&ctx, TypeId::TIMETZ, &d).unwrap(), "12:34:56.789+05:30");
}

#[test]
fn timetz_binary_roundtrip_and_zone_check() {
    let cfg = IoConfig::default();
    let ctx = io_ctx(&cfg);
    let d = Datum::TimeTz(45_296_789_000, -19_800);
    let bytes = send(&ctx, TypeId::TIMETZ, &d).unwrap();
    assert_eq!(bytes.len(), 12);
    assert_eq!(recv(&ctx, TypeId::TIMETZ, &bytes).unwrap(), d);

    let mut bad = Vec::new();
    bad.extend_from_slice(&0i64.to_be_bytes());
    bad.extend_from_slice(&(16 * 3600i32).to_be_bytes());
    let err = recv(&ctx, TypeId::TIMETZ, &bad).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE);
}

#[test]
fn time_mi_time_and_pl_interval_wrap() {
    let cfg = IoConfig::default();
    let session = TestSession::default();
    let ctx = fn_ctx(&cfg, &session);
    let noon = Datum::Time(43_200_000_000);
    let half_past_eleven = Datum::Time(41_400_000_000);
    assert_eq!(
        time_mi_time(&[noon.clone(), half_past_eleven], &ctx).unwrap(),
        Datum::Interval(Interval::new(0, 0, 1_800_000_000))
    );
    let eleven_pm = Datum::Time(82_800_000_000);
    let two_hours = Datum::Interval(Interval::new(0, 0, 7_200_000_000));
    assert_eq!(time_pl_interval(&[eleven_pm, two_hours], &ctx).unwrap(), Datum::Time(3_600_000_000));
}

#[test]
fn make_time_overflow_message() {
    let cfg = IoConfig::default();
    let session = TestSession::default();
    let ctx = fn_ctx(&cfg, &session);
    let err = make_time(&[Datum::Int4(25), Datum::Int4(0), Datum::Float8(0.0)], &ctx).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATETIME_FIELD_OVERFLOW);
    assert_eq!(err.message, "time field value out of range: 25:00:00");
    assert_eq!(
        make_time(&[Datum::Int4(13), Datum::Int4(1), Datum::Float8(2.5)], &ctx).unwrap(),
        Datum::Time(46_862_500_000)
    );
}

#[test]
fn timetz_compare_uses_utc_then_zone() {
    // 12:00 at +05:30 (zone -19800 seconds west) is 06:30 UTC; 06:30 at UTC is the same instant.
    // Equal UTC instants tie-break on zone (seconds west): -19800 < 0, so the +05:30 value sorts first.
    assert_eq!(timetz_cmp_internal(43_200_000_000, -19_800, 23_400_000_000, 0), -1);
    assert_eq!(timetz_cmp_internal(23_400_000_000, 0, 43_200_000_000, -19_800), 1);
}
