//! Whole-row references in CHECK constraints, index and partition key expressions.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn run(session: &mut Session, statements: &[&str]) {
    for sql in statements {
        session.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

fn assert_rows(session: &mut Session, sql: &str, values: &str) {
    let expected = format!("{:?}", rows(session, values));
    assert_eq!(format!("{:?}", rows(session, sql)), expected, "{sql}");
}

fn violation(session: &mut Session, sql: &str) -> String {
    let error = session.simple_query(sql).expect_err(sql);
    assert_eq!(error.sqlstate.to_string(), "23514", "{sql}: {error:?}");
    error.message
}

#[test]
fn checks_read_the_whole_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE t (a int, gone int, b int, CHECK (t IS NOT NULL), CONSTRAINT len CHECK (length(t::text) > 3))",
        "ALTER TABLE t DROP COLUMN gone",
        "INSERT INTO t VALUES (1, 2)",
    ]);
    assert_eq!(violation(&mut s, "INSERT INTO t VALUES (NULL, 2)"), "new row for relation \"t\" violates check constraint \"t_check\"");
    assert_eq!(violation(&mut s, "UPDATE t SET b = NULL"), "new row for relation \"t\" violates check constraint \"t_check\"");
    run(&mut s, &["ALTER TABLE t RENAME TO u", "ALTER TABLE u RENAME COLUMN b TO bb"]);
    assert_rows(
        &mut s,
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 't_check'",
        "VALUES ('CHECK ((u.* IS NOT NULL))')",
    );
    violation(&mut s, "INSERT INTO u VALUES (3, NULL)");
    run(&mut s, &["INSERT INTO u VALUES (3, 4)"]);
    assert_rows(&mut s, "SELECT a, bb FROM u ORDER BY a", "VALUES (1, 2), (3, 4)");
}

#[test]
fn a_function_over_the_row_type_checks_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE t (f1 int)",
        "CREATE FUNCTION positive(t) RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT $1.f1 > 0'",
        "INSERT INTO t VALUES (7)",
        "ALTER TABLE t ADD CHECK (positive(t))",
        "INSERT INTO t VALUES (NULL)",
    ]);
    violation(&mut s, "INSERT INTO t VALUES (0)");
}

#[test]
fn copied_and_generated_expressions_refuse_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &["CREATE TABLE t (a int, CHECK (t IS NOT NULL))"]);
    for sql in ["CREATE TABLE l (LIKE t INCLUDING ALL)", "CREATE TABLE c () INHERITS (t)"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.message, "cannot convert whole-row table reference", "{sql}");
        assert_eq!(
            error.detail.as_deref(),
            Some("Constraint \"t_check\" contains a whole-row reference to table \"t\"."),
            "{sql}"
        );
    }
    let sql = "CREATE TABLE g (a int, b text GENERATED ALWAYS AS (g::text) STORED)";
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!(error.message, "cannot use whole-row variable in column generation expression");
    assert_eq!(error.position, sql.find("g::text").map(|i| i as u32 + 1));
}
