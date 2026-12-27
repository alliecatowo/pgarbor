//! A foreign key that names its referenced columns takes the first matching unique index in OID order,
//! as PostgreSQL 18.6 does, so a temporal primary key created later does not take its place.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

const PARENT: &str = "CREATE TABLE parent (id int4range, p int4range)";
const TEMPORAL_PK: &str = "ALTER TABLE parent ADD CONSTRAINT parent_pk PRIMARY KEY (id, p WITHOUT OVERLAPS)";
const ORDINARY: &str = "CREATE UNIQUE INDEX parent_k ON parent (id, p)";
const CHILD: &str = "CREATE TABLE child (c_id int4range, c_p int4range, FOREIGN KEY (c_id, c_p) REFERENCES parent(id, p))";

#[test]
fn an_ordinary_unique_index_older_than_the_temporal_key_is_the_target() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, PARENT);
    execute(&mut s, ORDINARY);
    execute(&mut s, TEMPORAL_PK);
    // PostgreSQL 18.6: the unique index has the lower OID, so the foreign key is accepted.
    execute(&mut s, CHILD);
}

#[test]
fn a_temporal_key_older_than_the_ordinary_index_is_the_target_and_needs_period() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, PARENT);
    execute(&mut s, TEMPORAL_PK);
    execute(&mut s, ORDINARY);
    // PostgreSQL 18.6: the temporal key has the lower OID, so the reference must use PERIOD.
    let e = s.simple_query(CHILD).expect_err(CHILD);
    assert_eq!(e.sqlstate.code(), "42830");
    assert_eq!(e.message, "foreign key must use PERIOD when referencing a primary key using WITHOUT OVERLAPS");
}
