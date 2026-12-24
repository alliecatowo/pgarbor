//! The predefined data roles hold privileges on relations only: `pg_read_all_data` and
//! `pg_write_all_data` give nothing on a large object (PostgreSQL 18, `pg_largeobject_aclmask_snapshot`).

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn data_roles_do_not_reach_large_objects() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE rd",
        "CREATE ROLE wr",
        "GRANT pg_read_all_data TO rd",
        "GRANT pg_write_all_data TO wr",
        "CREATE TABLE t(a int)",
        "SELECT lo_create(1008)",
    ] {
        execute(&mut s, sql);
    }
    // Relations keep the data roles' privileges.
    assert_eq!(seen(&mut s, "SELECT has_table_privilege('rd', 't', 'SELECT')"), "t");
    assert_eq!(seen(&mut s, "SELECT has_table_privilege('wr', 't', 'INSERT')"), "t");
    // Large objects do not.
    assert_eq!(seen(&mut s, "SELECT has_largeobject_privilege('rd', 1008, 'SELECT')"), "f");
    assert_eq!(seen(&mut s, "SELECT has_largeobject_privilege('wr', 1008, 'UPDATE')"), "f");
    // Nor when the object is opened.
    execute(&mut s, "GRANT pg_write_all_data TO rd");
    execute(&mut s, "SET ROLE rd");
    for sql in ["SELECT lo_get(1008)", "SELECT lo_put(1008, 0, 'zzz')"] {
        assert_eq!(seen(&mut s, sql), "42501 permission denied for large object 1008");
    }
}

#[test]
fn default_privileges_record_shared_dependencies() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE ROLE u2", "CREATE ROLE u3", "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO u2, u3"] {
        execute(&mut s, sql);
    }
    // PostgreSQL 18 records one 'a' row per grantee of the default ACL (the owner is pinned).
    let sql = "SELECT count(*) FROM pg_shdepend WHERE deptype = 'a' AND refobjid = 'u2'::regrole AND classid = 'pg_default_acl'::regclass";
    assert_eq!(seen(&mut s, sql), "1");
}
