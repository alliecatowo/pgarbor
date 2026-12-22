//! What a session remembers between statements. Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

/// SQLSTATE and message of the error `sql` fails with.
fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message)
}

fn is_error(s: &mut Session, sql: &str, state: &str, message: &str) {
    assert_eq!(error(s, sql), (state.to_string(), message.to_string()), "{sql}");
}

#[test]
fn lastval_ends_with_its_sequence_and_needs_a_right_on_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "CREATE SEQUENCE q");
    execute(&mut s, "SELECT nextval('q')");
    execute(&mut s, "SET ROLE reader");
    is_error(&mut s, "SELECT lastval()", "42501", "permission denied for sequence q");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DROP SEQUENCE q");
    is_error(&mut s, "SELECT lastval()", "55000", "lastval is not yet defined in this session");
    execute(&mut s, "ROLLBACK");
    assert_eq!(rows(&mut s, "SELECT lastval()"), [[Datum::Int8(1)]]);
    execute(&mut s, "DROP SEQUENCE q");
    is_error(&mut s, "SELECT lastval()", "55000", "lastval is not yet defined in this session");
}
