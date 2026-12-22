//! `CREATE TABLE ... AS EXECUTE`. Expected results are PostgreSQL 18.6's.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn create_table_as_execute_uses_the_prepared_query() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE q(int) AS SELECT $1 AS a; CREATE TABLE p(a int); PREPARE i AS INSERT INTO p VALUES (1)");
    execute(&mut s, "CREATE TABLE x(z) AS EXECUTE q(2)");
    assert_eq!(rows(&mut s, "SELECT z FROM x"), vec![vec![Datum::Int4(2)]]);
    execute(&mut s, "CREATE TABLE y AS EXECUTE q(3) WITH NO DATA");
    assert!(rows(&mut s, "SELECT a FROM y").is_empty());
    execute(&mut s, "CREATE TABLE IF NOT EXISTS x AS EXECUTE nope");
    for (sql, code) in [
        ("CREATE TABLE w AS EXECUTE i", "42809"),
        ("CREATE TABLE w AS EXECUTE nope", "26000"),
        ("CREATE TABLE w AS EXECUTE q", "42601"),
        ("CREATE TABLE x AS EXECUTE q(1)", "42P07"),
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(), code, "{sql}");
    }
}

#[test]
fn nested_create_table_as_execute_never_creates_a_placeholder_and_explain_parses() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE q AS SELECT 7 AS a");
    let err = s.simple_query("DO $$begin create table t as execute q; end$$").expect_err("DO");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(s.simple_query("SELECT * FROM t").expect_err("no table").sqlstate.code(), "42P01");
    assert!(!rows(&mut s, "EXPLAIN (COSTS OFF) CREATE TABLE t AS EXECUTE q").is_empty());
    execute(&mut s, "EXPLAIN ANALYZE CREATE TABLE t AS EXECUTE q");
    assert_eq!(rows(&mut s, "SELECT a FROM t"), vec![vec![Datum::Int4(7)]]);
}

#[test]
fn failing_domain_check_still_consumes_the_serial_value() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN d AS int CHECK (value > 0); CREATE TABLE t(id serial, x d)");
    for sql in ["INSERT INTO t(x) VALUES (-1)", "INSERT INTO t(x) VALUES (1), (-1)", "INSERT INTO t(x) SELECT -1"] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(), "23514", "{sql}");
    }
    execute(&mut s, "INSERT INTO t(x) VALUES (5)");
    assert_eq!(rows(&mut s, "SELECT id FROM t"), vec![vec![Datum::Int4(5)]]);
}

#[test]
fn volatile_function_scan_is_replayed_on_rescan() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE s");
    let got = rows(&mut s, "SELECT n FROM (VALUES (1), (2)) v(x) LEFT JOIN nextval('s') n ON true");
    assert_eq!(got, vec![vec![Datum::Int8(1)], vec![Datum::Int8(1)]]);
    let got = rows(&mut s, "SELECT n FROM (VALUES (1), (2)) v(x), LATERAL nextval('s') n WHERE v.x > 0");
    assert_eq!(got.len(), 2);
}
