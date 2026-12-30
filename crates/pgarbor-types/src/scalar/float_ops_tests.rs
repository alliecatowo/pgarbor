use super::*;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::registry::builtin_env;

/// Call builtin proc `oid` through the public dispatcher, as the executor does.
fn run(oid: u32, args: &[Datum]) -> Result<Datum> {
    let env = builtin_env();
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::FLOAT8,
        collation: 0,
    };
    crate::func::call(oid, args, &ctx)
}

fn expect_err(r: Result<Datum>, code: &str, msg: &str) {
    match r {
        Err(e) => {
            assert_eq!(e.sqlstate.code(), code, "sqlstate for {msg}");
            assert_eq!(e.message, msg);
        }
        Ok(v) => panic!("expected error {code} {msg}, got {v:?}"),
    }
}

fn f8(r: Result<Datum>) -> f64 {
    match r {
        Ok(Datum::Float8(v)) => v,
        other => panic!("expected float8, got {other:?}"),
    }
}

#[test]
fn overflow_and_underflow() {
    expect_err(run(216, &[Datum::Float8(1e308), Datum::Float8(10.0)]), "22003", "value out of range: overflow");
    expect_err(
        run(216, &[Datum::Float8(1e-300), Datum::Float8(1e-300)]),
        "22003",
        "value out of range: underflow",
    );
    // Subnormal results are allowed.
    assert!(f8(run(216, &[Datum::Float8(1e-308), Datum::Float8(1e-10)])) > 0.0);
}

#[test]
fn division_rules() {
    expect_err(run(217, &[Datum::Float8(0.0), Datum::Float8(0.0)]), "22012", "division by zero");
    assert!(f8(run(217, &[Datum::Float8(f64::NAN), Datum::Float8(0.0)])).is_nan());
}

#[test]
fn float_to_int_rounds_half_even() {
    let int4 = |v: f64| match run(317, &[Datum::Float8(v)]) {
        Ok(Datum::Int4(i)) => i,
        other => panic!("expected int4, got {other:?}"),
    };
    assert_eq!(int4(2.5), 2);
    assert_eq!(int4(-2.5), -2);
    assert_eq!(int4(1.5), 2);
    expect_err(run(317, &[Datum::Float8(f64::NAN)]), "22003", "integer out of range");
}

#[test]
fn sqrt_and_power_errors() {
    expect_err(
        run(230, &[Datum::Float8(-1.0)]),
        "2201F",
        "cannot take square root of a negative number",
    );
    expect_err(
        run(232, &[Datum::Float8(0.0), Datum::Float8(-1.0)]),
        "2201F",
        "zero raised to a negative power is undefined",
    );
}

#[test]
fn comparison_nan_rules() {
    // float8gt(NaN, inf) = true
    match run(297, &[Datum::Float8(f64::NAN), Datum::Float8(f64::INFINITY)]) {
        Ok(Datum::Bool(b)) => assert!(b),
        other => panic!("expected bool, got {other:?}"),
    }
}

#[test]
fn round_keeps_negative_zero() {
    let r = f8(run(228, &[Datum::Float8(-0.5)]));
    assert_eq!(r, 0.0);
    assert!(r.is_sign_negative());
}

#[test]
fn degree_trig_exact_points() {
    // dsind(30) and dcosd(60) are exactly 0.5 through the shared scaling constants.
    assert_eq!(f8(run(2735, &[Datum::Float8(30.0)])), 0.5);
    assert_eq!(f8(run(2736, &[Datum::Float8(60.0)])), 0.5);
    assert_eq!(f8(run(2735, &[Datum::Float8(180.0)])), 0.0);
}

#[test]
fn degree_trig_recorded_case() {
    for (x, expected) in [
        (0.0, 0.0), (30.0, 0.5), (90.0, 1.0), (150.0, 0.5),
        (180.0, 0.0), (210.0, -0.5), (270.0, -1.0),
        (330.0, -0.5), (360.0, 0.0),
    ] {
        assert_eq!(f8(run(2735, &[Datum::Float8(x)])), expected);
    }
    for (x, expected) in [
        (0.0, 1.0), (60.0, 0.5), (90.0, 0.0), (120.0, -0.5),
        (180.0, -1.0), (240.0, -0.5), (270.0, 0.0),
        (300.0, 0.5), (360.0, 1.0),
    ] {
        assert_eq!(f8(run(2736, &[Datum::Float8(x)])), expected);
    }
    for (x, asin, acos) in [
        (-1.0, -90.0, 180.0), (-0.5, -30.0, 120.0),
        (0.0, 0.0, 90.0), (0.5, 30.0, 60.0), (1.0, 90.0, 0.0),
    ] {
        assert_eq!(f8(run(2731, &[Datum::Float8(x)])), asin);
        assert_eq!(f8(run(2732, &[Datum::Float8(x)])), acos);
    }
}

#[test]
fn atand_uses_postgres_scaling_order() {
    // Recorded PG18 values, including the two rows rejected by the host.
    for (x, expected) in [
        (-1.0, -45.0),
        (-0.5, -26.565051177077986),
        (0.0, 0.0),
        (0.5, 26.565051177077986),
        (1.0, 45.0),
        (f64::NEG_INFINITY, -90.0),
        (f64::INFINITY, 90.0),
    ] {
        assert_eq!(f8(run(2733, &[Datum::Float8(x)])), expected, "atand({x})");
    }
    // Check both sides of the rounding boundaries independently of host atan.
    for (x, expected) in [
        (f64::from_bits(0.5f64.to_bits() - 1), 26.565051177077986),
        (f64::from_bits(0.5f64.to_bits() + 1), 26.565051177077997),
        (f64::from_bits(1.0f64.to_bits() - 1), 45.0),
        (f64::from_bits(1.0f64.to_bits() + 1), 45.00000000000001),
        (2.0, 63.43494882292201),
    ] {
        for sign in [-1.0, 1.0] {
            assert_eq!(f8(run(2733, &[Datum::Float8(sign * x)])), sign * expected);
        }
    }
    assert!(f8(run(2733, &[Datum::Float8(f64::NAN)])).is_nan());
    assert_eq!(f8(run(2733, &[Datum::Float8(-0.0)])).to_bits(), (-0.0f64).to_bits());
}

#[test]
fn setseed_range_message() {
    expect_err(
        run(1599, &[Datum::Float8(2.0)]),
        "22023",
        "setseed parameter 2 is out of allowed range [-1,1]",
    );
}

#[test]
fn setseed_returns_empty_void_not_null() {
    // void is never SQL NULL: a non-NULL empty text renders as '' like PostgreSQL's void output.
    assert_eq!(run(1599, &[Datum::Float8(0.5)]).unwrap(), Datum::Text(String::new()));
}

#[test]
fn printf_g_format() {
    assert_eq!(fmt_g(2.0), "2");
    assert_eq!(fmt_g(1e-5), "1e-05");
    assert_eq!(fmt_g(123456789.0), "1.23457e+08");
    assert_eq!(fmt_g(-2.5), "-2.5");
}

#[test]
fn hash_zero_and_negative_zero_agree() {
    let h = |v: f64| match run(452, &[Datum::Float8(v)]) {
        Ok(Datum::Int4(i)) => i,
        other => panic!("expected int4, got {other:?}"),
    };
    assert_eq!(h(0.0), 0);
    assert_eq!(h(-0.0), 0);
}

#[test]
fn in_range_nan_and_offset_rules() {
    assert!(c_in_range(f64::NAN, f64::NAN, 1.0, false, false).unwrap());
    assert!(!c_in_range(f64::NAN, 1.0, 1.0, false, true).unwrap());
    assert!(c_in_range(5.0, 10.0, 5.0, true, false).unwrap());
    assert!(!c_in_range(4.0, 10.0, 5.0, true, false).unwrap());
    assert!(c_in_range(1.0, 1.0, -1.0, false, false).is_err());
}

#[test]
fn width_bucket_basics() {
    assert_eq!(c_width_bucket(5.0, 0.0, 10.0, 10).unwrap(), 6);
    assert_eq!(c_width_bucket(-1.0, 0.0, 10.0, 10).unwrap(), 0);
    assert_eq!(c_width_bucket(10.0, 0.0, 10.0, 10).unwrap(), 11);
    assert!(c_width_bucket(1.0, 2.0, 2.0, 3).is_err());
    assert!(c_width_bucket(1.0, 0.0, 10.0, 0).is_err());
}

#[test]
fn lookup_covers_every_module_proc() {
    // Every catalog row owned by this module must resolve to a scalar implementation.
    let mut owned = 0usize;
    for p in crate::catalog_data::PROCS.iter().filter(|p| p.module == crate::catalog_data::ImplModule::FloatOps) {
        owned += 1;
        assert!(lookup(p).is_some(), "no implementation for {} ({})", p.name, p.prosrc);
    }
    assert_eq!(owned, 131);
}
