//! Rows returned from PL/pgSQL functions and the lifetime of a function's analyzed statements;
//! expected values observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_common::{PgError, SqlState};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn failure(s: &mut Session, sql: &str) -> PgError {
    match s.simple_query(sql) {
        Ok(_) => panic!("SQL {sql:?} succeeded"),
        Err(e) => e,
    }
}

fn define(s: &mut Session, returns: &str, body: &str) {
    execute(s, "DROP FUNCTION IF EXISTS f()");
    execute(s, &format!("CREATE FUNCTION f() RETURNS {returns} LANGUAGE plpgsql AS $$ {body} $$"));
}

#[test]
fn returned_rows_must_have_the_result_types_by_position() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE p AS (a int, b text)");
    execute(&mut s, "CREATE TYPE pv AS (a int, b varchar(3))");
    let returned = "returned record type does not match expected record type";
    let next = "wrong record type supplied in RETURN NEXT";
    for (returns, body, message, detail) in [
        ("p", "BEGIN RETURN (1::bigint, 'x'::text); END", returned,
         "Returned type bigint does not match expected type integer in column \"a\" (position 1)."),
        ("p", "BEGIN RETURN (1, 'x'::varchar); END", returned,
         "Returned type character varying does not match expected type text in column \"b\" (position 2)."),
        ("p", "DECLARE r pv; BEGIN r := (1, 'x'); RETURN r; END", returned,
         "Returned type character varying(3) does not match expected type text in column \"b\" (position 2)."),
        ("SETOF p", "BEGIN RETURN NEXT (1, 'x'); END", returned,
         "Returned type unknown does not match expected type text in column \"b\" (position 2)."),
        ("SETOF p", "BEGIN RETURN NEXT (1, 'x'::text, 4); END", returned,
         "Number of returned columns (3) does not match expected column count (2)."),
        ("SETOF p", "DECLARE r record; BEGIN SELECT 1::bigint AS a INTO r; RETURN NEXT r; END", next,
         "Returned type bigint does not match expected type integer in column \"a\" (position 1)."),
        ("SETOF p", "DECLARE r pv; BEGIN r := (1, 'x'); RETURN NEXT r; END", next,
         "Returned type character varying(3) does not match expected type text in column \"b\" (position 2)."),
    ] {
        define(&mut s, returns, body);
        let e = failure(&mut s, "SELECT * FROM f()");
        assert_eq!((e.sqlstate, e.message.as_str(), e.detail.as_deref()), (SqlState::DATATYPE_MISMATCH, message, Some(detail)), "{body}");
    }
    for (returns, body) in [
        ("p", "DECLARE r record; BEGIN SELECT 1 AS a, 'x' AS b INTO r; RETURN r; END"),
        ("p", "DECLARE r record; v p; BEGIN v := (1, 'x'); r := v; RETURN r; END"),
        ("pv", "BEGIN RETURN (1, 'x'::varchar(3)); END"),
        ("SETOF p", "DECLARE r p; BEGIN r := (1, 'x'); RETURN NEXT r; END"),
    ] {
        define(&mut s, returns, body);
        assert_eq!(rows(&mut s, "SELECT a, b::text FROM f()"), vec![vec![Datum::Int4(1), Datum::Text("x".into())]], "{body}");
    }
}

#[test]
fn a_kept_statement_keeps_its_constants_and_follows_catalog_and_variable_changes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE log (who text, at timestamp)");
    execute(&mut s, "CREATE FUNCTION note(who text) RETURNS void LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (who, 'now'); END $$");
    execute(&mut s, "CREATE FUNCTION total() RETURNS text LANGUAGE plpgsql AS $$ DECLARE n text; BEGIN SELECT count(*) || '/' || min(who) INTO n FROM log; RETURN n; END $$");
    let text = |v: &str| vec![vec![Datum::Text(v.into())]];
    for who in ["b", "a"] {
        execute(&mut s, &format!("SELECT note('{who}')"));
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert_eq!(rows(&mut s, "SELECT count(DISTINCT at) FROM log"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT total()"), text("2/a"));
    execute(&mut s, "DISCARD PLANS");
    execute(&mut s, "SELECT note('c')");
    assert_eq!(rows(&mut s, "SELECT count(DISTINCT at) FROM log"), vec![vec![Datum::Int8(2)]]);

    // Another table of that name comes first in the search path.
    execute(&mut s, "CREATE SCHEMA other");
    execute(&mut s, "CREATE TABLE other.log (who int, at text)");
    execute(&mut s, "INSERT INTO other.log VALUES (7, 'x')");
    assert_eq!(rows(&mut s, "SELECT total()"), text("3/a"));
    execute(&mut s, "SET search_path = other, public");
    assert_eq!(rows(&mut s, "SELECT total()"), text("1/7"));
    execute(&mut s, "SET search_path = public");
    execute(&mut s, "ALTER TABLE log ALTER COLUMN who TYPE varchar(5)");
    assert_eq!(rows(&mut s, "SELECT total()"), text("3/a"));

    // The same expression over a record whose field changes its type.
    execute(&mut s, "CREATE FUNCTION kinds() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r record; o text := ''; \
        BEGIN FOR i IN 1..2 LOOP IF i = 1 THEN SELECT 1 AS v INTO r; ELSE SELECT 'x'::text AS v INTO r; END IF; \
        o := o || pg_typeof(r)::text; END LOOP; RETURN o; END $$");
    assert_eq!(rows(&mut s, "SELECT kinds()"), text("recordrecord"));
}
