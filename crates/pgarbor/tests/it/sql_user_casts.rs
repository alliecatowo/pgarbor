//! User casts (CREATE CAST ... WITH FUNCTION) outside a plain `::`: assignments, containers and
//! stored expressions, which keep the cast they were bound with after DROP CAST. Results were read
//! from PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup(s: &mut Session) {
    execute(s, "CREATE TYPE pt AS (a int, b int)");
    execute(s, "CREATE FUNCTION i2p(int) RETURNS pt LANGUAGE sql IMMUTABLE AS 'SELECT ROW($1, $1)::pt'");
    execute(s, "CREATE FUNCTION p2i(pt) RETURNS int LANGUAGE plpgsql VOLATILE AS 'BEGIN RETURN ($1).a; END'");
    execute(s, "CREATE CAST (int AS pt) WITH FUNCTION i2p(int) AS ASSIGNMENT");
    execute(s, "CREATE CAST (pt AS int) WITH FUNCTION p2i(pt)");
    execute(s, "CREATE TABLE t (id int, p pt DEFAULT 7, CHECK (p::int > 0))");
}

fn text(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Datum::Text(t)) => t.to_string(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn error(s: &mut Session, sql: &str) -> (String, String, Option<u32>) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone(), e.position)
}

#[test]
fn casts_run_in_assignments_arrays_and_checks() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    setup(&mut s);
    execute(&mut s, "INSERT INTO t (id) VALUES (1)");
    execute(&mut s, "INSERT INTO t VALUES (2, 9)");
    execute(&mut s, "UPDATE t SET p = id + 20 WHERE id = 2");
    assert_eq!(text(&mut s, "SELECT string_agg(p::text, ' ' ORDER BY id) FROM t"), "(7,7) (22,22)");
    assert_eq!(text(&mut s, "SELECT (ARRAY[1, 2]::pt[])::text"), "{\"(1,1)\",\"(2,2)\"}");
    let (code, message, _) = error(&mut s, "INSERT INTO t VALUES (3, ROW(-1, 1))");
    assert_eq!(code, "23514");
    assert_eq!(message, "new row for relation \"t\" violates check constraint \"t_p_check\"");
}

#[test]
fn an_index_needs_an_immutable_cast_function() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    setup(&mut s);
    let (code, message, _) = error(&mut s, "CREATE INDEX ON t ((p::int))");
    assert_eq!(code, "42P17");
    assert_eq!(message, "functions in index expression must be marked IMMUTABLE");
}

#[test]
fn stored_expressions_keep_a_dropped_cast_across_reopen() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("casts.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).expect("create");
        let mut s = session(&db, "main");
        setup(&mut s);
        execute(&mut s, "CREATE VIEW v AS SELECT id::pt AS q FROM t");
        execute(&mut s, "DROP CAST (int AS pt)");
        s.close();
        db.close().expect("close");
    }
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "INSERT INTO t (id) VALUES (4)");
    assert_eq!(text(&mut s, "SELECT p::text FROM t"), "(7,7)");
    assert_eq!(text(&mut s, "SELECT q::text FROM v"), "(4,4)");
    // The function is still referenced by the default and the view, the cast is not.
    assert_eq!(error(&mut s, "DROP FUNCTION i2p(int)").0, "2BP01");
    let missing = "cannot cast type integer to pt".to_string();
    assert_eq!(error(&mut s, "SELECT CAST(1 AS pt)"), ("42846".into(), missing.clone(), Some(8)));
    assert_eq!(error(&mut s, "SELECT 1::pt"), ("42846".into(), missing, Some(9)));
    s.close();
    db.close().expect("close");
}
