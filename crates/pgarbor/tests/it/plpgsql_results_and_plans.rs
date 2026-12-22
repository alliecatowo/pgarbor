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
fn a_returned_record_must_have_the_type_modifiers_the_caller_declares() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c AS (a varchar(5))");
    execute(&mut s, "CREATE TYPE cn AS (a varchar)");
    let returned = "returned record type does not match expected record type";
    let next = "wrong record type supplied in RETURN NEXT";
    let longer = "Returned type character varying(5) does not match expected type character varying(3) in column \"a\" (position 1).";
    let none = "Returned type character varying does not match expected type character varying(3) in column \"a\" (position 1).";
    for (returns, body, message, detail) in [
        ("SETOF record", "DECLARE r c; BEGIN r.a := 'x'; RETURN NEXT r; END", next, longer),
        ("SETOF record", "DECLARE r cn; BEGIN r.a := 'x'; RETURN NEXT r; END", next, none),
        ("SETOF record", "DECLARE r record; BEGIN SELECT 'x'::varchar(5) AS a INTO r; RETURN NEXT r; END", next, longer),
        ("SETOF record", "DECLARE r c; BEGIN r.a := 'x'; RETURN NEXT (r); END", returned, longer),
        ("record", "DECLARE r c; BEGIN r.a := 'x'; RETURN r; END", returned, longer),
    ] {
        define(&mut s, returns, body);
        let e = failure(&mut s, "SELECT * FROM f() AS t(a varchar(3))");
        assert_eq!((e.sqlstate, e.message.as_str(), e.detail.as_deref()), (SqlState::DATATYPE_MISMATCH, message, Some(detail)), "{body}");
        for column in ["a varchar", "a varchar(5)"] {
            if !body.contains(" cn;") || column == "a varchar" {
                rows(&mut s, &format!("SELECT * FROM f() AS t({column})"));
            }
        }
    }
}

#[test]
fn domain_fields_of_a_returned_record_keep_their_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN mid AS int");
    for body in ["BEGIN RETURN row(1::mid); END", "DECLARE r record; BEGIN SELECT 1::mid AS a INTO r; RETURN r; END"] {
        define(&mut s, "record", body);
        assert_eq!(rows(&mut s, "SELECT * FROM f() AS t(x mid)"), vec![vec![Datum::Int4(1)]], "{body}");
        let e = failure(&mut s, "SELECT * FROM f() AS t(x int)");
        assert_eq!(
            (e.sqlstate, e.detail.as_deref()),
            (SqlState::DATATYPE_MISMATCH, Some("Returned type mid does not match expected type integer in column \"x\" (position 1).")),
            "{body}"
        );
    }
}

#[test]
fn each_trigger_of_a_function_keeps_its_own_statements() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE TABLE log (op text, at timestamptz, started timestamptz)");
    execute(&mut s, "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE x timestamptz; BEGIN \
        SELECT timestamptz 'now' INTO x; INSERT INTO log VALUES (TG_OP, x, now()); RETURN NEW; END $$");
    execute(&mut s, "CREATE TRIGGER bi BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION stamp()");
    execute(&mut s, "CREATE TRIGGER bu BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION stamp()");
    for sql in ["INSERT INTO t VALUES (1)", "UPDATE t SET a = 2", "UPDATE t SET a = 3"] {
        execute(&mut s, sql);
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    // Each trigger's first call set its own constant; the second update keeps the first's.
    assert_eq!(
        rows(&mut s, "SELECT op, at = started FROM log ORDER BY started"),
        [("INSERT", true), ("UPDATE", true), ("UPDATE", false)]
            .map(|(op, same)| vec![Datum::Text(op.into()), Datum::Bool(same)])
    );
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

/// A statement bound before a rolled back change is analysed again after it, and that analysis is
/// the one that keeps its `transform_null_equals`.
#[test]
fn a_statement_analysed_again_after_a_rollback_keeps_that_setting() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (n int)");
    execute(&mut s, "INSERT INTO t VALUES (NULL)");
    execute(&mut s, "CREATE FUNCTION q() RETURNS text LANGUAGE plpgsql AS $$ DECLARE b bool; BEGIN SELECT n = NULL INTO b FROM t; RETURN coalesce(b::text, '-'); END $$");
    let unknown = vec![vec![Datum::Text("-".into())]];
    assert_eq!(rows(&mut s, "SELECT q()"), unknown);
    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE t RENAME COLUMN n TO m");
    assert_eq!(failure(&mut s, "SELECT q()").sqlstate, SqlState::UNDEFINED_COLUMN);
    execute(&mut s, "ROLLBACK");
    assert_eq!(rows(&mut s, "SELECT q()"), unknown);
    execute(&mut s, "SET transform_null_equals = on");
    assert_eq!(rows(&mut s, "SELECT q()"), unknown);
}

/// A transition table stands for its trigger's table: a change to that one has the statement
/// analysed again, a change to another does not.
#[test]
fn a_statement_over_a_transition_table_depends_on_the_triggers_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (n int)",
        "CREATE TABLE seen (id int GENERATED ALWAYS AS IDENTITY, c int)",
        "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c int; BEGIN SELECT count(*) INTO c FROM fresh WHERE n = NULL; INSERT INTO seen (c) VALUES (c); RETURN NULL; END $$",
        "CREATE TRIGGER a AFTER INSERT ON t REFERENCING NEW TABLE AS fresh FOR EACH STATEMENT EXECUTE FUNCTION tg()",
        "INSERT INTO t VALUES (NULL), (1)",
        "SET transform_null_equals = on",
        "INSERT INTO t VALUES (NULL), (1)",
        "ALTER TABLE seen ADD COLUMN extra int",
        "INSERT INTO t VALUES (NULL), (1)",
        "ALTER TABLE t ADD COLUMN extra int",
        "INSERT INTO t VALUES (NULL), (1)",
    ] {
        execute(&mut s, sql);
    }
    let counts: Vec<_> = [0, 0, 0, 1].map(|c| vec![Datum::Int4(c)]).into();
    assert_eq!(rows(&mut s, "SELECT c FROM seen ORDER BY id"), counts);
}

/// MERGE and a data change inside WITH depend on every table they read.
#[test]
fn a_kept_data_change_is_analysed_again_after_a_change_to_its_source() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE src (n int)",
        "INSERT INTO src VALUES (NULL)",
        "CREATE TABLE dst (k int, hit text)",
        "INSERT INTO dst VALUES (1, '-')",
        "CREATE FUNCTION m() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r text; BEGIN MERGE INTO dst USING src ON true WHEN MATCHED AND src.n = NULL THEN UPDATE SET hit = 'null'; SELECT hit INTO r FROM dst; RETURN r; END $$",
        "CREATE FUNCTION w() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE r bigint; BEGIN WITH d AS (UPDATE dst SET k = k FROM src WHERE src.n = NULL RETURNING 1) SELECT count(*) INTO r FROM d; RETURN r; END $$",
    ] {
        execute(&mut s, sql);
    }
    let before = vec![vec![Datum::Text("-".into()), Datum::Int8(0)]];
    assert_eq!(rows(&mut s, "SELECT m(), w()"), before);
    execute(&mut s, "SET transform_null_equals = on");
    assert_eq!(rows(&mut s, "SELECT m(), w()"), before);
    execute(&mut s, "CREATE TABLE unrelated (x int)");
    assert_eq!(rows(&mut s, "SELECT m(), w()"), before);
    execute(&mut s, "ALTER TABLE src ADD COLUMN extra int");
    assert_eq!(rows(&mut s, "SELECT m(), w()"), vec![vec![Datum::Text("null".into()), Datum::Int8(1)]]);
}
