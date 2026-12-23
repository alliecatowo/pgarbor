//! A FOR UPDATE cursor passes over rows its own transaction rewrote after it opened, and
//! ON DELETE SET DEFAULT assignment-casts the column default.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Datum};

#[test]
fn for_update_cursor_skips_rows_rewritten_since_open() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int PRIMARY KEY, b int)");
    execute(s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4)");
    execute(s, "BEGIN");
    execute(s, "DECLARE c CURSOR FOR SELECT a FROM t ORDER BY a FOR UPDATE");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(1)]]);
    execute(s, "UPDATE t SET b = b WHERE a = 2");
    execute(s, "DELETE FROM t WHERE a = 3");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(4)]]);
    execute(s, "COMMIT");
}

#[test]
fn set_default_casts_sequence_value_to_column_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE SEQUENCE q");
    execute(s, "CREATE TABLE p(a int PRIMARY KEY)");
    execute(s, "CREATE TABLE c(a smallint DEFAULT nextval('q') REFERENCES p ON DELETE SET DEFAULT)");
    execute(s, "INSERT INTO p VALUES (1), (2)");
    execute(s, "INSERT INTO c VALUES (2)");
    execute(s, "DELETE FROM p WHERE a = 2");
    assert_eq!(rows(s, "SELECT a FROM c"), vec![vec![Datum::Int2(1)]]);
}

/// A row the cursor has not reached yet is not dropped. Results from PostgreSQL 18.6.
#[test]
fn for_update_cursor_keeps_rows_a_savepoint_rollback_restores() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t VALUES (1), (2), (3), (4), (5)");
    execute(s, "BEGIN");
    execute(s, "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(1)]]);
    execute(s, "SAVEPOINT p");
    execute(s, "DELETE FROM t WHERE a IN (2, 4)");
    execute(s, "MOVE FORWARD 0 IN c");
    execute(s, "ROLLBACK TO p");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(2)]]);
    execute(s, "SAVEPOINT q");
    execute(s, "DELETE FROM t WHERE a = 4");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(3)]]);
    execute(s, "ROLLBACK TO q");
    assert_eq!(rows(s, "FETCH ALL FROM c"), vec![vec![Datum::Int4(4)], vec![Datum::Int4(5)]]);
    execute(s, "COMMIT");
}

/// A long run of rewritten rows is passed over in one fetch. Results from PostgreSQL 18.6.
#[test]
fn for_update_cursor_passes_over_a_long_run_of_rewritten_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT generate_series(1, 1000)");
    execute(s, "BEGIN");
    execute(s, "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(1)]]);
    execute(s, "SAVEPOINT p");
    execute(s, "DELETE FROM t WHERE a BETWEEN 2 AND 900");
    assert_eq!(rows(s, "FETCH 2 FROM c"), vec![vec![Datum::Int4(901)], vec![Datum::Int4(902)]]);
    execute(s, "ROLLBACK TO p");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(903)]]);
    execute(s, "COMMIT");
}
