//! `LANGUAGE internal` functions run the builtin their symbol names, only under a signature that
//! fits it; `CREATE LANGUAGE` and transforms. Expected results are PostgreSQL 18.6's, except the
//! 0A000 cases.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows};

fn open() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let options = SessionOptions { user: "postgres".into(), ..Default::default() };
    let s = db.session("main", options).expect("session");
    (db, s)
}

fn first(s: &mut Session, sql: &str) -> Vec<Datum> {
    rows(s, sql).into_iter().next().expect(sql)
}

fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

#[test]
fn internal_functions_run_their_builtin() {
    let (_db, mut s) = open();
    for sql in [
        "CREATE FUNCTION my_add(int, int) RETURNS int LANGUAGE internal STRICT AS 'int4pl'",
        "CREATE FUNCTION my_series(int, int) RETURNS SETOF int LANGUAGE internal STRICT AS 'generate_series_int4'",
        "CREATE FUNCTION my_upper(varchar) RETURNS varchar LANGUAGE internal STRICT AS 'upper'",
        "CREATE TYPE mood AS ENUM ('a', 'b')",
        "CREATE FUNCTION mood_eq(mood, mood) RETURNS bool LANGUAGE internal STRICT AS 'enum_eq'",
        "CREATE FUNCTION int4abs(int) RETURNS int LANGUAGE internal AS ''",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(first(&mut s, "SELECT my_add(2, 3), my_add(NULL, 1)"), vec![Datum::Int4(5), Datum::Null]);
    assert_eq!(rows(&mut s, "SELECT * FROM my_series(1, 3)").len(), 3);
    assert_eq!(first(&mut s, "SELECT my_upper('ab')"), vec![Datum::Text("AB".into())]);
    assert_eq!(
        first(&mut s, "SELECT mood_eq('a', 'a'), mood_eq('a', 'b'), public.int4abs(-4)"),
        vec![Datum::Bool(true), Datum::Bool(false), Datum::Int4(4)]
    );
}

#[test]
fn a_signature_the_builtin_cannot_take_is_not_run() {
    let (_db, mut s) = open();
    execute(&mut s, "CREATE FUNCTION wrong(text, text) RETURNS int LANGUAGE internal AS 'int4pl'");
    assert_eq!(error(&mut s, "SELECT wrong('a', 'b')").0, "0A000");
    assert_eq!(
        error(&mut s, "CREATE FUNCTION f(int) RETURNS int LANGUAGE internal AS 'nope'"),
        ("42883".into(), "there is no built-in function named \"nope\"".into())
    );
    assert!(rows(&mut s, "SELECT 1 FROM pg_proc WHERE proname = 'f'").is_empty());
}

#[test]
fn user_languages_and_transforms() {
    let (_db, mut s) = open();
    execute(&mut s, "CREATE TRUSTED LANGUAGE lx HANDLER plpgsql_call_handler NO VALIDATOR");
    assert_eq!(rows(&mut s, "SELECT 1 FROM pg_language WHERE lanname = 'lx'").len(), 1);
    // NO VALIDATOR: the body is not checked until the function runs.
    execute(&mut s, "CREATE FUNCTION g() RETURNS int LANGUAGE lx AS 'x'");
    assert_eq!(error(&mut s, "SELECT g()").0, "42601");
    assert_eq!(error(&mut s, "DROP LANGUAGE lx").0, "2BP01");
    execute(&mut s, "DROP FUNCTION g()");
    execute(&mut s, "DROP LANGUAGE lx");
    assert_eq!(error(&mut s, "DROP LANGUAGE lx").0, "42704");

    execute(&mut s, "CREATE TYPE t AS (a int)");
    execute(&mut s, "CREATE FUNCTION to_t(internal) RETURNS t LANGUAGE internal IMMUTABLE AS 'record_recv'");
    execute(&mut s, "CREATE TRANSFORM FOR t LANGUAGE sql (TO SQL WITH FUNCTION to_t(internal))");
    assert_eq!(rows(&mut s, "SELECT 1 FROM pg_transform").len(), 1);
    execute(&mut s, "DROP TRANSFORM FOR t LANGUAGE sql");
    assert!(rows(&mut s, "SELECT 1 FROM pg_transform").is_empty());
}

#[test]
fn internal_set_aliases_keep_polymorphic_signatures_and_stream_rows() {
    let (_db, mut s) = open();
    execute(&mut s, "CREATE FUNCTION my_unnest(anyarray) RETURNS SETOF anyelement LANGUAGE internal STRICT AS 'array_unnest'");
    assert_eq!(rows(&mut s, "SELECT * FROM my_unnest(ARRAY[1,2])"), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    assert!(rows(&mut s, "SELECT * FROM my_unnest(NULL::int[])").is_empty());
    execute(&mut s, "CREATE FUNCTION my_series(int, int) RETURNS SETOF int LANGUAGE internal STRICT AS 'generate_series_int4'");
    assert_eq!(rows(&mut s, "SELECT * FROM my_series(1, 1000000000) LIMIT 1"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "SELECT my_series(1, 1000000000) LIMIT 1"), vec![vec![Datum::Int4(1)]]);
}

/// As in PostgreSQL's isolation test `deadlock-parallel`: a builtin that returns `void` can be declared to return a
/// number, which is then zero. The locks are the builtin's.
#[test]
fn a_void_builtin_can_be_declared_to_return_a_number() {
    let (_db, mut s) = open();
    execute(&mut s, "CREATE FUNCTION lock_excl(bigint) RETURNS int LANGUAGE internal STRICT AS 'pg_advisory_xact_lock_int8'");
    execute(&mut s, "CREATE FUNCTION lock_off(bigint) RETURNS bool LANGUAGE internal STRICT AS 'pg_advisory_unlock_int8'");
    execute(&mut s, "BEGIN");
    assert_eq!(first(&mut s, "SELECT lock_excl(7), 1 - lock_excl(8)"), vec![Datum::Int4(0), Datum::Int4(1)]);
    let held = "SELECT objid::int8 FROM pg_locks WHERE locktype = 'advisory' ORDER BY 1";
    assert_eq!(rows(&mut s, held), vec![vec![Datum::Int8(7)], vec![Datum::Int8(8)]]);
    execute(&mut s, "COMMIT");
    assert!(rows(&mut s, held).is_empty());
    assert_eq!(first(&mut s, "SELECT lock_off(7)"), vec![Datum::Bool(false)]);
}
