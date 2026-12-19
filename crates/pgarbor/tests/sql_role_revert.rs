//! SET ROLE / SET SESSION AUTHORIZATION follow transaction and savepoint boundaries (issue #84).

mod support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn identity(s: &mut Session) -> (String, String) {
    let text = |d: &Datum| match d {
        Datum::Text(t) => t.clone(),
        other => panic!("expected a name, got {other:?}"),
    };
    let out = rows(s, "SELECT session_user::text, current_user::text");
    (text(&out[0][0]), text(&out[0][1]))
}

fn setup() -> (Database, Session, String) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a");
    execute(&mut s, "CREATE ROLE b");
    let boot = identity(&mut s).0;
    (db, s, boot)
}

fn pair(session_user: &str, current_user: &str) -> (String, String) {
    (session_user.to_string(), current_user.to_string())
}

#[test]
fn rollback_restores_role_and_commit_keeps_it() {
    let (_db, mut s, boot) = setup();
    for sql in ["BEGIN", "SET ROLE a", "ROLLBACK"] {
        execute(&mut s, sql);
    }
    assert_eq!(identity(&mut s), pair(&boot, &boot));
    for sql in ["BEGIN", "SET ROLE a", "COMMIT"] {
        execute(&mut s, sql);
    }
    assert_eq!(identity(&mut s), pair(&boot, "a"));
}

#[test]
fn local_overrides_end_with_the_transaction() {
    let (_db, mut s, boot) = setup();
    execute(&mut s, "SET LOCAL ROLE a");
    assert_eq!(identity(&mut s), pair(&boot, &boot));
    for sql in ["BEGIN", "SET ROLE a", "SET LOCAL ROLE b"] {
        execute(&mut s, sql);
    }
    assert_eq!(identity(&mut s), pair(&boot, "b"));
    execute(&mut s, "COMMIT");
    assert_eq!(identity(&mut s), pair(&boot, "a"));
    for sql in ["RESET ROLE", "BEGIN", "SET LOCAL SESSION AUTHORIZATION a", "COMMIT"] {
        execute(&mut s, sql);
    }
    assert_eq!(identity(&mut s), pair(&boot, &boot));
}

#[test]
fn savepoint_rollback_restores_session_authorization_and_privileges() {
    let (_db, mut s, boot) = setup();
    execute(&mut s, "CREATE TABLE secret(id int)");
    execute(&mut s, "GRANT SELECT ON secret TO a");
    for sql in ["BEGIN", "SET SESSION AUTHORIZATION a", "SAVEPOINT s1", "SET SESSION AUTHORIZATION b"] {
        execute(&mut s, sql);
    }
    assert_eq!(identity(&mut s), pair("b", "b"));
    execute(&mut s, "ROLLBACK TO SAVEPOINT s1");
    assert_eq!(identity(&mut s), pair("a", "a"));
    execute(&mut s, "SELECT * FROM secret");
    execute(&mut s, "ROLLBACK");
    assert_eq!(identity(&mut s), pair(&boot, &boot));

    for sql in ["SET ROLE b", "BEGIN", "SET ROLE a", "ROLLBACK"] {
        execute(&mut s, sql);
    }
    assert_eq!(identity(&mut s), pair(&boot, "b"));
    let err = s.simple_query("SELECT * FROM secret").expect_err("role b has no SELECT");
    assert_eq!(err.sqlstate.code(), "42501");
}

#[test]
fn rollback_forgets_superuser_status_granted_inside_the_transaction() {
    let (_db, mut s, boot) = setup();
    // Once with the role slot changed by the unwind, once with it left as it was.
    for role_already_set in [false, true] {
        execute(&mut s, "SET ROLE a");
        if !role_already_set {
            execute(&mut s, "RESET ROLE");
        }
        for sql in ["BEGIN", "RESET ROLE", "ALTER ROLE a SUPERUSER", "SELECT 1", "SET ROLE a", "ROLLBACK"] {
            execute(&mut s, sql);
        }
        if !role_already_set {
            execute(&mut s, "SET ROLE a");
        }
        assert_eq!(identity(&mut s), pair(&boot, "a"));
        let err = s.simple_query("SET session_replication_role = replica").expect_err("a is not a superuser");
        assert_eq!(err.sqlstate.code(), "42501");
        execute(&mut s, "RESET ROLE");
    }
}

#[test]
fn savepoint_rollback_and_abort_forget_role_attribute_changes() {
    let (_db, mut s, _boot) = setup();
    execute(&mut s, "SET ROLE a");
    for sql in ["BEGIN", "RESET ROLE", "SAVEPOINT s1", "ALTER ROLE a SUPERUSER", "SET ROLE a", "ROLLBACK TO s1"] {
        execute(&mut s, sql);
    }
    // The savepoint restored the role to none; select it again before committing.
    execute(&mut s, "SET ROLE a");
    execute(&mut s, "COMMIT");
    let err = s.simple_query("SET session_replication_role = replica").expect_err("a is not a superuser");
    assert_eq!(err.sqlstate.code(), "42501");
}

#[test]
fn a_restored_role_that_no_longer_exists_grants_nothing() {
    let (db, mut s, _boot) = setup();
    execute(&mut s, "CREATE TABLE secret(id int)");
    execute(&mut s, "GRANT SELECT ON secret TO a, b");
    execute(&mut s, "SET ROLE a");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SET ROLE b");
    execute(&mut session(&db, "main"), "ALTER ROLE a RENAME TO renamed");
    execute(&mut s, "ROLLBACK");
    let err = s.simple_query("SELECT * FROM secret").expect_err("the restored role is gone");
    assert_eq!(err.sqlstate.code(), "42501");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "SELECT * FROM secret");
}

#[test]
fn a_role_whose_slot_did_not_change_survives_a_concurrent_rename() {
    let (db, mut s, boot) = setup();
    execute(&mut s, "GRANT b TO a");
    execute(&mut s, "SET SESSION AUTHORIZATION a");
    // Commit that changes only the role slot, then an abort that changes neither.
    for (end, renamed) in [("COMMIT", "a2"), ("ROLLBACK", "a3")] {
        execute(&mut s, "BEGIN");
        if end == "COMMIT" {
            execute(&mut s, "SET LOCAL ROLE b");
        }
        let old = identity(&mut s).0;
        execute(&mut session(&db, "main"), &format!("ALTER ROLE {old} RENAME TO {renamed}"));
        execute(&mut s, end);
        assert_eq!(identity(&mut s), pair(renamed, renamed));
    }
    execute(&mut s, "RESET SESSION AUTHORIZATION");
    assert_eq!(identity(&mut s), pair(&boot, &boot));
}
