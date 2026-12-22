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
