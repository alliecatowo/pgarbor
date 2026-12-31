use super::*;
use crate::catalog_data::ImplModule;
use crate::context::{IoConfig, TestSession};
use crate::datum::Interval;

fn with_ctx<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let env = crate::registry::builtin_env();
    let io = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &io,
        session: &session,
        arg_types: &[],
        result_type: TypeId::UNKNOWN,
        collation: 0,
    };
    f(&ctx)
}

#[test]
fn numeric_typmod_roundtrip() {
    assert_eq!(numeric_typmod_parts(numeric_typmod(10, 2)), Some((10, 2)));
    assert_eq!(numeric_typmod_parts(numeric_typmod(5, -3)), Some((5, -3)));
    assert_eq!(numeric_typmod(10, 2), (10 << 16 | 2) + 4);
    assert_eq!(numeric_typmod_parts(-1), None);
    assert_eq!(char_typmod_length(14), Some(10));
}

#[test]
fn char_typmod_errors_and_encoding() {
    let e = typmod_in(oids::VARCHAR, &[0]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "length for type varchar must be at least 1");
    let e = typmod_in(oids::BPCHAR, &[10_485_761]).unwrap_err();
    assert_eq!(e.message, "length for type char cannot exceed 10485760");
    assert_eq!(typmod_in(oids::VARCHAR, &[3]).unwrap().0, 7);
    assert_eq!(typmod_in(oids::VARCHAR, &[1, 2]).unwrap_err().message, "invalid type modifier");
}

#[test]
fn numeric_typmod_errors() {
    let e = typmod_in(oids::NUMERIC, &[1001]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "NUMERIC precision 1001 must be between 1 and 1000");
    let e = typmod_in(oids::NUMERIC, &[10, 1001]).unwrap_err();
    assert_eq!(e.message, "NUMERIC scale 1001 must be between -1000 and 1000");
    let e = typmod_in(oids::NUMERIC, &[1, 2, 3]).unwrap_err();
    assert_eq!(e.message, "invalid NUMERIC type modifier");
    // numeric(5,6) is valid in PG18
    assert_eq!(typmod_in(oids::NUMERIC, &[5, 6]).unwrap().0, numeric_typmod(5, 6));
    assert_eq!(typmod_in(oids::NUMERIC, &[10]).unwrap().0, numeric_typmod(10, 0));
    assert_eq!(typmod_out(oids::NUMERIC, numeric_typmod(10, 2)).unwrap(), "(10,2)");
    assert_eq!(typmod_out(oids::NUMERIC, -1).unwrap(), "");
}

#[test]
fn timestamp_precision_warnings_and_errors() {
    let (t, w) = typmod_in(oids::TIMESTAMPTZ, &[7]).unwrap();
    assert_eq!(t, 6);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].message, "TIMESTAMP(7) WITH TIME ZONE precision reduced to maximum allowed, 6");
    assert_eq!(w[0].severity, Severity::Warning);
    assert_eq!(w[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE);

    let (t, w) = typmod_in(oids::TIMESTAMP, &[7]).unwrap();
    assert_eq!(t, 6);
    assert_eq!(w[0].message, "TIMESTAMP(7) precision reduced to maximum allowed, 6");

    let (t, w) = typmod_in(oids::TIME, &[7]).unwrap();
    assert_eq!(t, 6);
    assert_eq!(w[0].message, "TIME(7) precision reduced to maximum allowed, 6");

    let e = typmod_in(oids::TIMESTAMP, &[-1]).unwrap_err();
    assert_eq!(e.message, "TIMESTAMP(-1) precision must not be negative");
    let e = typmod_in(oids::TIMETZ, &[-1]).unwrap_err();
    assert_eq!(e.message, "TIME(-1) WITH TIME ZONE precision must not be negative");

    assert_eq!(typmod_in(oids::TIMESTAMPTZ, &[3]).unwrap(), (3, vec![]));
    assert_eq!(typmod_out(oids::TIMESTAMPTZ, 3).unwrap(), "(3) with time zone");
    assert_eq!(typmod_out(oids::TIMESTAMPTZ, -1).unwrap(), " with time zone");
    assert_eq!(typmod_out(oids::TIME, 3).unwrap(), "(3) without time zone");
}

#[test]
fn no_typmodin_is_42601() {
    let e = typmod_in(oids::TEXT, &[1]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "type modifier is not allowed for type \"text\"");
}

#[test]
fn interval_typmod_in_and_out() {
    let (t, w) = typmod_in(oids::INTERVAL, &[iv::YEAR | iv::MONTH]).unwrap();
    assert!(w.is_empty());
    assert_eq!(t, interval_typmod_encode(iv::YEAR | iv::MONTH, iv::FULL_PRECISION));
    assert_eq!(typmod_out(oids::INTERVAL, t).unwrap(), " year to month");

    let (t, _) = typmod_in(oids::INTERVAL, &[iv::DAY | iv::HOUR | iv::MINUTE | iv::SECOND, 3]).unwrap();
    assert_eq!(typmod_out(oids::INTERVAL, t).unwrap(), " day to second(3)");

    assert_eq!(typmod_in(oids::INTERVAL, &[iv::FULL_RANGE]).unwrap().0, -1);
    assert_eq!(typmod_out(oids::INTERVAL, -1).unwrap(), "");

    let e = typmod_in(oids::INTERVAL, &[0]).unwrap_err();
    assert_eq!(e.message, "invalid INTERVAL type modifier");
    let e = typmod_in(oids::INTERVAL, &[iv::YEAR, -1]).unwrap_err();
    assert_eq!(e.message, "INTERVAL(-1) precision must not be negative");

    let (t, w) = typmod_in(oids::INTERVAL, &[iv::SECOND, 9]).unwrap();
    assert_eq!(t, interval_typmod_encode(iv::SECOND, 6));
    assert_eq!(w[0].message, "INTERVAL(9) precision reduced to maximum allowed, 6");
}

#[test]
fn every_typmod_proc_has_an_implementation() {
    let mut n = 0;
    for p in catalog_data::PROCS.iter().filter(|p| p.module == ImplModule::Typmod) {
        n += 1;
        assert!(lookup(p).is_some(), "no implementation for {}", p.name);
    }
    assert_eq!(n, 8);
}

#[test]
fn varchar_length_coercion() {
    with_ctx(|ctx| {
        let ty = TypeId::new(oids::VARCHAR, 7);
        assert_eq!(enforce_typmod(ctx, ty, Datum::text("abcd"), true).unwrap(), Datum::text("abc"));
        // trailing spaces beyond the limit are dropped silently on assignment
        assert_eq!(enforce_typmod(ctx, ty, Datum::text("abc   "), false).unwrap(), Datum::text("abc"));
        let e = enforce_typmod(ctx, ty, Datum::text("abcd"), false).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::STRING_DATA_RIGHT_TRUNCATION);
        assert_eq!(e.message, "value too long for type character varying(3)");
        assert_eq!(enforce_typmod(ctx, ty, Datum::Null, false).unwrap(), Datum::Null);
    });
}

#[test]
fn numeric_coercion_rounds_to_scale() {
    with_ctx(|ctx| {
        let ty = TypeId::new(oids::NUMERIC, numeric_typmod(5, 2));
        let v = crate::io::input(&ctx.io_ctx(), TypeId::NUMERIC, "123.456").unwrap();
        let out = enforce_typmod(ctx, ty, v, false).unwrap();
        assert_eq!(crate::io::output(&ctx.io_ctx(), ty, &out).unwrap(), "123.46");
    });
}

#[test]
fn time_precision_coercion() {
    with_ctx(|ctx| {
        let ty = TypeId::new(oids::TIME, 0);
        assert_eq!(enforce_typmod(ctx, ty, Datum::Time(1_000_001), false).unwrap(), Datum::Time(1_000_000));
    });
}

#[test]
fn interval_typmod_coercion() {
    with_ctx(|ctx| {
        let ty = TypeId::new(oids::INTERVAL, interval_typmod_encode(iv::YEAR, iv::FULL_PRECISION));
        let v = Datum::Interval(Interval::new(14, 3, 3_723_456_789));
        assert_eq!(enforce_typmod(ctx, ty, v, false).unwrap(), Datum::Interval(Interval::new(12, 0, 0)));
    });
}
