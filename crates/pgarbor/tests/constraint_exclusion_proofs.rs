//! Which tables `constraint_exclusion` leaves out. The rows and plans are PostgreSQL 18.7's.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn lines(s: &mut pgarbor::Session, sql: &str) -> Vec<Datum> {
    rows(s, sql).into_iter().flatten().collect()
}

/// A row whose value is NULL passes a CHECK, so the CHECK does not prove that there is none.
#[test]
fn a_check_does_not_exclude_the_rows_that_are_null() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int, b int);
        CREATE TABLE ch (CHECK (a > 0)) INHERITS (p);
        INSERT INTO ch VALUES (NULL, 1), (3, 2)");
    assert_eq!(rows(&mut s, "SELECT * FROM p WHERE a IS NULL"), [vec![Datum::Null, Datum::Int4(1)]]);
}

#[test]
fn on_looks_at_a_table_the_query_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l (a int, b int) PARTITION BY LIST (a);
        CREATE TABLE l1 PARTITION OF l FOR VALUES IN (1);
        CREATE TABLE n (b int CHECK (b IS NULL OR b = 5));
        SET constraint_exclusion = on");
    let never = ["Result", "  One-Time Filter: false"].map(Datum::text);
    assert_eq!(lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM l1 WHERE a = 2"), never);
    assert_eq!(lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM n WHERE b = 6"), never);
}

/// Two constants of one equivalence class that differ leave no row, whatever the setting.
#[test]
fn contradicting_constants_make_a_result_without_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int); INSERT INTO t VALUES (1, 1), (2, 2)");
    let never = ["Result", "  One-Time Filter: false"].map(Datum::text);
    assert_eq!(lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE a = 1 AND a = 2"), never);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t WHERE a = 1 AND a = 2"), [vec![Datum::Int8(0)]]);
}
