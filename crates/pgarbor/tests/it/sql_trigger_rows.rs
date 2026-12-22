//! What a row trigger may return, who it runs as, and what happens when it writes the row it was
//! fired for; expected values observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_common::PgError;
use support::{execute, rows, session};

fn failure(s: &mut Session, sql: &str) -> PgError {
    match s.simple_query(sql) {
        Ok(_) => panic!("SQL {sql:?} succeeded"),
        Err(e) => e,
    }
}

/// Every value of the result as `a|b` text lines.
fn lines(s: &mut Session, table: &str) -> Vec<String> {
    let sql = format!("SELECT x::text FROM {table} AS x ORDER BY x::text");
    rows(s, &sql).iter().map(|r| match &r[0] {
        pgarbor_types::Datum::Text(t) => t.to_string(),
        other => format!("{other:?}"),
    }).collect()
}

fn define(s: &mut Session, name: &str, body: &str) {
    execute(s, &format!("CREATE OR REPLACE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$"));
}

#[test]
fn definer_trigger_functions_run_as_their_owner_with_their_settings() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE trigger_owner",
        "GRANT USAGE, CREATE ON SCHEMA public TO trigger_owner",
        "CREATE TABLE t (a int4)",
        "CREATE TABLE seen (who name, path text, mem text)",
        "GRANT INSERT ON seen TO trigger_owner",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER \
         SET search_path = public, pg_temp SET work_mem = '77kB' AS $$ BEGIN INSERT INTO seen VALUES \
         (current_user, current_setting('search_path'), current_setting('work_mem')); RETURN new; END $$",
        "ALTER FUNCTION f() OWNER TO trigger_owner",
        "CREATE TRIGGER t BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
        "INSERT INTO t VALUES (1)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(lines(&mut s, "seen"), ["(trigger_owner,\"public, pg_temp\",77kB)"]);
    let back = "(SELECT current_user = session_user, current_setting('work_mem') <> '77kB')";
    assert_eq!(lines(&mut s, back), ["(t,t)"]);

    execute(&mut s, "CREATE OR REPLACE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS \
                     $$ BEGIN SET ROLE trigger_owner; RETURN new; END $$");
    let err = failure(&mut s, "INSERT INTO t VALUES (2)");
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "cannot set parameter \"role\" within security-definer function");
    assert_eq!(lines(&mut s, back), ["(t,t)"]);
}

#[test]
fn a_returned_row_of_another_type_is_matched_by_position() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE r (a int4, junk int4, b text, c numeric)",
        "ALTER TABLE r DROP COLUMN junk",
        "CREATE TYPE same3 AS (x int4, y text, z numeric)",
        "CREATE TYPE cast3 AS (x int4, y varchar, z int4)",
    ] {
        execute(&mut s, sql);
    }
    define(&mut s, "f", "BEGIN RETURN row(new.a + 1, 's', 3)::same3; END");
    execute(&mut s, "CREATE TRIGGER t BEFORE INSERT ON r FOR EACH ROW EXECUTE FUNCTION f()");
    for (body, stored) in [
        ("BEGIN RETURN row(new.a + 1, 's', 3)::same3; END", "(2,s,3)"),
        ("BEGIN RETURN row(new.a + 2, 's'::text, 3::numeric); END", "(3,s,3)"),
        ("DECLARE q record; BEGIN SELECT new.a + 5 AS m, 'q'::text AS n, 9.5::numeric AS o INTO q; RETURN q; END",
         "(6,q,9.5)"),
    ] {
        define(&mut s, "f", body);
        execute(&mut s, "INSERT INTO r VALUES (1, 'a', 1)");
        assert_eq!(lines(&mut s, "r"), [stored], "{body}");
        execute(&mut s, "DELETE FROM r");
    }

    const SHAPE: &str = "returned row structure does not match the structure of the triggering table";
    for (body, message, detail) in [
        ("BEGIN RETURN row(1, 's', 3)::cast3; END", SHAPE,
         Some("Returned type character varying does not match expected type text in column \"b\" (position 2).")),
        ("DECLARE q record; BEGIN SELECT 1 AS m, 'q'::text AS n INTO q; RETURN q; END", SHAPE,
         Some("Number of returned columns (2) does not match expected column count (3).")),
        ("BEGIN RETURN 5; END", "cannot return non-composite value from function returning composite type", None),
    ] {
        define(&mut s, "f", body);
        let err = failure(&mut s, "INSERT INTO r VALUES (1, 'a', 1)");
        assert_eq!(err.sqlstate.code(), "42804", "{body}");
        assert_eq!(err.message, message, "{body}");
        assert_eq!(err.detail.as_deref(), detail, "{body}");
    }

    // A statement trigger's result is ignored; an AFTER ROW trigger's must still have the right shape.
    define(&mut s, "f", "BEGIN RETURN row(1, 2); END");
    execute(&mut s, "DROP TRIGGER t ON r");
    execute(&mut s, "CREATE TRIGGER t BEFORE INSERT ON r FOR EACH STATEMENT EXECUTE FUNCTION f()");
    execute(&mut s, "INSERT INTO r VALUES (1, 'a', 1)");
    execute(&mut s, "DROP TRIGGER t ON r");
    execute(&mut s, "CREATE TRIGGER t AFTER INSERT ON r FOR EACH ROW EXECUTE FUNCTION f()");
    assert_eq!(failure(&mut s, "INSERT INTO r VALUES (1, 'a', 1)").message, SHAPE);
}
