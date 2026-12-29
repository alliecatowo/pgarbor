use super::*;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::registry::builtin_env;

/// Run a scalar implementation with a deterministic session.
fn run(f: ScalarFn, args: &[Datum]) -> Result<Datum> {
    let env = builtin_env();
    let io = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &io,
        session: &session,
        arg_types: &[],
        result_type: TypeId::INT4,
        collation: 0,
    };
    f(args, &ctx)
}

/// (SQLSTATE code, message) of an expected error.
fn err(r: Result<Datum>) -> (String, String) {
    let e = r.expect_err("expected an error").into_inner();
    (e.sqlstate.code().to_string(), e.message)
}

#[test]
fn count_transitions_are_callable_functions() {
    let call = |name: &str, args: &[Datum]| {
        let proc = crate::catalog_data::PROCS.iter().find(|p| p.name == name).expect("a pg_proc row");
        match lookup(proc) {
            Some(FuncImpl::Scalar(f)) if proc.module == crate::catalog_data::ImplModule::IntOps => run(f, args),
            _ => Err(unsupported(proc)),
        }
    };
    let five = Datum::Int8(5);
    assert_eq!(call("int8inc", std::slice::from_ref(&five)).expect("int8inc"), Datum::Int8(6));
    let pair = [five.clone(), Datum::Float8(1.0), Datum::Float8(2.0)];
    assert_eq!(call("int8inc_float8_float8", &pair).expect("int8inc_float8_float8"), Datum::Int8(6));
    assert_eq!(call("int8dec_any", &[five, Datum::Int8(1)]).expect("int8dec_any"), Datum::Int8(4));
    assert_eq!(err(call("int8inc", &[Datum::Int8(i64::MAX)])).1, "bigint out of range");
}

#[test]
fn int4_add_overflow_message() {
    assert_eq!(
        err(run(op_add::<O4>, &[Datum::Int4(i32::MAX), Datum::Int4(1)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
}

#[test]
fn int2_add_overflow_message() {
    assert_eq!(
        err(run(op_add::<O2>, &[Datum::Int2(i16::MAX), Datum::Int2(1)])),
        ("22003".to_string(), "smallint out of range".to_string())
    );
}

#[test]
fn int8_mul_overflow_message() {
    assert_eq!(
        err(run(op_mul::<O8>, &[Datum::Int8(i64::MAX), Datum::Int8(2)])),
        ("22003".to_string(), "bigint out of range".to_string())
    );
}

#[test]
fn mixed_width_result_is_wider_type() {
    assert_eq!(run(op_mul::<O8>, &[Datum::Int4(2), Datum::Int8(3)]).unwrap(), Datum::Int8(6));
    assert_eq!(run(op_add::<O4>, &[Datum::Int2(2), Datum::Int4(3)]).unwrap(), Datum::Int4(5));
}

#[test]
fn division_by_zero_and_min_over_minus_one() {
    assert_eq!(
        err(run(op_div::<O4>, &[Datum::Int4(1), Datum::Int4(0)])),
        ("22012".to_string(), "division by zero".to_string())
    );
    assert_eq!(
        err(run(op_div::<O4>, &[Datum::Int4(i32::MIN), Datum::Int4(-1)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(
        err(run(op_div::<O2>, &[Datum::Int2(i16::MIN), Datum::Int2(-1)])),
        ("22003".to_string(), "smallint out of range".to_string())
    );
    assert_eq!(run(op_div::<O4>, &[Datum::Int4(-7), Datum::Int4(2)]).unwrap(), Datum::Int4(-3));
}

#[test]
fn modulo_signs_and_min_over_minus_one() {
    assert_eq!(run(op_mod::<O4>, &[Datum::Int4(i32::MIN), Datum::Int4(-1)]).unwrap(), Datum::Int4(0));
    assert_eq!(run(op_mod::<O4>, &[Datum::Int4(-7), Datum::Int4(3)]).unwrap(), Datum::Int4(-1));
    assert_eq!(run(op_mod::<O4>, &[Datum::Int4(7), Datum::Int4(-3)]).unwrap(), Datum::Int4(1));
    assert_eq!(
        err(run(op_mod::<O8>, &[Datum::Int8(5), Datum::Int8(0)])),
        ("22012".to_string(), "division by zero".to_string())
    );
}

#[test]
fn negate_and_abs_overflow() {
    assert_eq!(
        err(run(op_neg::<O4>, &[Datum::Int4(i32::MIN)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(
        err(run(op_abs::<O4>, &[Datum::Int4(i32::MIN)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(run(op_abs::<O8>, &[Datum::Int8(-5)]).unwrap(), Datum::Int8(5));
}

#[test]
fn casts_narrow_with_range_check() {
    assert_eq!(
        err(run(op_plus::<O2>, &[Datum::Int4(40000)])),
        ("22003".to_string(), "smallint out of range".to_string())
    );
    assert_eq!(run(op_plus::<O2>, &[Datum::Int4(-32768)]).unwrap(), Datum::Int2(-32768));
    assert_eq!(
        err(run(op_plus::<O4>, &[Datum::Int8(1 << 40)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(run(op_plus::<O8>, &[Datum::Int4(7)]).unwrap(), Datum::Int8(7));
}

#[test]
fn shifts_mask_the_count() {
    assert_eq!(run(op_shl4, &[Datum::Int4(1), Datum::Int4(33)]).unwrap(), Datum::Int4(2));
    assert_eq!(run(op_shl8, &[Datum::Int8(1), Datum::Int4(65)]).unwrap(), Datum::Int8(2));
    assert_eq!(run(op_shr4, &[Datum::Int4(-8), Datum::Int4(1)]).unwrap(), Datum::Int4(-4));
    // 1 << 17 in int32 is 131072, truncated to int2 = 0
    assert_eq!(run(op_shl2, &[Datum::Int2(1), Datum::Int4(17)]).unwrap(), Datum::Int2(0));
}

#[test]
fn bitwise_ops() {
    assert_eq!(run(bit_not::<O2>, &[Datum::Int2(0)]).unwrap(), Datum::Int2(-1));
    assert_eq!(run(bit_xor::<O8>, &[Datum::Int8(6), Datum::Int8(3)]).unwrap(), Datum::Int8(5));
}

#[test]
fn gcd_and_lcm() {
    assert_eq!(run(op_gcd::<O4>, &[Datum::Int4(12), Datum::Int4(18)]).unwrap(), Datum::Int4(6));
    assert_eq!(run(op_gcd::<O4>, &[Datum::Int4(i32::MIN), Datum::Int4(-1)]).unwrap(), Datum::Int4(1));
    assert_eq!(
        err(run(op_gcd::<O4>, &[Datum::Int4(i32::MIN), Datum::Int4(0)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(
        err(run(op_gcd::<O4>, &[Datum::Int4(i32::MIN), Datum::Int4(i32::MIN)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(run(op_lcm::<O4>, &[Datum::Int4(4), Datum::Int4(-6)]).unwrap(), Datum::Int4(12));
    assert_eq!(run(op_lcm::<O4>, &[Datum::Int4(0), Datum::Int4(9)]).unwrap(), Datum::Int4(0));
    assert_eq!(
        err(run(op_lcm::<O4>, &[Datum::Int4(i32::MAX), Datum::Int4(i32::MAX - 1)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
    assert_eq!(run(op_gcd::<O8>, &[Datum::Int8(i64::MIN), Datum::Int8(-1)]).unwrap(), Datum::Int8(1));
}

#[test]
fn comparisons_and_btcmp() {
    assert_eq!(run(op_lt, &[Datum::Int2(1), Datum::Int8(2)]).unwrap(), Datum::Bool(true));
    assert_eq!(run(op_ge, &[Datum::Int4(1), Datum::Int4(2)]).unwrap(), Datum::Bool(false));
    assert_eq!(run(op_btcmp, &[Datum::Int4(1), Datum::Int4(2)]).unwrap(), Datum::Int4(-1));
    assert_eq!(run(op_btcmp, &[Datum::Int8(2), Datum::Int8(2)]).unwrap(), Datum::Int4(0));
    assert_eq!(run(op_btcmp, &[Datum::Int2(3), Datum::Int4(2)]).unwrap(), Datum::Int4(1));
}

#[test]
fn larger_smaller_and_inc() {
    assert_eq!(run(op_larger::<O4>, &[Datum::Int4(3), Datum::Int4(9)]).unwrap(), Datum::Int4(9));
    assert_eq!(run(op_smaller::<O2>, &[Datum::Int2(3), Datum::Int2(9)]).unwrap(), Datum::Int2(3));
    assert_eq!(
        err(run(op_inc::<O4>, &[Datum::Int4(i32::MAX)])),
        ("22003".to_string(), "integer out of range".to_string())
    );
}

#[test]
fn in_range_semantics() {
    // less = true: 5 <= base + offset = 3 + 2
    assert_eq!(
        run(in_range_any, &[Datum::Int4(5), Datum::Int4(3), Datum::Int4(2), Datum::Bool(false), Datum::Bool(true)])
            .unwrap(),
        Datum::Bool(true)
    );
    // base - offset = 5, val >= 5
    assert_eq!(
        run(in_range_any, &[Datum::Int4(5), Datum::Int4(10), Datum::Int4(5), Datum::Bool(true), Datum::Bool(false)])
            .unwrap(),
        Datum::Bool(true)
    );
    // int8 sum overflow: base + offset overflows, so the sum is "infinite" and val <= sum holds
    assert_eq!(
        run(in_range_any, &[Datum::Int8(7), Datum::Int8(i64::MAX), Datum::Int8(1), Datum::Bool(false), Datum::Bool(true)])
            .unwrap(),
        Datum::Bool(true)
    );
    assert_eq!(
        err(run(in_range_any, &[Datum::Int4(1), Datum::Int4(1), Datum::Int4(-1), Datum::Bool(false), Datum::Bool(true)])),
        ("22013".to_string(), "invalid preceding or following size in window function".to_string())
    );
}

#[test]
fn random_bounds_error() {
    assert_eq!(
        err(run(op_random4, &[Datum::Int4(5), Datum::Int4(1)])),
        ("22023".to_string(), "lower bound must be less than or equal to upper bound".to_string())
    );
    match run(op_random4, &[Datum::Int4(1), Datum::Int4(6)]).unwrap() {
        Datum::Int4(v) => assert!((1..=6).contains(&v)),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(run(op_random8, &[Datum::Int8(4), Datum::Int8(4)]).unwrap(), Datum::Int8(4));
}

#[test]
fn hash_fixtures() {
    // oracle fixtures from compare.rs: hashint4(1) = hashint8(1) = -1905060026
    assert_eq!(run(hash_u32_key, &[Datum::Int4(1)]).unwrap(), Datum::Int4(-1905060026));
    assert_eq!(run(hash_i64_key, &[Datum::Int8(1)]).unwrap(), Datum::Int4(-1905060026));
    // hashint4extended(1, 0) = -3670598878359251130
    assert_eq!(
        run(hash_u32_key_extended, &[Datum::Int4(1), Datum::Int8(0)]).unwrap(),
        Datum::Int8(-3670598878359251130)
    );
}

#[test]
fn fold_matches_pg_for_negative_values() {
    // lohalf ^ ~hihalf for -1: lo = 0xffffffff, hi = 0xffffffff -> ~hi = 0 -> 0xffffffff
    assert_eq!(fold_int8(-1), 0xffff_ffff);
    assert_eq!(fold_int8(1), 1);
}
