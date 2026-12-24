//! Range function tests.

use crate::context::{FuncCtx, IoConfig, TestSession};
use crate::datum::{Datum, TypeId};
use crate::numeric::io::parse_numeric;
use pgarbor_common::Result;

fn call(oid: u32, args: &[Datum], types: &[TypeId]) -> Result<Datum> {
    let env = crate::registry::builtin_env();
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx { env, io: &cfg, session: &sess, arg_types: types, result_type: TypeId::FLOAT8, collation: 0 };
    crate::func::implementation(oid)?.call(args, &ctx)
}

fn num(s: &str) -> Datum {
    Datum::Numeric(parse_numeric(s).unwrap())
}

#[test]
fn numrange_subdiff_saturates_to_infinity() {
    // Values from PostgreSQL 18.7: a difference beyond the numeric range is an infinity, not an error.
    let types = [TypeId::NUMERIC, TypeId::NUMERIC];
    let nines = format!("{}", "9".repeat(131072));
    let big = call(3924, &[num(&nines), num(&format!("-{nines}"))], &types).unwrap();
    assert_eq!(big, Datum::Float8(f64::INFINITY));
    let small = call(3924, &[num("1e1000"), num("1")], &types).unwrap();
    assert_eq!(small, Datum::Float8(f64::INFINITY));
    let below = call(3924, &[num("1"), num("1e1000")], &types).unwrap();
    assert_eq!(below, Datum::Float8(f64::NEG_INFINITY));
}
