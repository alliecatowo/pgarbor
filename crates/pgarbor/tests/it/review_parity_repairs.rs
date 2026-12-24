//! Review findings on the parity change; the expected values are PostgreSQL 18.6's.

use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

fn ints(values: &[i32]) -> Vec<Datum> {
    values.iter().map(|v| Datum::Int4(*v)).collect()
}

fn refused(s: &mut pgarbor::Session, sql: &str, sqlstate: &[u8; 5], message: &str) -> pgarbor_common::PgError {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((&error.sqlstate.0, error.message.as_str()), (sqlstate, message), "{sql}");
    error
}

#[test]
fn a_column_of_a_view_keeps_its_dependency_on_its_type() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS ENUM ('a')");
    execute(&mut s, "CREATE VIEW v AS SELECT 'a'::e AS c");
    let sql = "SELECT pg_describe_object(classid, objid, objsubid) FROM pg_depend \
               WHERE refobjid = 'e'::regtype AND deptype = 'n' AND classid <> 'pg_type'::regclass ORDER BY 1";
    assert_eq!(rows(&mut s, sql), vec![vec![text("column c of view v")], vec![text("rule _RETURN on view v")]]);
}

#[test]
fn a_tablespace_with_a_moved_information_schema_table_is_not_empty() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "SET allow_in_place_tablespaces = on");
    execute(&mut s, "CREATE TABLESPACE ts LOCATION ''");
    execute(&mut s, "ALTER TABLE information_schema.sql_sizing SET TABLESPACE ts");
    refused(&mut s, "DROP TABLESPACE ts", b"55000", "tablespace \"ts\" is not empty");
    execute(&mut s, "ALTER TABLE information_schema.sql_sizing SET TABLESPACE pg_default");
    execute(&mut s, "DROP TABLESPACE ts");
}

#[test]
fn a_table_column_address_names_system_and_sequence_columns() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int)");
    execute(&mut s, "CREATE SEQUENCE sq");
    for (relation, column, subid) in [("t", "ctid", -1), ("sq", "last_value", 1), ("sq", "is_called", 3), ("sq", "ctid", -1)] {
        let sql = format!(
            "SELECT objid = '{relation}'::regclass, objsubid FROM pg_get_object_address('table column', '{{public,{relation},{column}}}', '{{}}')"
        );
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Bool(true), Datum::Int4(subid)]], "{column}");
    }
    let sql = "SELECT * FROM pg_get_object_address('table column', '{public,t,nope}', '{}')";
    refused(&mut s, sql, b"42703", "column \"nope\" of relation \"public.t\" does not exist");
}

#[test]
fn a_view_over_a_using_join_reads_back_after_the_key_is_renamed() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE a(k int, x int)",
        "CREATE TABLE b(k int, y int)",
        "INSERT INTO a VALUES (1, 2)",
        "INSERT INTO b VALUES (1, 3)",
        "CREATE VIEW v AS SELECT * FROM a JOIN b USING (k)",
        "ALTER TABLE a RENAME COLUMN k TO k2",
        "ALTER TABLE a ADD COLUMN k int DEFAULT 9",
        "CREATE TABLE a2(k int, x int, spare int)",
        "INSERT INTO a2 VALUES (1, 2, 0)",
        "CREATE VIEW v2 AS SELECT k, a2.x, b.y FROM a2 JOIN b USING (k)",
        "ALTER TABLE a2 RENAME COLUMN k TO k2",
        "ALTER TABLE a2 DROP COLUMN spare",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT * FROM v"), vec![ints(&[1, 2, 3])]);
    assert_eq!(rows(&mut s, "SELECT * FROM v2"), vec![ints(&[1, 2, 3])]);
    let shown = rows(&mut s, "SELECT pg_get_viewdef('v'), pg_get_viewdef('v2')");
    assert!(matches!(&shown[0][0], Datum::Text(def) if def.contains("a a(k, x, k_1)")), "{shown:?}");
    assert!(matches!(&shown[0][1], Datum::Text(def) if def.contains("a2 a2(k, x)")), "{shown:?}");
}

#[test]
fn record_in_takes_only_composite_types() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for input in ["5", "(1)"] {
        let sql = format!("SELECT record_in('{input}', 'int4'::regtype, -1)");
        refused(&mut s, &sql, b"42809", "type integer is not composite");
    }
}

#[test]
fn internal_type_names_take_a_modifier_like_any_name() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for name in ["int2", "int4", "int8", "float4", "float8", "bool"] {
        let message = format!("type modifier is not allowed for type \"{name}\"");
        refused(&mut s, &format!("SELECT to_regtype('{name}(A)')"), b"42601", &message);
    }
}

#[test]
fn an_ordering_operator_error_points_at_the_operator() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "SELECT 1 ORDER BY (1) USING =",
        "SELECT 'a'::text ORDER BY CAST('a' AS text) USING =",
        "SELECT 1 ORDER BY 1 USING /* c /* d */ */ =",
        "SELECT 1 ORDER BY 1 -- using x\n USING -- y\n =",
    ] {
        let error = refused(&mut s, sql, b"42809", "operator = is not a valid ordering operator");
        assert_eq!(error.position, u32::try_from(sql.len()).ok(), "{sql}");
    }
}

#[test]
fn set_unlogged_rewrites_the_latest_rows_under_a_transaction_snapshot() {
    let db = Database::in_memory().expect("db");
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(id int PRIMARY KEY, v int)");
    execute(&mut a, "INSERT INTO t VALUES (1, 1), (2, 2)");
    execute(&mut a, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    execute(&mut a, "SELECT count(*) FROM t");
    execute(&mut b, "INSERT INTO t VALUES (3, 3)");
    execute(&mut b, "UPDATE t SET v = 10 WHERE id = 1");
    execute(&mut b, "DELETE FROM t WHERE id = 2");
    execute(&mut a, "ALTER TABLE t SET UNLOGGED");
    let latest = vec![ints(&[1, 10]), ints(&[3, 3])];
    assert_eq!(rows(&mut a, "SELECT * FROM t ORDER BY id"), latest);
    execute(&mut a, "COMMIT");
    assert_eq!(rows(&mut b, "SELECT * FROM t ORDER BY id"), latest);
}

#[test]
fn a_type_string_error_is_placed_as_the_call_is_made() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    // At run time the offset inside the string; for a literal of the statement, the literal.
    for (sql, position) in [
        ("SELECT      to_regtype('syntax error ((')", 8),
        ("SELECT      'syntax error (('::regtype", 13),
        ("SELECT      CAST('int x' AS regtype)", 18),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.position, Some(position), "{sql}");
    }
}
