//! Who may act on a role or on what it owns. Expected behavior is PostgreSQL 18's.
use crate::support;

use pgarbor::{Database, Session};
use support::{execute, session};

/// The error of `sql`: SQLSTATE, message and detail.
fn refused(s: &mut Session, sql: &str) -> (String, String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message, e.detail.unwrap_or_default())
}

#[test]
fn what_the_system_owns_is_neither_reassigned_nor_dropped() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE d; CREATE ROLE e; CREATE TABLE kept (a int)");
    for (sql, what) in [
        ("REASSIGN OWNED BY postgres TO d", "reassign ownership of objects owned by role postgres"),
        ("REASSIGN OWNED BY e, pg_monitor TO d", "reassign ownership of objects owned by role pg_monitor"),
        ("DROP OWNED BY postgres", "drop objects owned by role postgres"),
        ("DROP OWNED BY e, pg_monitor CASCADE", "drop objects owned by role pg_monitor"),
    ] {
        let message = format!("cannot {what} because they are required by the database system");
        assert_eq!(refused(&mut s, sql), ("2BP01".into(), message, String::new()), "{sql}");
    }
    execute(&mut s, "TABLE kept");
    // Rights are looked at first, and the message names the command.
    execute(&mut s, "SET ROLE e");
    for (sql, verb, detail) in [
        ("DROP OWNED BY postgres", "drop", "Only roles with privileges of role \"postgres\" may drop objects owned by it."),
        ("REASSIGN OWNED BY e TO d", "reassign", "Only roles with privileges of role \"d\" may reassign objects to it."),
    ] {
        assert_eq!(refused(&mut s, sql), ("42501".into(), format!("permission denied to {verb} objects"), detail.into()), "{sql}");
    }
}

#[test]
fn comment_on_role_needs_createrole_and_the_admin_option() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a CREATEROLE; CREATE ROLE z; CREATE ROLE su SUPERUSER; CREATE ROLE q; GRANT z TO q WITH ADMIN OPTION");
    execute(&mut s, "SET ROLE a; CREATE ROLE b; COMMENT ON ROLE b IS 'mine'");
    let admin_on = |role: &str| format!("The current user must have the ADMIN option on role \"{role}\".");
    for (role, detail) in [
        ("a", admin_on("a")),
        ("z", admin_on("z")),
        ("pg_monitor", admin_on("pg_monitor")),
        ("su", "The current user must have the SUPERUSER attribute.".into()),
    ] {
        let sql = format!("COMMENT ON ROLE {role} IS 'x'");
        assert_eq!(refused(&mut s, &sql), ("42501".into(), "permission denied".into(), detail), "{sql}");
    }
    execute(&mut s, "RESET ROLE; SET ROLE q");
    let detail = "The current user must have the CREATEROLE attribute.".to_string();
    assert_eq!(refused(&mut s, "COMMENT ON ROLE z IS 'x'"), ("42501".into(), "permission denied".into(), detail));
    execute(&mut s, "RESET ROLE; GRANT pg_monitor TO a WITH ADMIN OPTION; SET ROLE a; COMMENT ON ROLE pg_monitor IS 'x'");
}

#[test]
fn a_granted_role_is_a_name() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a; CREATE ROLE c");
    for sql in ["GRANT current_user TO c", "REVOKE ADMIN OPTION FOR session_user FROM a", "COMMENT ON ROLE current_user IS 'x'"] {
        assert_eq!(refused(&mut s, sql).0, "42601", "{sql}");
    }
    let columns = "column names cannot be included in GRANT/REVOKE ROLE".to_string();
    assert_eq!(refused(&mut s, "GRANT a (x) TO c"), ("0LP01".into(), columns, String::new()));
    execute(&mut s, "GRANT a TO current_user; ALTER ROLE ALL SET work_mem = '5MB'");
}
