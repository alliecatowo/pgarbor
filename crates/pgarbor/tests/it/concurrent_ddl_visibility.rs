//! What one session's DDL means for the others: utility statements see the catalog as it is now,
//! and another session's temporary tables are not read through their parents.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows};

fn open() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create(dir.path().join("t.db"), Default::default()).expect("database");
    (dir, db)
}

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

#[test]
fn set_role_finds_a_role_another_session_has_just_created() {
    let (_dir, db) = open();
    let (mut a, mut b) = (session(&db), session(&db));
    rows(&mut b, "SELECT 1");
    execute(&mut a, "CREATE ROLE late");
    execute(&mut b, "SET ROLE late");
}

#[test]
fn another_sessions_temporary_child_is_not_read_or_truncated() {
    let (_dir, db) = open();
    let (mut a, mut b) = (session(&db), session(&db));
    execute(&mut a, "CREATE TABLE p (a int)");
    execute(&mut a, "CREATE TEMP TABLE mine () INHERITS (p)");
    execute(&mut a, "INSERT INTO mine VALUES (1)");
    execute(&mut b, "CREATE TEMP TABLE theirs () INHERITS (p)");
    execute(&mut b, "INSERT INTO theirs VALUES (2)");
    assert_eq!(rows(&mut a, "SELECT a FROM p"), vec![vec![Datum::Int4(1)]]);
    execute(&mut a, "TRUNCATE p");
    assert_eq!(rows(&mut b, "SELECT a FROM p"), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn drop_index_concurrently_removes_the_index() {
    let (_dir, db) = open();
    let mut s = session(&db);
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE INDEX t_a ON t (a)");
    execute(&mut s, "DROP INDEX CONCURRENTLY t_a");
    assert_eq!(rows(&mut s, "SELECT to_regclass('t_a') IS NULL"), vec![vec![Datum::Bool(true)]]);
}
