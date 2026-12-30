use super::*;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::registry::builtin_env;

fn with_ctx<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let env = builtin_env();
    let io = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &io,
        session: &session,
        arg_types: &[],
        result_type: TypeId::NUMERIC,
        collation: 0,
    };
    f(&ctx)
}

fn num(s: &str) -> Numeric {
    Numeric::from_decimal(BigDecimal::from_str(s).expect("valid decimal literal"))
}

fn text_of(d: &Datum) -> String {
    match d {
        Datum::Numeric(n) => format_numeric(n).expect("format"),
        other => panic!("expected numeric datum, got {other:?}"),
    }
}

fn sqlstate_of(r: Result<Datum>) -> String {
    match r {
        Err(e) => e.sqlstate.code().to_string(),
        Ok(v) => panic!("expected an error, got {v:?}"),
    }
}

#[test]
fn to_integers_round_half_away_from_zero() {
    assert_eq!(to_i32(&num("2.5")).expect("ok"), 3);
    assert_eq!(to_i32(&num("-2.5")).expect("ok"), -3);
    assert_eq!(to_i64(&num("1.4999")).expect("ok"), 1);
    assert_eq!(to_i16(&num("-7.5")).expect("ok"), -8);
}

#[test]
fn to_integers_reject_specials_and_overflow() {
    let e = to_i32(&Numeric::NaN).expect_err("NaN");
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(e.message, "cannot convert NaN to integer");
    let e = to_i64(&Numeric::PosInf).expect_err("inf");
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(e.message, "cannot convert infinity to bigint");
    let e = to_i16(&num("40000")).expect_err("range");
    assert_eq!(e.sqlstate.code(), "22003");
    assert_eq!(e.message, "smallint out of range");
}

#[test]
fn float_to_numeric_uses_pg_precision() {
    assert_eq!(text_of(&Datum::Numeric(from_f64(0.1).expect("ok"))), "0.1");
    assert_eq!(text_of(&Datum::Numeric(from_f64(1.0 / 3.0).expect("ok"))), "0.333333333333333");
    assert_eq!(text_of(&Datum::Numeric(from_f64(1e20).expect("ok"))), "100000000000000000000");
    assert_eq!(text_of(&Datum::Numeric(from_f64(1.23456789e-7).expect("ok"))), "0.000000123456789");
    assert_eq!(text_of(&Datum::Numeric(from_f32(1.1f32).expect("ok"))), "1.1");
    assert!(from_f64(f64::NAN).expect("ok").is_nan());
    assert_eq!(from_f64(f64::NEG_INFINITY).expect("ok"), Numeric::NegInf);
}

#[test]
fn numeric_to_float_round_trips() {
    assert_eq!(to_f64(&num("0.1")).expect("ok"), 0.1);
    assert_eq!(to_f32(&num("1.1")).expect("ok"), 1.1f32);
    assert!(to_f64(&Numeric::NaN).expect("ok").is_nan());
    let e = to_f64(&num("1e400")).expect_err("overflow");
    assert_eq!(e.sqlstate.code(), "22003");
}

#[test]
fn scale_functions() {
    with_ctx(|ctx| {
        let scale = f_scale(&[Datum::Numeric(num("1.50"))], ctx).expect("ok");
        assert_eq!(scale, Datum::Int4(2));
        assert_eq!(f_scale(&[Datum::Numeric(Numeric::NaN)], ctx).expect("ok"), Datum::Null);
        let min = f_min_scale(&[Datum::Numeric(num("1.500"))], ctx).expect("ok");
        assert_eq!(min, Datum::Int4(1));
        let trimmed = f_trim_scale(&[Datum::Numeric(num("1.500"))], ctx).expect("ok");
        assert_eq!(text_of(&trimmed), "1.5");
        let trimmed = f_trim_scale(&[Datum::Numeric(num("100.00"))], ctx).expect("ok");
        assert_eq!(text_of(&trimmed), "100");
    });
}

#[test]
fn factorial_values_and_errors() {
    with_ctx(|ctx| {
        let v = f_factorial(&[Datum::Int8(20)], ctx).expect("ok");
        assert_eq!(text_of(&v), "2432902008176640000");
        assert_eq!(text_of(&f_factorial(&[Datum::Int8(0)], ctx).expect("ok")), "1");
        let r = f_factorial(&[Datum::Int8(-1)], ctx);
        assert_eq!(sqlstate_of(r), "22003");
        let r = f_factorial(&[Datum::Int8(FACTORIAL_MAX + 1)], ctx);
        assert_eq!(sqlstate_of(r), "22003");
    });
}

#[test]
fn gcd_and_lcm_keep_fractional_digits() {
    with_ctx(|ctx| {
        let g = f_gcd(&[Datum::Numeric(num("12.5")), Datum::Numeric(num("7.5"))], ctx).expect("ok");
        assert_eq!(text_of(&g), "2.5");
        let l = f_lcm(&[Datum::Numeric(num("1.5")), Datum::Numeric(num("2.5"))], ctx).expect("ok");
        assert_eq!(text_of(&l), "7.5");
        let l = f_lcm(&[Datum::Numeric(num("4")), Datum::Numeric(num("-6"))], ctx).expect("ok");
        assert_eq!(text_of(&l), "12");
    });
}

/// PostgreSQL: `lcm(9999 * 10^131068 + (10^131068 - 1), 2)` is `value overflows numeric format`.
#[test]
fn lcm_past_the_digit_limit_overflows() {
    with_ctx(|ctx| {
        let big = format!("1{}", "0".repeat(131072));
        let err = f_lcm(&[Datum::Numeric(num(&big)), Datum::Numeric(num("1"))], ctx).expect_err("overflow");
        assert_eq!(err.message, "value overflows numeric format");
    });
}

/// PostgreSQL numeric.sql: `select log(0.0)` is `cannot take logarithm of zero` with the CONTEXT
/// `SQL function "log" statement 1`, because log(numeric) is an SQL function.
#[test]
fn log_of_zero_carries_the_sql_function_context() {
    with_ctx(|ctx| {
        let err = f_log_sql_named(&[Datum::Numeric(num("0.0"))], ctx).expect_err("zero");
        assert_eq!(err.message, "cannot take logarithm of zero");
        assert_eq!(err.context.as_deref(), Some("SQL function \"log\" statement 1"));
    });
}

#[test]
fn width_bucket_matches_pg_example() {
    with_ctx(|ctx| {
        let args = [
            Datum::Numeric(num("5.35")),
            Datum::Numeric(num("0.024")),
            Datum::Numeric(num("10.06")),
            Datum::Int4(5),
        ];
        assert_eq!(f_width_bucket(&args, ctx).expect("ok"), Datum::Int4(3));
        let below = [
            Datum::Numeric(num("-1")),
            Datum::Numeric(num("0")),
            Datum::Numeric(num("10")),
            Datum::Int4(5),
        ];
        assert_eq!(f_width_bucket(&below, ctx).expect("ok"), Datum::Int4(0));
        let above = [
            Datum::Numeric(num("10")),
            Datum::Numeric(num("0")),
            Datum::Numeric(num("10")),
            Datum::Int4(5),
        ];
        assert_eq!(f_width_bucket(&above, ctx).expect("ok"), Datum::Int4(6));
        let bad = [
            Datum::Numeric(num("1")),
            Datum::Numeric(num("0")),
            Datum::Numeric(num("10")),
            Datum::Int4(0),
        ];
        assert_eq!(sqlstate_of(f_width_bucket(&bad, ctx)), "2201G");
    });
}

#[test]
fn in_range_basic_window_semantics() {
    // 5 <= 3 + 2 (following, less-or-equal form)
    assert!(in_range(&num("5"), &num("3"), &num("2"), false, true).expect("ok"));
    // 6 >= 3 - 2 (preceding, greater-or-equal form) is true
    assert!(in_range(&num("6"), &num("3"), &num("2"), true, false).expect("ok"));
    // Negative offsets are rejected per the spec.
    let e = in_range(&num("1"), &num("1"), &num("-1"), false, true).expect_err("negative");
    assert_eq!(e.sqlstate.code(), "22013");
}

#[test]
fn random_stays_in_bounds() {
    with_ctx(|ctx| {
        for _ in 0..20 {
            let v = f_random(&[Datum::Numeric(num("1.5")), Datum::Numeric(num("2.5"))], ctx).expect("ok");
            let n = match &v {
                Datum::Numeric(Numeric::Finite(d)) => d.clone(),
                other => panic!("unexpected {other:?}"),
            };
            assert!(n >= BigDecimal::from_str("1.5").expect("lit"));
            assert!(n <= BigDecimal::from_str("2.5").expect("lit"));
        }
        let r = f_random(&[Datum::Numeric(num("3")), Datum::Numeric(num("1"))], ctx);
        assert_eq!(sqlstate_of(r), "22023");
    });
}

#[test]
fn seeded_random_matches_postgresql() {
    with_ctx(|ctx| {
        ctx.session.set_seed(0.5);
        let v = f_random(&[Datum::Numeric(num("1.0")), Datum::Numeric(num("2.0"))], ctx).expect("ok");
        assert_eq!(v, Datum::Numeric(num("1.2")));
    });
}

#[test]
fn nbase_groups_strip_zero_groups() {
    // 1.50 and 1.5 share the value; groups [1, 5000], weight 0.
    let (g, w) = nbase_groups(&BigDecimal::from_str("1.50").expect("lit"));
    assert_eq!((g, w), (vec![1u16, 5000], 0));
    // 10000 = one group at weight 1.
    let (g, w) = nbase_groups(&BigDecimal::from_str("10000").expect("lit"));
    assert_eq!((g, w), (vec![1u16], 1));
    // 0.0001 = one group at weight -1.
    let (g, w) = nbase_groups(&BigDecimal::from_str("0.0001").expect("lit"));
    assert_eq!((g, w), (vec![1u16], -1));
    let (g, _) = nbase_groups(&BigDecimal::from_str("0").expect("lit"));
    assert!(g.is_empty());
}

#[test]
fn hash_of_zero_and_specials() {
    with_ctx(|ctx| {
        assert_eq!(f_hash_numeric(&[Datum::Numeric(Numeric::NaN)], ctx).expect("ok"), Datum::Int4(0));
        assert_eq!(f_hash_numeric(&[Datum::Numeric(Numeric::PosInf)], ctx).expect("ok"), Datum::Int4(0));
        assert_eq!(f_hash_numeric(&[Datum::Numeric(num("0"))], ctx).expect("ok"), Datum::Int4(-1));
        let seed = 7i64;
        assert_eq!(
            f_hash_numeric_extended(&[Datum::Numeric(num("0")), Datum::Int8(seed)], ctx).expect("ok"),
            Datum::Int8(6)
        );
    });
}

#[test]
fn hash_ignores_trailing_zeros() {
    with_ctx(|ctx| {
        let a = f_hash_numeric(&[Datum::Numeric(num("1.5"))], ctx).expect("ok");
        let b = f_hash_numeric(&[Datum::Numeric(num("1.50"))], ctx).expect("ok");
        assert_eq!(a, b);
    });
}

#[test]
fn ln_of_ten_matches_pg() {
    with_ctx(|ctx| {
        let v = f_ln(&[Datum::Numeric(num("10"))], ctx).expect("ok");
        assert_eq!(text_of(&v), "2.3025850929940457");
    });
}
