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
    error.message.clone()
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

#[test]
fn a_child_binds_the_check_again() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE parent (a int)",
        "CREATE TABLE child (parent int) INHERITS (parent)",
        "CREATE TABLE grandchild () INHERITS (child)",
        "ALTER TABLE parent ADD CONSTRAINT c CHECK (parent IS NOT NULL)",
        "INSERT INTO child VALUES (NULL, 1)",
    ]);
    violation(&mut s, "INSERT INTO parent VALUES (NULL)");
    violation(&mut s, "INSERT INTO child VALUES (1, NULL)");
    violation(&mut s, "INSERT INTO grandchild VALUES (1, NULL)");
    assert_rows(
        &mut s,
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'parent'::regclass",
        "VALUES ('CHECK ((parent.* IS NOT NULL))')",
    );
    for table in ["child", "grandchild"] {
        assert_rows(
            &mut s,
            &format!("SELECT pg_get_constraintdef(oid), conkey::text FROM pg_constraint WHERE conrelid = '{table}'::regclass"),
            "VALUES ('CHECK ((parent IS NOT NULL))', '{2}')",
        );
    }
    run(&mut s, &["CREATE TABLE q (a int)", "CREATE TABLE r () INHERITS (q)"]);
    for (sql, code, message) in [
        ("ALTER TABLE q ADD CHECK (q IS NOT NULL)", "42703", "column \"q\" does not exist"),
        ("ALTER TABLE q ADD CHECK (q.* IS NOT NULL)", "42P01", "missing FROM-clause entry for table \"q\""),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.to_string().as_str(), error.message.as_str()), (code, message), "{sql}");
    }
}

#[test]
fn null_tests_skip_dropped_attributes_and_not_columns_named_like_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE t (\"........pg.dropped.keep\" int, g int GENERATED ALWAYS AS (NULL::int) VIRTUAL)",
        "INSERT INTO t VALUES (1)",
        "CREATE TABLE u (a int, b int)",
        "INSERT INTO u VALUES (1, NULL)",
        "ALTER TABLE u DROP COLUMN b",
        "CREATE TABLE w (x u)",
        "INSERT INTO w SELECT u FROM u",
    ]);
    assert_rows(&mut s, "SELECT t IS NULL, t IS NOT NULL FROM t", "VALUES (false, false)");
    assert_rows(&mut s, "SELECT u IS NULL, u IS NOT NULL FROM u", "VALUES (false, true)");
    assert_rows(&mut s, "SELECT x IS NULL, x IS NOT NULL FROM w", "VALUES (false, true)");
}
