//! What a user moved into `pg_catalog` is still the user's to drop (PostgreSQL `IsSystemClass`), while the
//! catalogs themselves are not. Answers are PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_table_moved_into_pg_catalog_can_be_dropped() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for statement in ["SET allow_system_table_mods = on", "CREATE TABLE mt (a int)", "ALTER TABLE mt SET SCHEMA pg_catalog"] {
        execute(&mut s, statement);
    }
    assert_eq!(seen(&mut s, "DROP TABLE pg_catalog.mt"), "");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_class WHERE relname = 'mt'"), "0");
    assert_eq!(seen(&mut s, "DROP TABLE pg_catalog.pg_class"), "42501 permission denied: \"pg_class\" is a system catalog");
}
