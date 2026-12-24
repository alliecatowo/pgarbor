//! Statements whose words also spell other syntax. Expected values from PostgreSQL 18.6.
use crate::support::*;
use pgarbor::{Database, Session};

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("create");
    let mut s: Session = session(&db, "main");
    for (sql, expected) in cases {
        assert_eq!(seen(&mut s, sql), *expected, "{sql}");
    }
}

#[test]
fn a_field_or_column_may_be_named_like_a_clause() {
    check(&[
        ("SELECT t.unique enforced FROM (SELECT 1 AS \"unique\") AS t", "1"),
        ("SELECT JSON_ARRAY(t.returning FORMAT JSON)::text FROM (VALUES ('[1]'::text)) AS t(\"returning\")", "[[1]]"),
        ("SELECT JSON_ARRAY(SELECT t.returning FROM (VALUES (1)) AS t(\"returning\"))::text", "[1]"),
        ("SET TimeZone = 'UTC'", ""),
        ("SELECT (timestamp '2024-01-01 12:00:00' AT TIME ZONE local)::text FROM (VALUES ('Asia/Tokyo'::text)) AS t(local)",
         "2024-01-01 03:00:00+00"),
    ]);
}

#[test]
fn json_table_starts_a_parenthesized_join() {
    check(&[(
        "SELECT n::text || x::text FROM (JSON_TABLE('[1]', '$[*]' COLUMNS (n int PATH '$')) AS jt CROSS JOIN (VALUES (2)) AS v(x))",
        "12",
    )]);
}

#[test]
fn not_valid_inside_a_check_expression_stays_there() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(valid bool)");
    execute(&mut s, "ALTER TABLE t ADD CHECK (NOT valid NOT IN (true))");
    execute(&mut s, "ALTER TABLE t ADD CONSTRAINT c2 CHECK (valid) NOT VALID");
}

#[test]
fn a_typed_default_takes_the_common_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION g(a anycompatible, b anycompatible DEFAULT 1) RETURNS text LANGUAGE sql \
                     AS 'SELECT pg_typeof(b)::text'");
    assert_eq!(seen(&mut s, "SELECT g(1.5)"), "numeric");
}

#[test]
fn a_json_string_is_read_by_the_array_input_function() {
    check(&[
        ("SELECT a::text FROM json_to_record('{\"a\":\"{1,2}\"}') AS r(a int[])", "{1,2}"),
        ("SELECT a::text FROM jsonb_to_record('{\"a\":\"{1,2}\"}') AS r(a int[])", "{1,2}"),
        ("SELECT a::text FROM json_to_record('{\"a\":\"x\"}') AS r(a int[])", "22P02 malformed array literal: \"x\""),
    ]);
}

#[test]
fn an_inner_with_hides_the_recursive_name_from_a_data_change() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE dst(n int)");
    let shadowed = "WITH RECURSIVE x AS (INSERT INTO dst SELECT * FROM (WITH x AS (SELECT 1) SELECT * FROM x) s \
                    RETURNING n) SELECT n FROM x";
    assert_eq!(seen(&mut s, shadowed), "1");
    let own = "WITH RECURSIVE x AS (INSERT INTO dst SELECT * FROM x RETURNING n) SELECT n FROM x";
    assert!(seen(&mut s, own).starts_with("42P19 "), "{}", seen(&mut s, own));
}

#[test]
fn a_view_keeps_a_constant_that_spells_a_cycle_clause() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW v AS SELECT ' CYCLE x TO ''a''::text DEFAULT ''b''::text USING y' AS s");
    assert_eq!(seen(&mut s, "SELECT s FROM v"), " CYCLE x TO 'a'::text DEFAULT 'b'::text USING y");
}
