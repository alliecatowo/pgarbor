mod support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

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
