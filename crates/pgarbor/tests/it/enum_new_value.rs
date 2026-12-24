//! A label added to an enum is not used before its transaction commits (PG `check_safe_enum_use`).

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn rollback_to_savepoint_keeps_new_labels_unsafe() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE TYPE bogus AS ENUM ('good')", "BEGIN", "ALTER TYPE bogus ADD VALUE 'new'", "SAVEPOINT x", "ROLLBACK TO x"] {
        execute(&mut s, sql);
    }
    let error = s.simple_query("SELECT 'new'::bogus").expect_err("unsafe use");
    assert_eq!(error.message, "unsafe use of new value \"new\" of enum type bogus");
}
