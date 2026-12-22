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
#[ignore = "bug: RENAME COLUMN leaves CHECK text stale; every later read or write of the table fails"]
fn column_rename_rewrites_check_constraint() {
    let (_db, mut s) = renamed();
    execute(&mut s, "INSERT INTO t VALUES (1, 'x')");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'b_set'"),
        [[Datum::Text("CHECK ((bb <> ''::text))".into())]]
    );
}
