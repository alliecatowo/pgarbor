//! Arrays of records with fields of type unknown have no equality (expected values from PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{session, seen};

#[test]
fn record_array_equality_needs_the_field_types() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let refused = "42883 could not identify an equality operator for type unknown";
    assert_eq!(seen(&mut s, "SELECT array[row('a')] = array[row('a')]"), refused);
    assert_eq!(seen(&mut s, "SELECT array[row(1, 'a')] <> array[row(1, 'a')]"), refused);
    assert_eq!(seen(&mut s, "SELECT array[row('a')] = array[row('b'), row('c')]"), "f");
}
