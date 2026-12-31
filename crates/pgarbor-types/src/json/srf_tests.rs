use super::*;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::oids;
use crate::registry::builtin_env;

fn with_ctx<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::RECORD,
        collation: 0,
    };
    f(&ctx)
}

fn collect(r: Result<SetIter>) -> Result<Vec<Datum>> {
    r.and_then(|it| it.collect::<Result<Vec<Datum>>>())
}

fn show(d: &Datum) -> String {
    match d {
        Datum::Null => "NULL".to_string(),
        Datum::Text(s) | Datum::Json(s) => s.clone(),
        Datum::Jsonb(j) => format_jsonb(j).unwrap_or_else(|e| e.into_inner().message),
        Datum::Record(v) => format!("({})", v.iter().map(show).collect::<Vec<_>>().join(",")),
        other => format!("{other:?}"),
    }
}

fn shown(r: Result<Vec<Datum>>) -> Vec<String> {
    r.expect("set function should succeed").iter().map(show).collect()
}

fn jsonv(s: &str) -> Datum {
    Datum::Json(s.to_string())
}

fn jb(s: &str) -> Datum {
    Datum::Jsonb(parse_jsonb(s).expect("valid jsonb literal"))
}

#[test]
fn a_top_level_json_string_is_not_an_array_text() {
    // PG `json_populate_type`: JSON_QUERY ... KEEP QUOTES into int[] reads the string structurally.
    with_ctx(|ctx| {
        let int_array = TypeId::of(oids::INT4_ARRAY);
        let e = populate_value(ctx, int_array, "\"{1,2,3}\"").unwrap_err();
        assert_eq!(e.message, "expected JSON array");
    });
}

#[test]
fn json_arrays_must_have_matching_dimensions() {
    with_ctx(|ctx| {
        let int_array = TypeId::of(oids::INT4_ARRAY);
        let fail = |json| {
            let e = populate_value(ctx, int_array, json).unwrap_err().into_inner();
            (e.message, e.hint)
        };
        assert_eq!(fail("[[1],2]"), ("expected JSON array".into(), Some("See the array element [1].".into())));
        assert_eq!(fail("[[1],[2,3]]").0, "malformed JSON array");
        let empty = populate_value(ctx, int_array, "[[],[]]").expect("no elements");
        assert_eq!(empty, populate_value(ctx, int_array, "[]").expect("no elements"));
    });
}

#[test]
fn jsonb_each_acceptance() {
    let rows = with_ctx(|c| collect(jsonb_each(&[jb(r#"{"a":1,"b":[2]}"#)], c)));
    assert_eq!(shown(rows), vec!["(a,1)", "(b,[2])"]);
}

#[test]
fn json_each_keeps_raw_text_and_duplicates() {
    let rows = with_ctx(|c| collect(json_each(&[jsonv(r#"{"b": 1, "a" :  [2, 3], "a": "x"}"#)], c)));
    assert_eq!(shown(rows), vec!["(b,1)", "(a,[2, 3])", "(a,\"x\")"]);
}

#[test]
fn json_each_text_nulls_and_unescape() {
    let rows = with_ctx(|c| collect(json_each_text(&[jsonv(r#"{"n":null,"s":"xA"}"#)], c)));
    assert_eq!(shown(rows), vec!["(n,NULL)", "(s,xA)"]);
}

#[test]
fn json_each_scalar_is_22023() {
    let err = with_ctx(|c| collect(json_each(&[jsonv("1")], c))).unwrap_err();
    assert_eq!(err.message, "cannot deconstruct a scalar");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn jsonb_each_array_message() {
    let err = with_ctx(|c| collect(jsonb_each(&[jb("[1]")], c))).unwrap_err();
    assert_eq!(err.message, "cannot call jsonb_each on a non-object");
}

#[test]
fn array_elements_text_acceptance() {
    let rows = with_ctx(|c| collect(json_array_elements_text(&[jsonv(r#"["a",null]"#)], c)));
    assert_eq!(shown(rows), vec!["a", "NULL"]);
}

#[test]
fn jsonb_array_elements_text_canonical() {
    let rows = with_ctx(|c| collect(jsonb_array_elements_text(&[jb(r#"["x",[1,2]]"#)], c)));
    assert_eq!(shown(rows), vec!["x", "[1, 2]"]);
}

#[test]
fn array_elements_wrong_kind_messages() {
    let e1 = with_ctx(|c| collect(json_array_elements(&[jsonv("1")], c))).unwrap_err();
    assert_eq!(e1.message, "cannot call json_array_elements on a scalar");
    let e2 = with_ctx(|c| collect(json_array_elements(&[jsonv("{}")], c))).unwrap_err();
    assert_eq!(e2.message, "cannot call json_array_elements on a non-array");
    let e3 = with_ctx(|c| collect(jsonb_array_elements(&[jb("{}")], c))).unwrap_err();
    assert_eq!(e3.message, "cannot extract elements from an object");
}

#[test]
fn object_keys_keeps_duplicates_for_json() {
    let rows = with_ctx(|c| collect(json_object_keys(&[jsonv(r#"{"a":1,"a":2}"#)], c)));
    assert_eq!(shown(rows), vec!["a", "a"]);
}

#[test]
fn object_keys_wrong_kind_messages() {
    let e = with_ctx(|c| collect(json_object_keys(&[jsonv("[1]")], c))).unwrap_err();
    assert_eq!(e.message, "cannot call json_object_keys on an array");
    let e = with_ctx(|c| collect(jsonb_object_keys(&[jb("[1]")], c))).unwrap_err();
    assert_eq!(e.message, "cannot call jsonb_object_keys on an array");
}

#[test]
fn unicode_nul_is_rejected() {
    let err = with_ctx(|c| collect(json_each_text(&[jsonv(r#"{"s":"\u0000"}"#)], c))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::UNTRANSLATABLE_CHARACTER);
    assert_eq!(err.message, "unsupported Unicode escape sequence");
}

#[test]
fn surrogate_pairs_decode() {
    assert_eq!(decode_json_string(r"😀").unwrap(), "\u{1F600}");
}
