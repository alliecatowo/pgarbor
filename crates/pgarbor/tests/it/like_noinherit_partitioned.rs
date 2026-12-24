//! CREATE TABLE ... (LIKE ...) PARTITION BY copies a NOT NULL NO INHERIT of its source and refuses it
//! while parsing, so the message is the not-null one even when the source also has a NO INHERIT CHECK.
//! Recorded from PostgreSQL 18.7 (create_table_like).
use crate::support::*;
use pgarbor::Database;

#[test]
fn like_copy_of_a_not_null_no_inherit_into_a_partitioned_table_is_refused_as_not_null() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE src (a int CONSTRAINT src_a_check CHECK (a > 0) NO INHERIT, c int NOT NULL NO INHERIT)");
    let err = s.simple_query("CREATE TABLE dst (LIKE src INCLUDING ALL) PARTITION BY LIST (a)").unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("0A000", "not-null constraints on partitioned tables cannot be NO INHERIT")
    );
    execute(&mut s, "ALTER TABLE src ALTER COLUMN c DROP NOT NULL");
    let err = s.simple_query("CREATE TABLE dst (LIKE src INCLUDING ALL) PARTITION BY LIST (a)").unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("42P16", "cannot add NO INHERIT constraint to partitioned table \"dst\"")
    );
}
