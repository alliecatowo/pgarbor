//! Inherited NOT NULL bookkeeping. Expected results are PostgreSQL 18.6's.
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn added_not_null_column_counts_each_inheritance_edge_once() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a(x int); CREATE TABLE b() INHERITS(a); CREATE TABLE c() INHERITS(b);
        ALTER TABLE c ADD COLUMN z int; ALTER TABLE a ADD COLUMN z int NOT NULL");
    let counts = "SELECT coninhcount FROM pg_constraint
        WHERE contype = 'n' AND conrelid IN ('b'::regclass, 'c'::regclass)";
    assert_eq!(rows(&mut s, counts), vec![vec![Datum::Int2(1)]; 2]);
    execute(&mut s, "ALTER TABLE a ALTER z DROP NOT NULL; INSERT INTO c VALUES (1, NULL)");
    assert!(rows(&mut s, counts).is_empty());
}
