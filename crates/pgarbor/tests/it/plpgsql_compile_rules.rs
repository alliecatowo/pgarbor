//! PL/pgSQL rules on RAISE, EXECUTE parameters and RETURN. Expected errors were taken from PostgreSQL 18.6.

use pgarbor::Database;
use crate::support::{execute, session};

#[test]
fn raise_of_sqlstate_zero_is_raise_exception() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let err = s.simple_query("DO $$ BEGIN RAISE SQLSTATE '00000'; END $$").expect_err("raise");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("P0001", "00000"));
}

#[test]
fn execute_refuses_parameters_without_using_values() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (body, message) in [
        ("BEGIN EXECUTE 'select $1'; END", "there is no parameter $1"),
        ("BEGIN EXECUTE 'select $2' USING 1; END", "there is no parameter $2"),
    ] {
        let err = s.simple_query(&format!("DO $$ {body} $$")).expect_err(body);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42P02", message), "{body}");
    }
    execute(&mut s, "DO $$ BEGIN EXECUTE 'prepare p as select $1::int'; END $$");
}

#[test]
fn returns_that_the_routine_cannot_have_fail_at_compile_time() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, message) in [
        ("DO $$ BEGIN IF false THEN RETURN QUERY SELECT 1; END IF; END $$", "cannot use RETURN QUERY in a non-SETOF function"),
        ("DO $$ BEGIN IF false THEN RETURN NEXT 1; END IF; END $$", "cannot use RETURN NEXT in a non-SETOF function"),
        (
            "CREATE FUNCTION f(OUT a int) LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$",
            "RETURN cannot have a parameter in function with OUT parameters",
        ),
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42804", message), "{sql}");
    }
}
