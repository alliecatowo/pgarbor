//! SQL-standard function bodies (`BEGIN ATOMIC`, `RETURN`).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn atomic_bodies_run_and_track_dependencies() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE PROCEDURE ins(a int) LANGUAGE sql BEGIN ATOMIC INSERT INTO t VALUES (a); INSERT INTO t VALUES ($1 + 1); END");
    execute(&mut s, "CALL ins(1)");
    execute(&mut s, "CREATE FUNCTION f(a int) RETURNS int BEGIN ATOMIC SELECT 1; RETURN a * 10; END");
    execute(&mut s, "CREATE FUNCTION g(int) RETURNS int RETURN $1 + 1");
    assert_eq!(rows(&mut s, "SELECT f(2), g(2), (SELECT sum(a)::int FROM t)"), [[Datum::Int4(20), Datum::Int4(3), Datum::Int4(3)]]);
    let error = s.simple_query("DROP TABLE t").expect_err("the body uses t");
    assert_eq!(error.sqlstate.0, *b"2BP01", "{error:?}");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_function_sqlbody('f'::regproc)"),
        [[Datum::Text("BEGIN ATOMIC\n SELECT 1;\n RETURN (a * 10);\nEND".into())]]
    );
    let definition = rows(&mut s, "SELECT pg_get_function_sqlbody('ins'::regproc)");
    assert_eq!(
        definition,
        [[Datum::Text("BEGIN ATOMIC\n INSERT INTO t (a)\n   VALUES (ins.a);\n INSERT INTO t (a)\n   VALUES ((ins.a + 1));\nEND".into())]]
    );
}

#[test]
fn bodies_check_dml_take_sublinks_and_depend_on_views() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t");
    let error = s
        .simple_query("CREATE FUNCTION bad() RETURNS void LANGUAGE sql AS 'INSERT INTO t(nope) VALUES (1)'")
        .expect_err("string bodies check DML");
    assert_eq!(error.sqlstate.0, *b"42703", "{error:?}");
    let error = s
        .simple_query("CREATE FUNCTION two() RETURNS int LANGUAGE sql AS 'select 1' RETURN 2")
        .expect_err("two bodies");
    assert_eq!(error.sqlstate.0, *b"42P13", "{error:?}");
    execute(&mut s, "CREATE FUNCTION c() RETURNS bigint RETURN (SELECT count(*) FROM v)");
    let error = s.simple_query("DROP VIEW v").expect_err("the body uses v");
    assert_eq!(error.sqlstate.0, *b"2BP01", "{error:?}");
}
