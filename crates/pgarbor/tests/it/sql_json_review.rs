use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows};

#[test]
fn sql_json_call_accepts_materialized_as_an_alias() {
    let (_db, mut s) = crate::support::open_main();
    let sql = r#"SELECT JSON_VALUE('{"n":7}', '$.n' RETURNING int) AS materialized"#;
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(7)]]);
}

#[test]
fn object_format_json_casts_the_whole_value_expression() {
    let (_db, mut s) = crate::support::open_main();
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
    let (_db, mut s) = crate::support::open_main();
    let sql = "SELECT JSON_ARRAY(SELECT ARRAY[1] WHERE false)::text, \
        JSON_ARRAY(SELECT ARRAY[1] WHERE false RETURNING bytea) IS NULL";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Null, Datum::Bool(true)]]);
}

#[test]
fn nested_json_array_uses_the_builtin_aggregate() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE FUNCTION json_agg_strict(int[]) RETURNS json LANGUAGE sql AS 'SELECT ''42''::json'");
    execute(&mut s, "SET search_path = public, pg_catalog");
    let sql = "SELECT JSON_ARRAY(SELECT ARRAY[n] FROM (VALUES (1),(2)) t(n))::text";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text("[[1], \n [2]]")]]);
}

#[test]
fn object_format_json_accepts_value_in_the_key_expression() {
    let (_db, mut s) = crate::support::open_main();
    for key in ["('prefix' || value) VALUE", "'prefix' || value :", "CASE WHEN value IS NOT NULL THEN 'prefixx' ELSE 'j' END VALUE"] {
        let sql = format!("SELECT JSON_OBJECT({key} '1' FORMAT JSON)::text FROM (VALUES ('x')) AS t(value)");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text(r#"{"prefixx" : 1}"#)]]);
    }
}

#[test]
fn nested_json_array_query_is_bound_and_executed_once_per_level() {
    let (_db, mut s) = crate::support::open_main();
    let sql = "SELECT JSON_ARRAY(SELECT JSON_ARRAY(SELECT JSON_ARRAY(SELECT 1)))::text,
        JSON_ARRAY(SELECT ARRAY[1] UNION ALL SELECT ARRAY[2,3])::text";
    assert_eq!(rows(&mut s, sql), vec![vec![
        Datum::text("[[[1]]]"), Datum::text("[[1], \n [2,3]]"),
    ]]);
}

#[test]
fn object_key_and_value_are_separate_comparison_operands() {
    let (_db, mut s) = crate::support::open_main();
    let sql = "SELECT JSON_OBJECT(1 = 1 : 2 = 2)::text, JSON_OBJECTAGG(1 = 1 : 2 = 2)::text";
    assert_eq!(rows(&mut s, sql), vec![vec![
        Datum::text(r#"{"true" : true}"#), Datum::text(r#"{ "true" : true }"#),
    ]]);
}

#[test]
fn zero_etl_file_scan_reads_csv_jsonl_and_parquet_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    let csv_path = dir.path().join("people.csv");
    std::fs::write(
        &csv_path,
        "id,name,note\r\n1,\"Alice, A.\",\"line1\r\nline2\"\r\n2,\"Bob \"\"B\"\"\",ok\n",
    )
    .expect("write csv");

    let jsonl_path = dir.path().join("events.jsonl");
    std::fs::write(
        &jsonl_path,
        "\n{\"id\": 1, \"kind\": \"click\"}\n  \n{\"id\": 2, \"kind\": \"buy\", \"amount\": 42}\n",
    )
    .expect("write jsonl");

    let bad_jsonl_path = dir.path().join("bad.jsonl");
    std::fs::write(&bad_jsonl_path, "{\"ok\": true}\n{bad}\n").expect("write bad jsonl");

    let parquet_path = dir.path().join("sample.parquet");
    let footer = b"meta-bytes";
    let mut pq = Vec::new();
    pq.extend_from_slice(b"PAR1");
    pq.extend_from_slice(b"payload");
    pq.extend_from_slice(footer);
    pq.extend_from_slice(&(footer.len() as u32).to_le_bytes());
    pq.extend_from_slice(b"PAR1");
    std::fs::write(&parquet_path, &pq).expect("write parquet");

    let bad_parquet_path = dir.path().join("bad.parquet");
    std::fs::write(&bad_parquet_path, b"NOPE1234NOPE").expect("write bad parquet");

    let esc = |p: &std::path::Path| p.to_string_lossy().replace('\'', "''");
    let (_db, mut s) = crate::support::open_main();

    let csv_rows = rows(
        &mut s,
        &format!(
            "SELECT r->>'id', r->>'name', r->>'note' FROM pgarbor_read_csv('{}') AS r",
            esc(&csv_path)
        ),
    );
    assert_eq!(
        csv_rows,
        vec![
            vec![Datum::text("1"), Datum::text("Alice, A."), Datum::text("line1\r\nline2")],
            vec![Datum::text("2"), Datum::text("Bob \"B\""), Datum::text("ok")],
        ]
    );

    let jsonl_rows = rows(
        &mut s,
        &format!(
            "SELECT (r->>'id')::int, r->>'kind', (r->>'amount')::int FROM pgarbor_read_jsonl('{}') AS r",
            esc(&jsonl_path)
        ),
    );
    assert_eq!(
        jsonl_rows,
        vec![
            vec![Datum::Int4(1), Datum::text("click"), Datum::Null],
            vec![Datum::Int4(2), Datum::text("buy"), Datum::Int4(42)],
        ]
    );

    let pq_schema = rows(
        &mut s,
        &format!(
            "SELECT s->>'format', (s->>'valid_magic')::bool, (s->>'footer_bytes')::int, (s->>'bytes')::int \
             FROM (SELECT pgarbor_file_schema('{}') AS s) t",
            esc(&parquet_path)
        ),
    );
    assert_eq!(
        pq_schema,
        vec![vec![
            Datum::text("parquet"),
            Datum::Bool(true),
            Datum::Int4(footer.len() as i32),
            Datum::Int4(pq.len() as i32),
        ]]
    );

    let csv_schema = rows(
        &mut s,
        &format!(
            "SELECT s->>'format', (s->>'row_count')::int, jsonb_array_length(s->'columns') \
             FROM (SELECT pgarbor_file_schema('{}') AS s) t",
            esc(&csv_path)
        ),
    );
    assert_eq!(csv_schema, vec![vec![Datum::text("csv"), Datum::Int4(2), Datum::Int4(3)]]);

    let jsonl_schema = rows(
        &mut s,
        &format!(
            "SELECT s->>'format', (s->>'row_count')::int, jsonb_array_length(s->'columns') \
             FROM (SELECT pgarbor_file_schema('{}') AS s) t",
            esc(&jsonl_path)
        ),
    );
    assert_eq!(jsonl_schema, vec![vec![Datum::text("jsonl"), Datum::Int4(2), Datum::Int4(3)]]);

    // Strict NULL handling.
    assert_eq!(rows(&mut s, "SELECT pgarbor_file_schema(NULL)"), vec![vec![Datum::Null]]);
    assert!(rows(&mut s, "SELECT * FROM pgarbor_read_csv(NULL)").is_empty());
    assert!(rows(&mut s, "SELECT * FROM pgarbor_read_jsonl(NULL)").is_empty());

    // Error handling: malformed JSONL reports line number; bad Parquet returns 22023.
    let err = s.simple_query(&format!("SELECT * FROM pgarbor_read_jsonl('{}')", esc(&bad_jsonl_path))).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P02");
    assert!(err.message.contains("line 2"), "got: {}", err.message);

    let err = s.simple_query(&format!("SELECT pgarbor_file_schema('{}')", esc(&bad_parquet_path))).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22023");

    // Non-superuser without pg_read_server_files is rejected with 42501.
    execute(&mut s, "CREATE ROLE reader_plain");
    execute(&mut s, "SET ROLE reader_plain");
    let err = s.simple_query(&format!("SELECT * FROM pgarbor_read_csv('{}')", esc(&csv_path))).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501");
    let err = s.simple_query(&format!("SELECT pgarbor_file_schema('{}')", esc(&parquet_path))).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501");
}
