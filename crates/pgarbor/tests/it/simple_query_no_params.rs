//! A `$n` in a simple Query message has no parameter values: PostgreSQL analyzes the string with zero
//! parameter types (`exec_simple_query`), so the reference is 42P02 at parse analysis. Messages are
//! PostgreSQL 18.6's (oracle).

use pgarbor::{Database, SessionOptions};
use pgarbor_common::PgError;

fn error_of(sql: &str) -> PgError {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(sql).expect_err("refused")
}

#[test]
fn parameter_in_simple_query_is_no_such_parameter() {
    let e = error_of("SELECT $1, $2");
    assert_eq!(e.message, "there is no parameter $1");
    assert_eq!(e.sqlstate.to_string(), "42P02");
}

#[test]
fn parameter_in_simple_insert_is_no_such_parameter() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(a int)").expect("create table");
    let e = s.simple_query("INSERT INTO t VALUES ($1)").expect_err("refused");
    assert_eq!(e.message, "there is no parameter $1");
    assert_eq!(e.sqlstate.to_string(), "42P02");
}
