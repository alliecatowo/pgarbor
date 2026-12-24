//! ALTER COLUMN TYPE to a composite that would hold rows of the table itself (PG `CheckAttributeType`).
use crate::support::*;
use pgarbor::Database;

#[test]
fn altering_a_column_to_a_type_holding_the_table_refuses_before_the_cast() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE recur1 (f1 int, f2 int); CREATE TABLE recur2 (f1 int, f2 recur1)");
    let error = s.simple_query("ALTER TABLE recur1 ALTER COLUMN f2 TYPE recur2").expect_err("recursive containment");
    assert_eq!(error.sqlstate.code(), "42P16");
    assert_eq!(error.message, "composite type recur1 cannot be made a member of itself");
}
