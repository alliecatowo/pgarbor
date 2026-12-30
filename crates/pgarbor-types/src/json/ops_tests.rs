use super::*;
use crate::array::Array;
use crate::context::{IoConfig, TestSession, TypeEnv};
use crate::datum::TypeId;
use crate::json::io::format_jsonb;
use crate::json::parse::parse_jsonb;
use crate::registry;

fn jb(s: &str) -> Datum {
    Datum::Jsonb(parse_jsonb(s).unwrap())
}

fn txt(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

fn tarr(items: &[&str]) -> Datum {
    let elems = items.iter().map(|s| Datum::Text(s.to_string())).collect();
    Datum::Array(Box::new(Array::from_vec(crate::oids::TEXT, elems)))
}

fn call(oid: Oid, args: &[Datum]) -> Result<Datum> {
    let env: &dyn TypeEnv = registry::builtin_env();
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
    crate::func::call(oid, args, &ctx)
}

/// Render a result datum as text for assertions.
fn out(d: Datum) -> String {
    match d {
        Datum::Null => "NULL".to_string(),
        Datum::Jsonb(j) => format_jsonb(&j).unwrap(),
        Datum::Json(s) | Datum::Text(s) => s,
        Datum::Bool(b) => b.to_string(),
        Datum::Int4(v) => v.to_string(),
        Datum::Int8(v) => v.to_string(),
        other => format!("{other:?}"),
    }
}

fn cmp_str(a: &str, b: &str) -> Ordering {
    compare_jsonb(&parse_jsonb(a).unwrap(), &parse_jsonb(b).unwrap()).unwrap()
}

#[test]
fn subscripts_and_paths() {
    assert_eq!(out(call(3215, &[jb("[1,2,3]"), Datum::Int4(-1)]).unwrap()), "3");
    assert_eq!(out(call(3216, &[jb("[1,2,3]"), Datum::Int4(-4)]).unwrap()), "NULL");
    assert_eq!(out(call(3215, &[jb("3"), Datum::Int4(0)]).unwrap()), "3");
    assert_eq!(out(call(3217, &[jb("{\"a\":[1,2]}"), tarr(&["a", "0"])]).unwrap()), "1");
    assert_eq!(out(call(3940, &[jb("{\"a\":[1,2]}"), tarr(&["a", "0"])]).unwrap()), "1");
    assert_eq!(out(call(3214, &[jb("{\"a\":null}"), txt("a")]).unwrap()), "NULL");
    assert_eq!(out(call(3478, &[jb("{\"a\":null}"), txt("a")]).unwrap()), "null");
}

#[test]
fn json_text_navigation() {
    let doc = Datum::Json("{\"a\": [1, 2]}".to_string());
    assert_eq!(out(call(3947, &[doc.clone(), txt("a")]).unwrap()), "[1, 2]");
    assert_eq!(out(call(3950, &[Datum::Json("[1, \"x\\n\"]".to_string()), Datum::Int4(1)]).unwrap()), "x\n");
    assert_eq!(out(call(3953, &[doc, tarr(&["a", "1"])]).unwrap()), "2");
}

#[test]
fn concat_and_delete() {
    assert_eq!(out(call(3301, &[jb("[1]"), jb("2")]).unwrap()), "[1, 2]");
    assert_eq!(out(call(3301, &[jb("{\"a\":1}"), jb("{\"a\":2,\"b\":3}")]).unwrap()), "{\"a\": 2, \"b\": 3}");
    assert_eq!(out(call(3302, &[jb("{\"a\":1,\"b\":2}"), txt("a")]).unwrap()), "{\"b\": 2}");
    assert_eq!(out(call(3303, &[jb("[1,2,3]"), Datum::Int4(-1)]).unwrap()), "[1, 2]");
    assert_eq!(out(call(3304, &[jb("{\"a\":{\"b\":1}}"), tarr(&["a", "b"])]).unwrap()), "{\"a\": {}}");
    assert!(call(3303, &[jb("{\"a\":1}"), Datum::Int4(0)]).is_err());
}

#[test]
fn ordering_quirks() {
    assert_eq!(cmp_str("[]", "null"), Ordering::Less);
    assert_eq!(cmp_str("[1,2]", "[3]"), Ordering::Greater);
    assert_eq!(cmp_str("{\"b\":1}", "{\"aa\":1}"), Ordering::Greater);
    assert_eq!(cmp_str("false", "true"), Ordering::Less);
}

#[test]
fn containment_and_exists() {
    assert!(jsonb_contains(&parse_jsonb("[1,2]").unwrap(), &parse_jsonb("1").unwrap()).unwrap());
    assert!(!jsonb_contains(&parse_jsonb("1").unwrap(), &parse_jsonb("[1]").unwrap()).unwrap());
    assert!(jsonb_contains(
        &parse_jsonb("{\"a\":{\"b\":1,\"c\":2}}").unwrap(),
        &parse_jsonb("{\"a\":{\"b\":1}}").unwrap()
    )
    .unwrap());
    assert_eq!(out(call(4047, &[jb("\"foo\""), txt("foo")]).unwrap()), "true");
    assert_eq!(out(call(4048, &[jb("{\"a\":1}"), tarr(&["x", "a"])]).unwrap()), "true");
    assert_eq!(out(call(4049, &[jb("{\"a\":1}"), tarr(&["a", "x"])]).unwrap()), "false");
}

#[test]
fn hash_of_empty_container_is_zero() {
    assert_eq!(out(call(4045, &[jb("{}")]).unwrap()), "0");
    assert_eq!(out(call(3416, &[jb("[]"), Datum::Int8(7)]).unwrap()), "7");
}
