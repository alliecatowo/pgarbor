//! A PL/pgSQL record without a row type is NULL as a whole, and one filled from no row is a row of NULLs. Expected
//! results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, seen, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(x int, y text)");
    (db, s)
}

/// The notices of a DO block, or its error.
fn run(s: &mut Session, declare: &str, body: &str) -> String {
    match s.simple_query(&format!("DO $$ DECLARE {declare} BEGIN {body} END $$")) {
        Ok(out) => out.iter().flat_map(|o| &o.notices).map(|n| n.message.as_str()).collect::<Vec<_>>().join("; "),
        Err(e) => format!("{} {}", e.sqlstate.code(), e.message),
    }
}

#[test]
fn no_row_leaves_a_row_of_nulls() {
    let (_db, mut s) = setup();
    for (declare, body, expected) in [
        ("r record;", "FOR r IN SELECT * FROM t LOOP END LOOP; RAISE NOTICE '%|%', r, r.y;", "(,)|<NULL>"),
        ("r record;", "FOR r IN EXECUTE 'select * from t' LOOP END LOOP; RAISE NOTICE '%|%', r, r.y;", "(,)|<NULL>"),
        ("r record; c CURSOR FOR SELECT * FROM t;", "OPEN c; FETCH c INTO r; RAISE NOTICE '%|%|%', r, r.x, found;", "(,)|<NULL>|f"),
        ("r record;", "SELECT * INTO r FROM t; RAISE NOTICE '%|%', r, r IS NULL;", "(,)|t"),
        ("r t;", "RAISE NOTICE '%', r; FOR r IN SELECT * FROM t LOOP END LOOP; RAISE NOTICE '%', r;", "<NULL>; (,)"),
        ("a int := 1; b text := 'b';", "FOR a, b IN SELECT * FROM t LOOP END LOOP; RAISE NOTICE '%|%', a, b;", "<NULL>|<NULL>"),
    ] {
        assert_eq!(run(&mut s, declare, body), expected, "{declare} {body}");
    }
}

#[test]
fn an_unassigned_record_is_null() {
    let (_db, mut s) = setup();
    for (declare, body, expected) in [
        ("r record;", "RAISE NOTICE '%|%', r, r IS NULL;", "<NULL>|t"),
        ("r record; q record;", "q := r; RAISE NOTICE '%', q;", "<NULL>"),
        ("r record;", "RAISE NOTICE '%', r.x;", "55000 record \"r\" is not assigned yet"),
        ("r record;", "SELECT 1 AS a INTO r; r := NULL; RAISE NOTICE '%', r.a;", "55000 record \"r\" is not assigned yet"),
    ] {
        assert_eq!(run(&mut s, declare, body), expected, "{declare} {body}");
    }
    execute(
        &mut s,
        "CREATE FUNCTION f() RETURNS record LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN RETURN r; END $$;
         CREATE FUNCTION n() RETURNS SETOF record LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN RETURN NEXT r; END $$;",
    );
    assert_eq!(seen(&mut s, "SELECT f() IS NULL"), "t");
    let e = s.simple_query("SELECT * FROM n() AS (a int)").expect_err("no row type to return");
    assert_eq!(e.message, "record \"r\" is not assigned yet");
}
