//! PL/pgSQL rules on RAISE, EXECUTE parameters and RETURN. Expected errors were taken from PostgreSQL 18.6.

use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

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

#[test]
fn a_null_variable_folds_a_strict_operator_around_a_query() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int)");
    execute(&mut s, "DO $$ DECLARE a int := 0; s int; r bool; BEGIN r := (SELECT count(*) FROM t) % a <= s; END $$");
    // A simple expression has a generic plan, which evaluates both sides.
    let err = s.simple_query("DO $$ DECLARE a int := 0; s int; r bool; BEGIN r := (1 / a) <= s; END $$").expect_err("simple");
    assert_eq!(err.sqlstate.code(), "22012");
}

#[test]
fn only_a_cloned_trigger_is_refused_for_moving_a_row_between_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pt (a int, b int) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1)");
    execute(&mut s, "CREATE TABLE pt2 PARTITION OF pt FOR VALUES IN (2)");
    execute(&mut s, "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := 2; RETURN NEW; END $$");
    execute(&mut s, "CREATE TRIGGER x BEFORE INSERT ON pt1 FOR EACH ROW EXECUTE FUNCTION tf()");
    let err = s.simple_query("INSERT INTO pt VALUES (1, 1)").expect_err("own trigger");
    assert_eq!(err.sqlstate.code(), "23514");
    execute(&mut s, "DROP TRIGGER x ON pt1");
    execute(&mut s, "CREATE TRIGGER y BEFORE INSERT ON pt FOR EACH ROW EXECUTE FUNCTION tf()");
    let err = s.simple_query("INSERT INTO pt VALUES (1, 1)").expect_err("cloned trigger");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.detail.as_deref(), Some("Before executing trigger \"y\", the row was to be in partition \"public.pt1\"."));
}

#[test]
fn routine_settings_and_trigger_arguments_print_as_written() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION g() RETURNS int LANGUAGE sql SET datestyle = 'iso, mdy' RETURN 1");
    let sql = "SELECT strpos(pg_get_functiondef('g'::regproc), $q$SET \"DateStyle\" TO 'iso, mdy'$q$) > 0";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn notices_of_a_statement_that_fails_to_bind_precede_its_error() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    let out = s.simple_query_raw_with("CREATE FUNCTION f(a t.a%TYPE) RETURNS trigger LANGUAGE sql AS 'SELECT 1'", |_, _| Ok(()));
    assert_eq!(out.error.map(|e| e.message.clone()).as_deref(), Some("SQL functions cannot return type trigger"));
    let notices: Vec<&str> = out.error_notices.iter().map(|n| n.message.as_str()).collect();
    assert_eq!(notices, ["type reference t.a%TYPE converted to integer"]);
}

#[test]
fn a_call_inside_an_exception_block_is_atomic() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE PROCEDURE pr() LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$");
    for inner in ["CALL pr()", "DO $i$ BEGIN COMMIT; END $i$"] {
        let sql = format!("DO $$ BEGIN BEGIN {inner}; EXCEPTION WHEN division_by_zero THEN NULL; END; END $$");
        let err = s.simple_query(&sql).expect_err(inner);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("2D000", "invalid transaction termination"), "{inner}");
    }
}
