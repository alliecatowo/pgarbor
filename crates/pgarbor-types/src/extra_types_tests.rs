use super::*;
use crate::context::IoConfig;

const MONEY: TypeId = TypeId::of(790);
const ACLITEM: TypeId = TypeId::of(1033);
const GTSVECTOR: TypeId = TypeId::of(3642);
const ANYELEMENT: TypeId = TypeId::of(2283);
const ANYARRAY: TypeId = TypeId::of(2277);

fn with_ctx<R>(f: impl FnOnce(&IoCtx) -> R) -> R {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    f(&ctx)
}

#[test]
fn tsvector_recv_refuses_a_negative_lexeme_count_as_an_internal_error() {
    // PG tsvector_recv: `invalid size of tsvector` is an elog, so SQLSTATE XX000.
    let neg = (-1i32).to_be_bytes();
    let e = with_ctx(|ctx| err_of(recv(ctx, TypeId::of(3614), &neg)));
    assert_eq!(e.sqlstate.code(), "XX000");
    assert_eq!(e.message, "invalid size of tsvector");
}

fn err_of<T: std::fmt::Debug>(r: Result<T>) -> PgError {
    match r {
        Ok(v) => panic!("expected an error, got {v:?}"),
        Err(e) => e,
    }
}

#[test]
fn bit_io_and_tuple_round_trip() {
    with_ctx(|ctx| {
        for (input, output, packed) in [
            ("b", "", vec![0, 0, 0, 0]),
            ("x0a0", "000010100000", vec![0, 0, 0, 12, 0x0a, 0]),
            ("000000011", "000000011", vec![0, 0, 0, 9, 1, 0x80]),
        ] {
            for oid in [oids::BIT, oids::VARBIT] {
                let ty = TypeId::of(oid);
                let datum = pg_io::input(ctx, ty, input).unwrap();
                assert_eq!(pg_io::output(ctx, ty, &datum).unwrap(), output);
                assert_eq!(pg_io::send(ctx, ty, &datum).unwrap(), packed);
                assert_eq!(pg_io::recv(ctx, ty, &packed).unwrap(), datum);

                let row = vec![Datum::Null, Datum::record(vec![datum])];
                let tuple = crate::tuple::encode_row(&row).unwrap();
                assert_eq!(tuple[0], 2);
                assert_eq!(crate::tuple::decode_row(&tuple).unwrap(), row);
                assert_eq!(crate::tuple::decode_columns(&tuple, &[0], 2).unwrap(), vec![Datum::Null; 2]);
            }
        }
        assert!(crate::tuple::decode_row(&[2, 1, 0x18, 3, 0x01]).is_err());
        assert!(crate::tuple::decode_columns(&[2, 1, 0x18, 3, 0x01], &[], 1).is_err());
        assert!(crate::tuple::decode_row(&[1, 1, 0x18, 3, 0x00]).is_err());
        assert_eq!(crate::tuple::decode_row(&[1, 1, 0]).unwrap(), vec![Datum::Null]);
    });
}

#[test]
fn bit_keys_match_comparison_across_prefixes_and_byte_boundaries() {
    use crate::keycodec::{KeyColumn, encode_key_vec};

    let ty = TypeId::of(oids::VARBIT);
    let env = registry::builtin_env();
    let values: Vec<_> = ["", "0", "00", "000000001", "00000001", "01", "1", "10"]
        .into_iter()
        .map(|text| bit_input(ty, text).unwrap())
        .collect();
    for desc in [false, true] {
        let column = KeyColumn { ty, desc, nulls_first: false, collation: 0 };
        let keys: Vec<_> = values.iter().map(|value| {
            encode_key_vec(env, std::slice::from_ref(&column), std::slice::from_ref(value)).unwrap()
        }).collect();
        for (items, keys) in values.windows(2).zip(keys.windows(2)) {
            assert!(crate::compare::cmp_datums(env, ty, &items[0], &items[1]).unwrap().is_lt());
            assert_eq!(keys[0] < keys[1], !desc);
        }
    }
}

#[test]
fn bit_width_and_operator_errors() {
    let fixed = TypeId::new(oids::BIT, 3);
    let varying = TypeId::new(oids::VARBIT, 3);
    let short = bit_input(TypeId::of(oids::BIT), "01").unwrap();
    assert_eq!(bit_input(fixed, "01").unwrap_err().sqlstate, SqlState(*b"22026"));
    assert_eq!(bit_input(varying, "x0").unwrap_err().sqlstate, SqlState::STRING_DATA_RIGHT_TRUNCATION);
    for invalid in ["b 0", "b0 ", "b2", "x 0", "x0 ", "xg"] {
        assert_eq!(bit_input(fixed, invalid).unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    }
    let padded = coerce_bits(fixed, short.clone(), true).unwrap();
    assert_eq!(bit_output(&padded).unwrap(), "010");
    let error = bit_combine(&[short, padded.clone()], "AND", |a, b| a & b).unwrap_err();
    assert_eq!(error.sqlstate, SqlState(*b"22026"));
    assert_eq!(error.message, "cannot AND bit strings of different sizes");
    assert_eq!(bit_output(&bit_shift(&[padded.clone(), Datum::Int4(-1)], 1).unwrap()).unwrap(), "001");
    assert_eq!(bit_output(&bit_shift(&[padded, Datum::Int4(i32::MIN)], -1).unwrap()).unwrap(), "000");
    let bits = |text: &str| bit_input(TypeId::of(oids::VARBIT), text).unwrap();
    assert_eq!(bit_position(&bits("00001010"), &bits("1010")).unwrap(), Datum::Int4(5));
    assert_eq!(bit_position(&bits("0000101"), &bits("1010")).unwrap(), Datum::Int4(0));
    assert_eq!(bit_position(&bits("00001010"), &bits("")).unwrap(), Datum::Int4(1));
    assert_eq!(bit_position(&bits(""), &bits("")).unwrap(), Datum::Int4(0));
    assert_eq!(bit_position(&bits(""), &bits("0")).unwrap(), Datum::Int4(0));
}

#[test]
fn money_input_accepts_symbol_grouping_and_plain_forms() {
    with_ctx(|ctx| {
        assert_eq!(pg_io::input(ctx, MONEY, "$1,234.56").unwrap(), Datum::Int8(123_456));
        assert_eq!(pg_io::input(ctx, MONEY, "1234.56").unwrap(), Datum::Int8(123_456));
        assert_eq!(pg_io::input(ctx, MONEY, "  $ 1,234.56  ").unwrap(), Datum::Int8(123_456));
    });
}

#[test]
fn money_negative_forms() {
    with_ctx(|ctx| {
        assert_eq!(pg_io::input(ctx, MONEY, "-$1").unwrap(), Datum::Int8(-100));
        assert_eq!(pg_io::input(ctx, MONEY, "(1.00)").unwrap(), Datum::Int8(-100));
        assert_eq!(pg_io::input(ctx, MONEY, "$-1.00").unwrap(), Datum::Int8(-100));
        assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(-100)).unwrap(), "-$1.00");
    });
}

#[test]
fn money_rounding_and_fraction_padding() {
    with_ctx(|ctx| {
        // One extra digit (>= 5) rounds the value away from zero when built negative.
        assert_eq!(pg_io::input(ctx, MONEY, "1.005").unwrap(), Datum::Int8(101));
        assert_eq!(pg_io::input(ctx, MONEY, "1.004").unwrap(), Datum::Int8(100));
        assert_eq!(pg_io::input(ctx, MONEY, "1.5").unwrap(), Datum::Int8(150));
        assert_eq!(pg_io::input(ctx, MONEY, "7").unwrap(), Datum::Int8(700));
    });
}

#[test]
fn money_output_grouping() {
    with_ctx(|ctx| {
        assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(123_456)).unwrap(), "$1,234.56");
        assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(0)).unwrap(), "$0.00");
        assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(100_000)).unwrap(), "$1,000.00");
        assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(5)).unwrap(), "$0.05");
        assert_eq!(
            pg_io::output(ctx, MONEY, &Datum::Int8(i64::MIN)).unwrap(),
            "-$92,233,720,368,547,758.08"
        );
    });
}

#[test]
fn money_roundtrip() {
    with_ctx(|ctx| {
        let d = pg_io::input(ctx, MONEY, "$1,234.56").unwrap();
        let text = pg_io::output(ctx, MONEY, &d).unwrap();
        assert_eq!(text, "$1,234.56");
        assert_eq!(pg_io::input(ctx, MONEY, &text).unwrap(), d);
    });
}

#[test]
fn money_input_errors() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::input(ctx, MONEY, "abc"));
        assert!(e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(e.message, "invalid input syntax for type money: \"abc\"");

        let e = err_of(pg_io::input(ctx, MONEY, "92233720368547758.08"));
        assert!(e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
        assert_eq!(e.message, "value \"92233720368547758.08\" is out of range for type money");
    });
}

#[test]
fn money_binary_roundtrip_and_errors() {
    with_ctx(|ctx| {
        let d = Datum::Int8(-123_456);
        let bytes = pg_io::send(ctx, MONEY, &d).unwrap();
        assert_eq!(bytes, (-123_456i64).to_be_bytes().to_vec());
        assert_eq!(pg_io::recv(ctx, MONEY, &bytes).unwrap(), d);

        let e = err_of(pg_io::recv(ctx, MONEY, &bytes[..7]));
        assert!(e.sqlstate == SqlState::PROTOCOL_VIOLATION);
        let mut long = bytes.clone();
        long.push(0);
        let e = err_of(pg_io::recv(ctx, MONEY, &long));
        assert!(e.sqlstate == SqlState::INVALID_BINARY_REPRESENTATION);
    });
}

#[test]
fn aclitem_passes_through_canonical_text() {
    with_ctx(|ctx| {
        assert_eq!(
            pg_io::input(ctx, ACLITEM, "alice=r*w/bob").unwrap(),
            Datum::Text("alice=r*w/bob".to_string())
        );
        assert_eq!(pg_io::output(ctx, ACLITEM, &Datum::Text("alice=r*w/bob".into())).unwrap(), "alice=r*w/bob");
        assert_eq!(pg_io::input(ctx, ACLITEM, "=r/postgres").unwrap(), Datum::Text("=r/postgres".into()));
        assert_eq!(pg_io::input(ctx, ACLITEM, "alice=/bob").unwrap(), Datum::Text("alice=/bob".into()));
    });
}

#[test]
fn aclitem_canonicalizes_privilege_order_and_keyword() {
    with_ctx(|ctx| {
        assert_eq!(pg_io::input(ctx, ACLITEM, "alice=wr/bob").unwrap(), Datum::Text("alice=rw/bob".into()));
        assert_eq!(pg_io::input(ctx, ACLITEM, "group staff=r/bob").unwrap(), Datum::Text("staff=r/bob".into()));
        assert_eq!(pg_io::input(ctx, ACLITEM, "alice=rr/bob").unwrap(), Datum::Text("alice=r/bob".into()));
    });
}

#[test]
fn aclitem_quotes_unsafe_names() {
    with_ctx(|ctx| {
        assert_eq!(pg_io::input(ctx, ACLITEM, "\"a\"\"b\"=r/x").unwrap(), Datum::Text("\"a\"\"b\"=r/x".into()));
        assert_eq!(pg_io::input(ctx, ACLITEM, "\"Bob Smith\"=r/x").unwrap(), Datum::Text("\"Bob Smith\"=r/x".into()));
    });
}

#[test]
fn aclitem_errors() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::input(ctx, ACLITEM, "alice=z/bob"));
        assert!(e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(e.message, "invalid mode character: must be one of \"arwdDxtXUCTcsAm\"");

        let e = err_of(pg_io::input(ctx, ACLITEM, "alice=r/bob x"));
        assert!(e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);

        let e = err_of(pg_io::input(ctx, ACLITEM, "alice=r/"));
        assert_eq!(e.message, "a name must follow the \"/\" sign");

        let e = err_of(pg_io::input(ctx, ACLITEM, "alice r/bob"));
        assert_eq!(e.message, "unrecognized key word: \"alice\"");

        let e = err_of(pg_io::input(ctx, ACLITEM, "group alice"));
        assert_eq!(e.message, "missing \"=\" sign");

        let e = err_of(pg_io::input(ctx, ACLITEM, "alice=r"));
        assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
    });
}

#[test]
fn aclitem_has_no_binary_functions() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::recv(ctx, ACLITEM, &[]));
        assert!(e.sqlstate == SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "no binary input function available for type aclitem");
        let e = err_of(pg_io::send(ctx, ACLITEM, &Datum::Text("alice=r/bob".into())));
        assert_eq!(e.message, "no binary output function available for type aclitem");
    });
}

#[test]
fn unsupported_types_keep_the_lease_error() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::input(ctx, GTSVECTOR, "x"));
        assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "type gtsvector is not supported by PGArbor yet");
        assert_eq!(e.detail.as_deref(), Some("pgarbor-unimplemented: TYP-42"));
    });
}

#[test]
fn pseudo_types_reject_io_with_pg_texts() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::input(ctx, ANYELEMENT, "x"));
        assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "cannot accept a value of type anyelement");

        let e = err_of(pg_io::output(ctx, ANYELEMENT, &Datum::Int4(1)));
        assert_eq!(e.message, "cannot display a value of type anyelement");

        let e = err_of(pg_io::recv(ctx, ANYARRAY, &[]));
        assert_eq!(e.message, "cannot accept a value of type anyarray");
    });
}

#[test]
fn pg_mcv_list_literal_input_is_rejected_like_pg() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::input(ctx, TypeId::of(5017), "\\x00"));
        assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "cannot accept a value of type pg_mcv_list");
    });
}

#[test]
fn anyarray_output_rejects_non_array_datum() {
    with_ctx(|ctx| {
        let e = err_of(pg_io::output(ctx, ANYARRAY, &Datum::Int4(1)));
        assert!(e.sqlstate == SqlState::INTERNAL_ERROR);
    });
}

mod huge_width_tests {
    use super::*;

    #[test]
    fn widths_out_of_range_and_negative_integers() {
        let make = |v: i32, w: i32| match bit_from_int(&[Datum::Int4(v), Datum::Int4(w)]) {
            Ok(Datum::Bits(b)) => bit_output(&Datum::Bits(b)).unwrap(),
            other => panic!("{other:?}"),
        };
        // PostgreSQL 18.6: "bit"(1, 2147483647) is B'1'.
        assert_eq!(make(1, i32::MAX), "1");
        assert_eq!(make(-2, 70), format!("{}0", "1".repeat(69)));
        assert_eq!(make(5, 12), "000000000101");
        let one = Datum::Bits(BitString::from_packed(1, vec![0x80]));
        let kept = coerce_bits(TypeId::new(oids::BIT, i32::MAX), one.clone(), true).unwrap();
        assert_eq!(kept, one);
    }
}
