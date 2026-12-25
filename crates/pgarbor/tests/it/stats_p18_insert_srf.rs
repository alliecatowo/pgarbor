//! PostgreSQL 18.6: a single-row INSERT ... VALUES may call set-returning functions (PG plans the
//! row as a target list), while a multi-row VALUES list may not.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn single_row_values_expands_set_returning_function_into_one_row_per_element() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (i int, t text)");
    execute(&mut s, "INSERT INTO t(i, t) VALUES (generate_series(1,3), repeat('ab', 2))");
    assert_eq!(
        rows(&mut s, "SELECT i, t FROM t ORDER BY i"),
        vec![
            vec![Datum::Int4(1), Datum::Text("abab".into())],
            vec![Datum::Int4(2), Datum::Text("abab".into())],
            vec![Datum::Int4(3), Datum::Text("abab".into())],
        ]
    );
    let e = s.simple_query("INSERT INTO t(i) VALUES (generate_series(1,2)), (5)").expect_err("multi-row");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", "set-returning functions are not allowed in VALUES"));
}
