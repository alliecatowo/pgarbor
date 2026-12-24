//! Composite values that outlive a change of their row type, as PostgreSQL 18.7 reports them.
mod support;

use pgarbor::Database;
use support::{execute, seen, session};

const STALE: &str = "22P07 row type of datum tuple was altered after the datum's creation";

#[test]
fn a_cursor_row_is_refused_once_a_field_changed_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b bytea)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE c CURSOR FOR SELECT '(1,\\\\x41)'::t FROM generate_series(1, 2)");
    execute(&mut s, "ALTER TYPE t ALTER ATTRIBUTE b TYPE text");
    assert_eq!(seen(&mut s, "FETCH ALL FROM c"), STALE);
    execute(&mut s, "ROLLBACK");
}

#[test]
fn an_added_attribute_leaves_earlier_values_readable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b bytea)");
    execute(&mut s, "CREATE TABLE r (v t)");
    execute(&mut s, "INSERT INTO r VALUES (ROW(1, 'x'))");
    execute(&mut s, "ALTER TYPE t ADD ATTRIBUTE c text");
    assert_eq!(seen(&mut s, "SELECT v::text, (v).b::text FROM r"), "(1,\"\\\\x78\",)|\\x78");
}
