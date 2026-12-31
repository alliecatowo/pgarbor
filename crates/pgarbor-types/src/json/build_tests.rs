use super::*;
use super::build_construct::{json_build_object_fn, kv_json_text, kv_pairs};
use super::build_mutate::{jsonb_insert_core, jsonb_set_core};
use crate::context::{IoConfig, TestSession};
use crate::numeric::io::parse_numeric;
use crate::registry::builtin_env;

fn with_ctx<R>(tys: &[TypeId], f: impl FnOnce(&FuncCtx) -> R) -> R {
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: tys,
        result_type: TypeId::UNKNOWN,
        collation: 0,
    };
    f(&ctx)
}

fn text(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

#[test]
fn absent_on_null_drops_a_null_keyed_pair_only_for_plain_json() {
    let call = |unique, jsonb| {
        with_ctx(&[TypeId::TEXT, TypeId::TEXT], |ctx| {
            sql_json_constructor(
                &[Datum::Null, Datum::Null],
                ctx,
                JsonCtorOptions { object: true, absent: true, unique, jsonb },
            )
        })
    };
    assert_eq!(call(false, false).expect("dropped pair"), Datum::Json("{}".to_string()));
    assert_eq!(call(true, false).expect_err("unique keys").sqlstate.code(), "22004");
    assert_eq!(call(false, true).expect_err("jsonb").sqlstate.code(), "22023");
}

#[test]
fn to_jsonb_numeric_keeps_scale() {
    let n = parse_numeric("1.50").expect("numeric");
    let got = with_ctx(&[TypeId::NUMERIC], |ctx| {
        datum_to_jsonb(&Datum::Numeric(n.clone()), TypeId::NUMERIC, ctx)
    })
    .expect("to_jsonb");
    assert_eq!(got, Jsonb::Number(n));
}

#[test]
fn nan_float_is_a_string() {
    let got = with_ctx(&[TypeId::FLOAT8], |ctx| datum_to_jsonb(&Datum::Float8(f64::NAN), TypeId::FLOAT8, ctx))
        .expect("to_jsonb");
    assert_eq!(got, Jsonb::String("NaN".to_string()));
}

#[test]
fn timestamptz_xsd_format() {
    // 2024-01-01 00:00:00 UTC is 757382400 s after 2000-01-01.
    let ts = 757_382_400_i64 * 1_000_000;
    let got = with_ctx(&[TypeId::TIMESTAMPTZ], |ctx| {
        datum_to_jsonb(&Datum::TimestampTz(ts), TypeId::TIMESTAMPTZ, ctx)
    })
    .expect("to_jsonb");
    assert_eq!(got, Jsonb::String("2024-01-01T00:00:00+00:00".to_string()));
}

#[test]
fn to_json_anonymous_row_has_no_spaces() {
    let row = Datum::record(vec![Datum::Int4(1), text("a")]);
    let got = with_ctx(&[TypeId::RECORD], |ctx| datum_to_json_text(&row, TypeId::RECORD, ctx)).expect("to_json");
    assert_eq!(got, "{\"f1\":1,\"f2\":\"a\"}");
}

#[test]
fn json_build_object_spacing_and_null() {
    let args = [text("a"), Datum::Int4(1), text("b"), Datum::Null];
    let tys = [TypeId::TEXT, TypeId::INT4, TypeId::TEXT, TypeId::UNKNOWN];
    let got = with_ctx(&tys, |ctx| json_build_object_fn(&args, ctx)).expect("json_build_object");
    assert_eq!(got, Datum::Json("{\"a\" : 1, \"b\" : null}".to_string()));
}

#[test]
fn json_build_object_odd_args_is_22023() {
    let args = [text("a")];
    let tys = [TypeId::TEXT];
    let err = with_ctx(&tys, |ctx| json_build_object_fn(&args, ctx)).expect_err("error");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn jsonb_set_element_builds_and_pads_containers() {
    let one = Jsonb::String("x".into());
    let empty_object = Jsonb::Object(Vec::new());
    let got = jsonb_set_element(crate::text::encoding::UTF8, None, &["2".into()], true, &one).unwrap();
    assert_eq!(got, Jsonb::Array(vec![Jsonb::Null, Jsonb::Null, one.clone()]));
    let got = jsonb_set_element(crate::text::encoding::UTF8, Some(&empty_object), &["a".into(), "1".into()], false, &one).unwrap();
    let inner = Jsonb::Array(vec![Jsonb::Null, one.clone()]);
    assert_eq!(got, Jsonb::Object(vec![("a".to_string(), inner)]));
    let err = jsonb_set_element(crate::text::encoding::UTF8, Some(&one), &["a".into()], false, &one).unwrap_err();
    assert_eq!(err.message, "cannot replace existing key");
}

#[test]
fn jsonb_set_adds_missing_last_key() {
    let target = Jsonb::Object(vec![("a".to_string(), Jsonb::Number(parse_numeric("1").expect("n")))]);
    let path = Array::from_vec(oids::TEXT, vec![text("b")]);
    let newval = Jsonb::Number(parse_numeric("2").expect("n"));
    let got = jsonb_set_core(crate::text::encoding::UTF8, &target, &path, &newval, true).expect("jsonb_set");
    assert_eq!(
        got,
        Jsonb::Object(vec![
            ("a".to_string(), Jsonb::Number(parse_numeric("1").expect("n"))),
            ("b".to_string(), Jsonb::Number(parse_numeric("2").expect("n"))),
        ])
    );
}

#[test]
fn jsonb_insert_before_index_zero() {
    let target = Jsonb::Array(vec![
        Jsonb::Number(parse_numeric("1").expect("n")),
        Jsonb::Number(parse_numeric("2").expect("n")),
    ]);
    let path = Array::from_vec(oids::TEXT, vec![text("0")]);
    let newval = Jsonb::Number(parse_numeric("0").expect("n"));
    let got = jsonb_insert_core(crate::text::encoding::UTF8, &target, &path, &newval, false).expect("jsonb_insert");
    assert_eq!(
        got,
        Jsonb::Array(vec![
            Jsonb::Number(parse_numeric("0").expect("n")),
            Jsonb::Number(parse_numeric("1").expect("n")),
            Jsonb::Number(parse_numeric("2").expect("n")),
        ])
    );
}

#[test]
fn jsonb_string_to_int_is_22023() {
    let j = Datum::Jsonb(Jsonb::String("x".to_string()));
    let err = with_ctx(&[TypeId::JSONB], |ctx| jsonb_int4_fn(std::slice::from_ref(&j), ctx)).expect_err("error");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(err.message, "cannot cast jsonb string to type integer");
}

#[test]
fn json_object_text_array_pairs() {
    let arr = Array::from_vec(oids::TEXT, vec![text("a"), text("1"), text("b"), text("2")]);
    let pairs = kv_pairs(&arr).expect("pairs");
    assert_eq!(kv_json_text(&pairs).expect("text"), "{\"a\" : \"1\", \"b\" : \"2\"}");
}
