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

#[test]
fn rename_constraint_supplied_by_a_parent_outside_the_tree_is_rejected() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p1 (a int NOT NULL, CONSTRAINT c CHECK (a > 0))");
    execute(&mut s, "CREATE TABLE p2 (a int NOT NULL, CONSTRAINT c CHECK (a > 0))");
    execute(&mut s, "CREATE TABLE k () INHERITS (p1, p2)");
    for (sql, name) in [
        ("ALTER TABLE p1 RENAME CONSTRAINT c TO d", "c"),
        ("ALTER TABLE p2 RENAME CONSTRAINT c TO d", "c"),
        ("ALTER TABLE p1 RENAME CONSTRAINT p1_a_not_null TO d", "p1_a_not_null"),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "42P16", "{sql}");
        assert_eq!(error.message, format!("cannot rename inherited constraint \"{name}\""));
    }

    // Every supplier is inside the tree of a diamond's root.
    execute(&mut s, "CREATE TABLE t (a int, CONSTRAINT e CHECK (a > 0))");
    execute(&mut s, "CREATE TABLE l () INHERITS (t)");
    execute(&mut s, "CREATE TABLE r () INHERITS (t)");
    execute(&mut s, "CREATE TABLE b () INHERITS (l, r)");
    execute(&mut s, "ALTER TABLE t RENAME CONSTRAINT e TO f");
    let names = "SELECT count(*) FROM pg_constraint WHERE conname = 'f'";
    assert_eq!(rows(&mut s, names), vec![vec![Datum::Int8(4)]]);
}
