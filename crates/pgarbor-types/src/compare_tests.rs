use super::*;
use crate::datum::Interval;
use crate::json::Jsonb;
use crate::numeric::bigdecimal::BigDecimal;
use crate::numeric::Numeric;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::str::FromStr;

fn env() -> &'static dyn TypeEnv {
    registry::builtin_env()
}
fn num(s: &str) -> Datum {
    Datum::Numeric(Numeric::from_decimal(BigDecimal::from_str(s).unwrap()))
}
fn h(ty: TypeId, d: &Datum) -> u64 {
    let mut s = DefaultHasher::new();
    hash_datum(env(), ty, d, &mut s).unwrap();
    s.finish()
}

#[test]
fn containers_have_equality_only_when_their_elements_do() {
    assert!(has_equality(env(), TypeId::INT4.oid));
    assert!(has_equality(env(), oids::XID));
    assert!(!has_default_comparison(env(), oids::XID));
    assert!(!has_equality(env(), oids::POINT));
    assert!(!has_equality(env(), TypeId::JSON.oid));
    let e = require_comparable(env(), oids::BOX, true).unwrap_err();
    assert_eq!(e.message, "could not identify an equality operator for type box");
}

#[test]
fn fallible_sort_is_stable_and_survives_contradictions() {
    let mut items: Vec<(i32, usize)> = [5, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5].into_iter().zip(0..).collect();
    let mut wanted = items.clone();
    wanted.sort_by_key(|x| x.0);
    try_sort_by(&mut items, |a, b| Ok(a.0.cmp(&b.0))).unwrap();
    assert_eq!(items, wanted);
    // Rock, paper, scissors.
    let mut cyclic: Vec<i32> = (0..200).map(|i| i * 7 % 3).collect();
    try_sort_by(&mut cyclic, |a, b| Ok([Ordering::Equal, Ordering::Less, Ordering::Greater][(b - a).rem_euclid(3) as usize]))
        .unwrap();
    assert_eq!(cyclic.iter().filter(|x| **x == 0).count(), 67);
    assert!(try_sort_by(&mut [2, 1], |_, _| Err(PgError::internal("no order"))).is_err());
}

#[test]
fn unknown_record_column_fails_only_when_reached() {
    // PG record_cmp: columns before the unknown one decide first; equal columns reach it and fail.
    let ty = crate::anon_record::record_type(env(), [TypeId::INT4, TypeId::of(oids::UNKNOWN)]).unwrap();
    let row = |n: i32| Datum::record(vec![Datum::Int4(n), Datum::text("a")]);
    assert_eq!(cmp_datums(env(), ty, &row(1), &row(2)).unwrap(), Ordering::Less);
    let e = cmp_datums(env(), ty, &row(1), &row(1)).unwrap_err();
    assert_eq!(e.message, "could not identify a comparison function for type unknown");
    let e = sql_eq(env(), ty, &row(1), &row(1)).unwrap_err();
    assert_eq!(e.message, "could not identify an equality operator for type unknown");
}

#[test]
fn float_order() {
    let t = TypeId::FLOAT8;
    let nan = Datum::Float8(f64::NAN);
    let inf = Datum::Float8(f64::INFINITY);
    assert_eq!(cmp_datums(env(), t, &nan, &inf).unwrap(), Ordering::Greater);
    assert_eq!(cmp_datums(env(), t, &nan, &nan).unwrap(), Ordering::Equal);
    assert_eq!(cmp_datums(env(), t, &Datum::Float8(-0.0), &Datum::Float8(0.0)).unwrap(), Ordering::Equal);
    assert_eq!(h(t, &Datum::Float8(-0.0)), h(t, &Datum::Float8(0.0)));
    assert_eq!(h(t, &nan), h(t, &Datum::Float8(-f64::NAN)));
}

#[test]
fn numeric_eq_and_hash() {
    let t = TypeId::NUMERIC;
    assert_eq!(sql_eq(env(), t, &num("1.0"), &num("1.00")).unwrap(), Some(true));
    assert_eq!(h(t, &num("1.0")), h(t, &num("1.00")));
    assert_eq!(h(t, &num("0.0")), h(t, &num("0")));
    assert_ne!(h(t, &num("1.0")), h(t, &num("1.1")));
}

#[test]
fn bpchar_and_interval() {
    let b = TypeId::BPCHAR;
    assert!(not_distinct(env(), b, &Datum::text("a "), &Datum::text("a")).unwrap());
    assert_eq!(h(b, &Datum::text("a ")), h(b, &Datum::text("a")));
    let t = TypeId::TEXT;
    assert!(!not_distinct(env(), t, &Datum::text("a "), &Datum::text("a")).unwrap());
    let i = TypeId::INTERVAL;
    let m = Datum::Interval(Interval::new(1, 0, 0));
    let d = Datum::Interval(Interval::new(0, 30, 0));
    assert!(not_distinct(env(), i, &m, &d).unwrap());
    assert_eq!(h(i, &m), h(i, &d));
}

#[test]
fn oid_unsigned_and_nulls() {
    assert_eq!(
        cmp_datums(env(), TypeId::OID, &Datum::Oid(4_294_967_295), &Datum::Oid(1)).unwrap(),
        Ordering::Greater
    );
    let t = TypeId::INT4;
    let n = Datum::Null;
    let one = Datum::Int4(1);
    assert_eq!(cmp_datums(env(), t, &n, &one).unwrap(), Ordering::Greater);
    assert_eq!(cmp_datums(env(), t, &n, &n).unwrap(), Ordering::Equal);
    assert_eq!(sql_eq(env(), t, &n, &one).unwrap(), None);
    assert!(not_distinct(env(), t, &n, &n).unwrap());
    assert_eq!(cmp_sort(env(), t, &n, &one, false, true).unwrap(), Ordering::Less);
    assert_eq!(cmp_sort(env(), t, &n, &one, true, true).unwrap(), Ordering::Less);
    assert_eq!(cmp_sort(env(), t, &n, &one, true, false).unwrap(), Ordering::Greater);
    assert_eq!(cmp_sort(env(), t, &Datum::Int4(2), &one, true, false).unwrap(), Ordering::Less);
}

#[test]
fn json_has_no_ordering() {
    let j = Datum::Json("1".into());
    let e = cmp_datums(env(), TypeId::JSON, &j, &j).unwrap_err();
    assert_eq!(e.sqlstate.code(), "42883");
    assert_eq!(e.message, "could not identify an ordering operator for type json");
    let e = sql_eq(env(), TypeId::JSON, &j, &j).unwrap_err();
    assert_eq!(e.message, "could not identify an equality operator for type json");
    assert!(!is_orderable(env(), TypeId::JSON).unwrap());
    // PG: xid has equality but no default btree operator class.
    assert!(!is_orderable(env(), TypeId::of(oids::XID)).unwrap());
    assert!(is_orderable(env(), TypeId::INT4).unwrap());
    assert!(is_orderable(env(), TypeId::TEXT_ARRAY).unwrap());
}

#[test]
fn arrays() {
    let t = TypeId::INT4_ARRAY;
    let a = |v: Vec<Datum>| Datum::array(Array::from_vec(23, v));
    let i = |v: i32| Datum::Int4(v);
    assert_eq!(cmp_datums(env(), t, &a(vec![i(1), i(2)]), &a(vec![i(1), i(2), i(0)])).unwrap(), Ordering::Less);
    assert_eq!(
        cmp_datums(env(), t, &a(vec![i(1), Datum::Null]), &a(vec![i(1), i(2)])).unwrap(),
        Ordering::Greater
    );
    assert!(not_distinct(env(), t, &a(vec![i(1), Datum::Null]), &a(vec![i(1), Datum::Null])).unwrap());
    assert_eq!(h(t, &a(vec![i(1), i(2)])), h(t, &a(vec![i(1), i(2)])));
}

#[test]
fn anonymous_records() {
    let t = TypeId::RECORD;
    let r = |v: Vec<Datum>| Datum::record(v);
    assert_eq!(
        cmp_datums(
            env(),
            t,
            &r(vec![Datum::Int4(1), Datum::Null]),
            &r(vec![Datum::Int4(1), Datum::Text("x".into())])
        )
        .unwrap(),
        Ordering::Greater
    );
    assert!(not_distinct(env(), t, &r(vec![Datum::Int4(1)]), &r(vec![Datum::Int4(1)])).unwrap());
}

#[test]
fn timetz_and_u64() {
    let t = TypeId::TIMETZ;
    // same instant: ordered by zone
    let a = Datum::TimeTz(0, -3600);
    let b = Datum::TimeTz(-3_600_000_000, 0);
    assert_eq!(cmp_datums(env(), t, &a, &b).unwrap(), Ordering::Less);
    let x = TypeId::of(oids::XID8);
    assert_eq!(cmp_datums(env(), x, &Datum::Int8(-1), &Datum::Int8(1)).unwrap(), Ordering::Greater);
}

#[test]
fn jsonb_order() {
    let a = Datum::Jsonb(Jsonb::Null);
    let b = Datum::Jsonb(Jsonb::Bool(false));
    assert_eq!(cmp_datums(env(), TypeId::JSONB, &a, &b).unwrap(), Ordering::Less);
}

#[test]
fn anonymous_records_compare_by_their_shape() {
    let env = crate::registry::builtin_env();
    let ty = anon_record::record_type(env, [TypeId::of(oids::BPCHAR)]).unwrap();
    let row = |s: &str| Datum::record(vec![Datum::Text(s.into())]);
    assert_eq!(cmp_datums(env, ty, &row("a "), &row("a")).unwrap(), Ordering::Equal);
}

#[test]
fn enum_order_needs_labels() {
    // BuiltinTypeEnv has no user enums; exercised centrally with a catalog-backed env.
    assert!(is_orderable(env(), TypeId::BOOL).unwrap());
}

#[test]
fn pg_hash_fixtures() {
    assert_eq!(pg_hash_uint32(1).unwrap() as i32, -1905060026);
    assert_eq!(pg_hash_bytes(b"abc").unwrap() as i32, -785388649);
    assert_eq!(pg_hash_uint32_extended(1, 0).unwrap() as i64, -3670598878359251130);
    let _ = pg_hash_bytes(b"hello world, this is longer than twelve").unwrap();
    assert_ne!(pg_hash_bytes_extended(b"abc", 7).unwrap(), pg_hash_bytes_extended(b"abc", 0).unwrap());
    assert_eq!(pg_hash_bytes_extended(b"abc", 0).unwrap() as u32, pg_hash_bytes(b"abc").unwrap());
}
