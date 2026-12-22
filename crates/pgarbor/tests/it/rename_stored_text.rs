//! A column rename reaches the text of stored expressions and view queries.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn renamed() -> (Database, pgarbor::Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b text CONSTRAINT b_set CHECK (b <> ''))");
    execute(&mut s, "CREATE VIEW v AS SELECT a, b AS b FROM t");
    execute(&mut s, "ALTER TABLE t RENAME COLUMN b TO bb");
    (db, s)
}

#[test]
fn column_rename_rewrites_view_text() {
    let (_db, mut s) = renamed();
    assert_eq!(
        rows(&mut s, "SELECT pg_get_viewdef('v')"),
        [[Datum::Text(" SELECT a,\n    bb AS b\n   FROM t;".into())]]
    );
}

#[test]
fn column_rename_rewrites_check_constraint() {
    let (_db, mut s) = renamed();
    execute(&mut s, "INSERT INTO t VALUES (1, 'x')");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'b_set'"),
        [[Datum::Text("CHECK ((bb <> ''::text))".into())]]
    );
}

#[test]
fn column_rename_keeps_create_table_check_usable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int CHECK (a > 0), b int, CHECK (a < b))");
    execute(&mut s, "ALTER TABLE t RENAME a TO x");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    let error = s.simple_query("INSERT INTO t VALUES (-1, 2)").expect_err("check violation");
    assert_eq!(error.sqlstate.code(), "23514");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass ORDER BY conname"),
        [[Datum::Text("CHECK ((x > 0))".into())], [Datum::Text("CHECK ((x < b))".into())]]
    );
}

#[test]
fn column_rename_respects_parents_outside_the_renamed_tree() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int)");
    execute(&mut s, "CREATE TABLE q(a int)");
    execute(&mut s, "CREATE TABLE c() INHERITS (p, q)");
    for (sql, message) in [
        ("ALTER TABLE p RENAME a TO b", "cannot rename inherited column \"a\""),
        ("ALTER TABLE ONLY p RENAME a TO b", "inherited column \"a\" must be renamed in child tables too"),
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42P16", message));
    }
    execute(&mut s, "SELECT a FROM p UNION ALL SELECT a FROM c");
    // A diamond whose parents are all in the tree renames as a whole.
    execute(&mut s, "CREATE TABLE g(a int)");
    execute(&mut s, "CREATE TABLE h() INHERITS (g)");
    execute(&mut s, "CREATE TABLE i() INHERITS (g)");
    execute(&mut s, "CREATE TABLE j() INHERITS (h, i)");
    execute(&mut s, "ALTER TABLE g RENAME a TO b");
    execute(&mut s, "SELECT b FROM h UNION ALL SELECT b FROM i UNION ALL SELECT b FROM j");
}
