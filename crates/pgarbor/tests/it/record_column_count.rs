//! Records of different composite types are compared by column count first, as `record_cmp` does.
use crate::support::{execute, session};
use pgarbor::Database;

#[test]
fn record_operators_check_column_count_before_column_types() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE testtype1 AS (a int, b int)");
    execute(&mut s, "CREATE TYPE testtype5 AS (a int)");
    let error = s.simple_query("SELECT row(1, 2)::testtype1 < row(1)::testtype5").expect_err("column counts differ");
    assert_eq!(error.sqlstate.code(), "42804");
    assert_eq!(error.message, "cannot compare record types with different numbers of columns");
}
