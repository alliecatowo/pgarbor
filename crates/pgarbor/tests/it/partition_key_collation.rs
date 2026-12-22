//! A collated partition key column stays a column key (expected values from PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, rows, session};

#[test]
fn collated_key_column_deparses_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(a text) PARTITION BY RANGE (a COLLATE \"C\")");
    let actual = rows(s, "SELECT pg_get_partkeydef('p'::regclass)");
    let expected = rows(s, "SELECT 'RANGE (a COLLATE \"C\")'::text");
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
}
