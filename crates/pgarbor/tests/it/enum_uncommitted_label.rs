//! A label added to an existing enum is unusable until its transaction commits (issue #74).

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE colors AS ENUM ('red', 'green')");
    (db, s)
}

fn assert_unsafe(s: &mut Session, sql: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!(err.sqlstate.code(), "55P04", "{sql}: {err:?}");
    assert_eq!(err.message, "unsafe use of new value \"teal\" of enum type colors");
}

#[test]
fn new_label_is_unusable_until_commit() {
    let (_db, mut s) = setup();
    for sql in [
        "SELECT 'teal'::colors",
        "SELECT '{teal}'::colors[]",
        "SELECT enum_last(NULL::colors)",
        "SELECT enum_range(NULL::colors)",
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, "ALTER TYPE colors ADD VALUE 'teal'");
        execute(&mut s, "SELECT 'red'::colors, enum_first(NULL::colors)");
        assert_unsafe(&mut s, sql);
        execute(&mut s, "ROLLBACK");
    }
    assert_eq!(rows(&mut s, "SELECT enum_last(NULL::colors)::text"), vec![vec![Datum::Text("green".into())]]);

    execute(&mut s, "BEGIN; ALTER TYPE colors ADD VALUE 'teal'; COMMIT");
    assert_eq!(rows(&mut s, "SELECT 'teal'::colors::text"), vec![vec![Datum::Text("teal".into())]]);
}

#[test]
fn implicit_block_and_savepoints_count_as_uncommitted() {
    let (db, mut s) = setup();
    let err = s.simple_query("ALTER TYPE colors ADD VALUE 'teal'; SELECT 'teal'::colors").expect_err("same string");
    assert_eq!(err.sqlstate.code(), "55P04");

    execute(&mut s, "BEGIN");
    execute(&mut s, "SAVEPOINT a");
    execute(&mut s, "ALTER TYPE colors ADD VALUE 'teal'");
    execute(&mut s, "RELEASE SAVEPOINT a");
    assert_unsafe(&mut s, "SELECT 'teal'::colors");
    execute(&mut s, "ROLLBACK");

    execute(&mut s, "ALTER TYPE colors ADD VALUE 'teal'");
    execute(&mut session(&db, "main"), "SELECT 'teal'::colors");
}

#[test]
fn types_created_in_the_same_transaction_are_usable() {
    let (_db, mut s) = setup();
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TYPE shade AS ENUM ('dark')");
    execute(&mut s, "ALTER TYPE shade ADD VALUE 'light'");
    execute(&mut s, "SELECT 'light'::shade, enum_range(NULL::shade)");
    execute(&mut s, "COMMIT");
}
