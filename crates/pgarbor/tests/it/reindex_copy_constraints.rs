//! The copy REINDEX CONCURRENTLY has left of one deferrable constraint is checked with that constraint
//! only.
use crate::support::{execute, seen, session};
use pgarbor::{Database, OpenOptions, Session, SessionOptions};

/// The row (1, 2) takes a key of `a` and one of `b` for a while. Once the first is free, `a` can be
/// checked while `b` still has two rows with one key.
fn duplicate_under_b_alone(s: &mut Session) {
    execute(s, "BEGIN");
    execute(s, "SET CONSTRAINTS ALL DEFERRED");
    execute(s, "INSERT INTO t VALUES (1, 2)");
    execute(s, "DELETE FROM t WHERE a = 1 AND b = 1");
    assert_eq!(seen(s, "SET CONSTRAINTS a IMMEDIATE"), "");
    execute(s, "DELETE FROM t WHERE a = 2");
    assert_eq!(seen(s, "SET CONSTRAINTS ALL IMMEDIATE"), "");
    execute(s, "COMMIT");
    assert_eq!(seen(s, "SELECT a, b FROM t ORDER BY 1"), "1|2");
}

#[test]
fn set_constraints_immediate_leaves_the_index_copy_of_another_constraint_alone() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut old = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(a int, b int, CONSTRAINT a UNIQUE(a) DEFERRABLE, CONSTRAINT b UNIQUE(b) DEFERRABLE)");
    execute(&mut a, "CREATE TABLE other(x int)");
    execute(&mut a, "INSERT INTO t VALUES (1, 1), (2, 2)");
    // An older snapshot keeps the copy from becoming valid, and the timeout leaves it behind, ready.
    execute(&mut old, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    execute(&mut old, "SELECT count(*) FROM other");
    execute(&mut a, "SET statement_timeout = '1s'");
    assert_eq!(seen(&mut a, "REINDEX INDEX CONCURRENTLY b"), "57014 canceling statement due to statement timeout");
    execute(&mut a, "SET statement_timeout = 0");
    execute(&mut old, "COMMIT");
    assert_eq!(
        seen(
            &mut a,
            "SELECT c.relname, i.indisready, i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = indexrelid \
             WHERE indrelid = 't'::regclass ORDER BY 1"
        ),
        "a|t|t; b|t|t; b_ccnew|t|f"
    );
    duplicate_under_b_alone(&mut a);
}

/// `tests/fixtures/index-copy-899b.pga` was written by the build of commit 899b: constraints `a` and `b`,
/// and the copy `b_ccnew` that a cancelled REINDEX CONCURRENTLY left, which records no index it stands in
/// for.
#[test]
fn a_copy_left_by_an_older_build_is_not_checked_with_another_constraint() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/index-copy-899b.pga"), &path).expect("copy");
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut a = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(seen(&mut a, "SELECT relname FROM pg_class WHERE relname = 'b_ccnew'"), "b_ccnew");
    duplicate_under_b_alone(&mut a);
}
