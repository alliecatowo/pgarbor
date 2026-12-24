//! The JSON builders call a type's cast function to `json`, at any depth of arrays and composites,
//! and check EXECUTE on it when they call it. Values from PostgreSQL 18.7.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn json_text(s: &mut pgarbor::Session, sql: &str) -> String {
    match rows(s, sql).swap_remove(0).swap_remove(0) {
        Datum::Json(text) => text,
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn json_builders_call_user_casts_to_json() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS ENUM ('a')");
    execute(&mut s, "CREATE FUNCTION ej(e) RETURNS json LANGUAGE sql AS $$SELECT json_build_object('v', $1::text)$$");
    execute(&mut s, "CREATE CAST (e AS json) WITH FUNCTION ej(e)");
    execute(&mut s, "CREATE TYPE c AS (x e, y int)");
    for (sql, expected) in [
        ("SELECT to_json('a'::e)", r#"{"v" : "a"}"#),
        ("SELECT to_json(ARRAY['a', NULL]::e[])", r#"[{"v" : "a"},null]"#),
        ("SELECT row_to_json(ROW('a', 1)::c)", r#"{"x":{"v" : "a"},"y":1}"#),
        ("SELECT to_json(ROW(ROW('a'::e)))", r#"{"f1":{"f1":{"v" : "a"}}}"#),
        ("SELECT json_build_array('a'::e, NULL::e)", r#"[{"v" : "a"}, null]"#),
        ("SELECT json_agg(v) FROM (VALUES ('a'::e)) t(v)", r#"[{"v" : "a"}]"#),
        ("SELECT json_agg(v) OVER () FROM (VALUES ('a'::e)) t(v)", r#"[{"v" : "a"}]"#),
        ("SELECT json_object_agg('k', 'a'::e)", r#"{ "k" : {"v" : "a"} }"#),
        ("SELECT json_array('a'::e)", r#"[{"v" : "a"}]"#),
        ("SELECT json_scalar('a'::e)", r#"{"v" : "a"}"#),
        ("SELECT json('a'::e)", r#"{"v" : "a"}"#),
    ] {
        assert_eq!(json_text(&mut s, sql), expected, "{sql}");
    }
    execute(&mut s, "REVOKE EXECUTE ON FUNCTION ej(e) FROM PUBLIC");
    execute(&mut s, "CREATE ROLE p24casts_json");
    execute(&mut s, "SET ROLE p24casts_json");
    let err = s.simple_query("SELECT to_json('a'::e)").unwrap_err();
    assert!(err.to_string().contains("permission denied for function ej"), "{err}");
    assert_eq!(json_text(&mut s, "SELECT json_build_array(NULL::e)"), "[null]");
}
