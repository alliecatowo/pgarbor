use super::*;
use crate::array::Array;
use crate::datum::Interval;
use bigdecimal::BigDecimal;
use num_bigint::BigInt;
use proptest::prelude::*;

fn dec(s: &str, scale: i64) -> Numeric {
    Numeric::Finite(BigDecimal::new(BigInt::parse_bytes(s.as_bytes(), 10).unwrap(), scale))
}

fn sample_values() -> Vec<Datum> {
    vec![
        Datum::Null,
        Datum::Bool(true),
        Datum::Bool(false),
        Datum::Int2(-5),
        Datum::Int4(i32::MIN),
        Datum::Int8(i64::MAX),
        Datum::Float4(1.5),
        Datum::Float4(f32::NAN),
        Datum::Float8(-0.0),
        Datum::Float8(f64::INFINITY),
        Datum::Numeric(dec("150", 2)),
        Datum::Numeric(dec("-12345678901234567890123", 5)),
        Datum::Numeric(Numeric::zero()),
        Datum::Numeric(Numeric::NaN),
        Datum::Numeric(Numeric::PosInf),
        Datum::Numeric(Numeric::NegInf),
        Datum::text("héllo"),
        Datum::text(""),
        Datum::Bytea(vec![0, 1, 255]),
        Datum::Uuid([7; 16]),
        Datum::Date(i32::MAX),
        Datum::Time(86_400_000_000),
        Datum::TimeTz(5, -19800),
        Datum::Timestamp(i64::MIN),
        Datum::TimestampTz(42),
        Datum::Interval(Interval::new(1, -2, 3)),
        Datum::Json("{ \"a\" : 1 }".to_string()),
        Datum::Jsonb(Jsonb::object_from_pairs(vec![
            ("b".into(), Jsonb::Array(vec![Jsonb::Null, Jsonb::Bool(true), Jsonb::Number(dec("150", 2))])),
            ("aa".into(), Jsonb::String("x".into())),
        ])),
        Datum::array(Array::from_vec(23, vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)])),
        Datum::array(Array::empty(25)),
        Datum::array(Array {
            elem: 23,
            dims: vec![(2, 1), (2, 0)],
            items: vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3), Datum::Int4(4)],
        }),
        Datum::Oid(u32::MAX),
        Datum::Char(0),
        Datum::record(vec![Datum::Int4(1), Datum::record(vec![Datum::text("x"), Datum::Null])]),
    ]
}

#[test]
fn acceptance_int4() {
    assert_eq!(encode_row(&[Datum::Int4(1)]).unwrap(), vec![1, 1, 4, 1, 0, 0, 0]);
}

#[test]
fn roundtrip_all_variants() {
    let vals = sample_values();
    let bytes = encode_row(&vals).unwrap();
    let back = decode_row(&bytes).unwrap();
    assert_eq!(back.len(), vals.len());
    assert_eq!(encode_row(&back).unwrap(), bytes);
    for (a, b) in vals.iter().zip(&back) {
        match a {
            Datum::Float4(f) if f.is_nan() => assert!(matches!(b, Datum::Float4(g) if g.is_nan())),
            Datum::Numeric(n) => {
                assert_eq!(a, b);
                assert_eq!(n.dscale(), b.as_numeric().unwrap().dscale());
            }
            _ => assert_eq!(a, b),
        }
    }
}

#[test]
fn unknown_version_rejected() {
    let e = decode_row(&[3, 0]).unwrap_err();
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.contains("unsupported tuple format version 3"));
}

#[test]
fn truncated_rejected() {
    let bytes = encode_row(&sample_values()).unwrap();
    for cut in 0..bytes.len() {
        let e = decode_row(&bytes[..cut]).unwrap_err();
        assert_eq!(e.sqlstate.code(), "XX001");
    }
    let mut extra = bytes.clone();
    extra.push(0);
    assert_eq!(decode_row(&extra).unwrap_err().sqlstate.code(), "XX001");
}

#[test]
fn projection_skips_columns() {
    let vals = sample_values();
    let bytes = encode_row(&vals).unwrap();
    let all = decode_row(&bytes).unwrap();
    let got = decode_columns(&bytes, &[1, 16, 28], vals.len() + 2).unwrap();
    assert_eq!(got.len(), vals.len() + 2);
    for (i, d) in got.iter().enumerate() {
        if [1usize, 16, 28].contains(&i) {
            assert_eq!(d, &all[i]);
        } else {
            assert!(d.is_null());
        }
    }
    let none = decode_columns(&bytes, &[], 0).unwrap();
    assert_eq!(none.len(), vals.len());
    assert!(none.iter().all(|d| d.is_null()));
}

#[test]
fn non_minimal_varint_rejected() {
    assert_eq!(decode_row(&[1, 0x80, 0x00]).unwrap_err().sqlstate.code(), "XX001");
}

#[test]
fn partial_decode_validates_skipped_inet_and_range() {
    // Invalid IPv4 prefix (/33), invalid IPv6 prefix (/129), and unknown address family (99).
    for inet_bytes in [
        vec![1, 1, T_INET, 2, 33, 127, 0, 0, 1],
        [vec![1, 1, T_INET, 3, 129], vec![0u8; 16]].concat(),
        vec![1, 1, T_INET, 99, 0],
    ] {
        let full = decode_row(&inet_bytes).unwrap_err();
        let partial = decode_columns(&inet_bytes, &[], 1).unwrap_err();
        assert_eq!(full.sqlstate.code(), "XX001");
        assert_eq!(partial.sqlstate.code(), "XX001");
    }
    // Valid IPv4 /32 and IPv6 /128 are skipped cleanly.
    assert!(decode_columns(&[1, 1, T_INET, 2, 32, 127, 0, 0, 1], &[], 1).is_ok());
    let valid_v6 = [vec![1, 1, T_INET, 3, 128], vec![0u8; 16]].concat();
    assert!(decode_columns(&valid_v6, &[], 1).is_ok());

    // Range (v2) with NULL lower bound or NULL upper bound fails in both full and partial reads.
    let null_lower = vec![2, 1, T_RANGE, 0x94, 0x1e, 0x00, T_NULL, T_INT4, 1, 0, 0, 0];
    let null_upper = vec![2, 1, T_RANGE, 0x94, 0x1e, 0x00, T_INT4, 1, 0, 0, 0, T_NULL];
    for bytes in [null_lower, null_upper] {
        let full = decode_row(&bytes).unwrap_err();
        let partial = decode_columns(&bytes, &[], 1).unwrap_err();
        assert_eq!(full.sqlstate.code(), "XX001");
        assert_eq!(partial.sqlstate.code(), "XX001");
    }
    // Valid range is skipped cleanly.
    let valid_range = vec![2, 1, T_RANGE, 0x94, 0x1e, 0x02, T_INT4, 1, 0, 0, 0, T_INT4, 2, 0, 0, 0];
    assert!(decode_columns(&valid_range, &[], 1).is_ok());
}

#[test]
fn deep_nesting_rejected_not_overflowed() {
    let mut bytes = vec![1u8, 1];
    for _ in 0..100_000 {
        bytes.extend_from_slice(&[T_RECORD, 1]);
    }
    assert_eq!(decode_row(&bytes).unwrap_err().sqlstate.code(), "XX001");
}

fn arb_numeric() -> impl Strategy<Value = Numeric> {
    prop_oneof![
        (any::<i64>(), 0i64..40).prop_map(|(i, s)| Numeric::Finite(BigDecimal::new(BigInt::from(i), s))),
        Just(Numeric::NaN),
        Just(Numeric::PosInf),
        Just(Numeric::NegInf),
    ]
}

fn arb_jsonb() -> impl Strategy<Value = Jsonb> {
    let leaf = prop_oneof![
        Just(Jsonb::Null),
        any::<bool>().prop_map(Jsonb::Bool),
        (any::<i64>(), 0i64..10)
            .prop_map(|(i, s)| Jsonb::Number(Numeric::Finite(BigDecimal::new(BigInt::from(i), s)))),
        ".{0,8}".prop_map(Jsonb::String),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Jsonb::Array),
            prop::collection::vec((".{0,4}", inner), 0..4).prop_map(Jsonb::object_from_pairs),
        ]
    })
}

fn arb_datum() -> impl Strategy<Value = Datum> {
    let leaf = prop_oneof![
        Just(Datum::Null),
        any::<bool>().prop_map(Datum::Bool),
        any::<i16>().prop_map(Datum::Int2),
        any::<i32>().prop_map(Datum::Int4),
        any::<i64>().prop_map(Datum::Int8),
        any::<u32>().prop_map(|b| Datum::Float4(f32::from_bits(b))),
        any::<u64>().prop_map(|b| Datum::Float8(f64::from_bits(b))),
        arb_numeric().prop_map(Datum::Numeric),
        ".{0,12}".prop_map(Datum::Text),
        prop::collection::vec(any::<u8>(), 0..12).prop_map(Datum::Bytea),
        any::<[u8; 16]>().prop_map(Datum::Uuid),
        any::<i32>().prop_map(Datum::Date),
        any::<i64>().prop_map(Datum::Time),
        (any::<i64>(), any::<i32>()).prop_map(|(t, z)| Datum::TimeTz(t, z)),
        any::<i64>().prop_map(Datum::Timestamp),
        any::<i64>().prop_map(Datum::TimestampTz),
        (any::<i32>(), any::<i32>(), any::<i64>())
            .prop_map(|(m, d, u)| Datum::Interval(Interval::new(m, d, u))),
        ".{0,12}".prop_map(Datum::Json),
        arb_jsonb().prop_map(Datum::Jsonb),
        any::<u32>().prop_map(Datum::Oid),
        any::<u8>().prop_map(Datum::Char),
    ];
    leaf.prop_recursive(3, 32, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Datum::record),
            (any::<u32>(), prop::collection::vec(inner, 0..4))
                .prop_map(|(e, items)| Datum::array(Array::from_vec(e, items))),
        ]
    })
}

proptest! {
    #[test]
    fn canonical_roundtrip(vals in prop::collection::vec(arb_datum(), 0..6)) {
        let bytes = encode_row(&vals).unwrap();
        let back = decode_row(&bytes).unwrap();
        prop_assert_eq!(encode_row(&back).unwrap(), bytes.clone());
        let cols = decode_columns(&bytes, &[0, 2], 0).unwrap();
        prop_assert_eq!(cols.len(), vals.len());
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
        match decode_row(&bytes) {
            Ok(vals) => prop_assert_eq!(encode_row(&vals).unwrap(), bytes.clone()),
            Err(e) => prop_assert_eq!(e.sqlstate.code(), "XX001"),
        }
        if let Err(e) = decode_columns(&bytes, &[0, 1], 3) {
            prop_assert_eq!(e.sqlstate.code(), "XX001");
        }
    }
}
