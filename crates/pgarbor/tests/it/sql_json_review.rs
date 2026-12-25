use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn sql_json_call_accepts_materialized_as_an_alias() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = r#"SELECT JSON_VALUE('{"n":7}', '$.n' RETURNING int) AS materialized"#;
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(7)]]);
}

#[test]
fn object_format_json_casts_the_whole_value_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT JSON_OBJECT('k' VALUE CASE WHEN value IS NOT NULL THEN '1' ELSE '2' END FORMAT JSON)::text, \
        JSON_OBJECT('k': CASE WHEN value IS NOT NULL THEN '1' ELSE '2' END FORMAT JSON, \
        'x' VALUE CASE WHEN value IS NOT NULL THEN '3' ELSE '4' END FORMAT JSON)::text \
        FROM (VALUES (1), (NULL)) AS t(value)";
    assert_eq!(rows(&mut s, sql), vec![
        vec![Datum::text(r#"{"k" : 1}"#), Datum::text(r#"{"k" : 1, "x" : 3}"#)],
        vec![Datum::text(r#"{"k" : 2}"#), Datum::text(r#"{"k" : 2, "x" : 4}"#)],
    ]);
    let sql = "SELECT JSON_OBJECTAGG('k' VALUE CASE WHEN value IS NOT NULL THEN '1' ELSE '2' END FORMAT JSON)::text \
        FROM (VALUES(1)) t(value)";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text(r#"{ "k" : 1 }"#)]]);
}

#[test]
fn json_array_subquery_with_no_rows_returns_sql_null() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT JSON_ARRAY(SELECT ARRAY[1] WHERE false)::text, \
        JSON_ARRAY(SELECT ARRAY[1] WHERE false RETURNING bytea) IS NULL";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Null, Datum::Bool(true)]]);
}

#[test]
fn nested_json_array_uses_the_builtin_aggregate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION json_agg_strict(int[]) RETURNS json LANGUAGE sql AS 'SELECT ''42''::json'");
    execute(&mut s, "SET search_path = public, pg_catalog");
    let sql = "SELECT JSON_ARRAY(SELECT ARRAY[n] FROM (VALUES (1),(2)) t(n))::text";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text("[[1], \n [2]]")]]);
}

#[test]
fn object_format_json_accepts_value_in_the_key_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for key in ["('prefix' || value) VALUE", "'prefix' || value :", "CASE WHEN value IS NOT NULL THEN 'prefixx' ELSE 'j' END VALUE"] {
        let sql = format!("SELECT JSON_OBJECT({key} '1' FORMAT JSON)::text FROM (VALUES ('x')) AS t(value)");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text(r#"{"prefixx" : 1}"#)]]);
    }
}

#[test]
fn nested_json_array_query_is_bound_and_executed_once_per_level() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT JSON_ARRAY(SELECT JSON_ARRAY(SELECT JSON_ARRAY(SELECT 1)))::text,
        JSON_ARRAY(SELECT ARRAY[1] UNION ALL SELECT ARRAY[2,3])::text";
    assert_eq!(rows(&mut s, sql), vec![vec![
        Datum::text("[[[1]]]"), Datum::text("[[1], \n [2,3]]"),
    ]]);
}

#[test]
fn object_key_and_value_are_separate_comparison_operands() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT JSON_OBJECT(1 = 1 : 2 = 2)::text, JSON_OBJECTAGG(1 = 1 : 2 = 2)::text";
    assert_eq!(rows(&mut s, sql), vec![vec![
        Datum::text(r#"{"true" : true}"#), Datum::text(r#"{ "true" : true }"#),
    ]]);
}
