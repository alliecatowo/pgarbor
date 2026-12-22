//! `pg_cursors` lists the cursors of PL/pgSQL and the portals of its FOR loops; a rolled back savepoint or exception
//! block closes the ones opened in it. Expected results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, seen, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t(k int); INSERT INTO t VALUES (1), (2);
         CREATE FUNCTION mk(n text) RETURNS refcursor LANGUAGE plpgsql AS
           $$ DECLARE c refcursor := n; BEGIN OPEN c FOR SELECT k FROM t; RETURN c; END $$;
         CREATE FUNCTION open_now() RETURNS text LANGUAGE sql AS
           $$ SELECT string_agg(name || ' ' || is_scrollable || ' ' || statement, '; ' ORDER BY name) FROM pg_cursors $$;",
    );
    (db, s)
}

fn notices(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).expect(sql);
    out.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect()
}

#[test]
fn cursors_and_loops_are_listed_with_their_query() {
    let (_db, mut s) = setup();
    let listed = notices(
        &mut s,
        "DO $$ DECLARE a refcursor; b refcursor := 'k'; c NO SCROLL CURSOR FOR SELECT k FROM t; r record; BEGIN
           OPEN a FOR SELECT k FROM t; OPEN b FOR EXECUTE 'select ' || 5; OPEN c;
           RAISE NOTICE '%', open_now(); CLOSE a; CLOSE c;
           FOR r IN SELECT 1 LOOP RAISE NOTICE '%', open_now(); END LOOP; END $$",
    );
    assert_eq!(
        listed,
        [
            "<unnamed portal 1> true SELECT k FROM t; <unnamed portal 2> false SELECT k FROM t; k false select 5",
            "<unnamed portal 3> false SELECT 1; k false select 5",
        ]
    );
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_cursors"), "0");
}

#[test]
fn a_rollback_closes_the_cursors_opened_since() {
    let (_db, mut s) = setup();
    execute(&mut s, "BEGIN; SELECT mk('a'); SAVEPOINT s1; SELECT mk('b'); SAVEPOINT s2; SELECT mk('c'); RELEASE s2");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_cursors"), "3");
    execute(&mut s, "ROLLBACK TO s1");
    assert_eq!(seen(&mut s, "SELECT open_now()"), "a true SELECT k FROM t");
    execute(&mut s, "SELECT mk('b'); COMMIT");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_cursors"), "0");
    let again = "DO $$ DECLARE c refcursor := 'z'; BEGIN
                   BEGIN OPEN c FOR SELECT 1; PERFORM 1 / 0; EXCEPTION WHEN division_by_zero THEN NULL; END;
                   OPEN c FOR SELECT 2; RAISE NOTICE '%', open_now(); END $$";
    assert_eq!(notices(&mut s, again), ["z false SELECT 2"]);
}

#[test]
fn the_plan_decides_whether_a_cursor_goes_back() {
    let (_db, mut s) = setup();
    let back = |query: &str| {
        format!("DO $$ DECLARE a refcursor; r int; BEGIN OPEN a FOR {query}; FETCH a INTO r; FETCH a INTO r; FETCH PRIOR FROM a INTO r; RAISE NOTICE '%', r; END $$")
    };
    assert_eq!(notices(&mut s, &back("SELECT k FROM t")), ["1"]);
    for query in ["SELECT 1", "SELECT count(*) FROM t", "SELECT a.k FROM t a JOIN t b USING (k)"] {
        let e = s.simple_query(&back(query)).expect_err(query);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("55000", "cursor can only scan forward"), "{query}");
    }
}
