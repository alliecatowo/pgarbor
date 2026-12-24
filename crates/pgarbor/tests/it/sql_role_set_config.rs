//! `set_config('role', ..)`, `SET role` inside functions and stored `role` settings behave like
//! `SET ROLE`: membership is checked and the privileges really change.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows};

fn session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

fn code(s: &mut Session, sql: &str) -> String {
    s.simple_query(sql).expect_err(sql).sqlstate.code().to_string()
}

fn text(s: &mut Session, sql: &str) -> String {
    let row = rows(s, sql).into_iter().next().expect("a row");
    row.into_iter()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const WHO: &str = "SELECT current_user::text, current_setting('role')";

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    for sql in [
        "CREATE ROLE low LOGIN",
        "CREATE ROLE boss SUPERUSER",
        "CREATE ROLE mem",
        "GRANT mem TO low",
        "CREATE TABLE secret(id int)",
        "CREATE TABLE shared(id int)",
        "GRANT SELECT ON shared TO mem",
    ] {
        execute(&mut s, sql);
    }
    (db, s)
}

#[test]
fn set_config_refuses_a_role_the_session_user_is_not_a_member_of() {
    let (db, _admin) = setup();
    let mut s = session(&db, "low");
    assert_eq!(code(&mut s, "SELECT set_config('role', 'boss', false)"), "42501");
    assert_eq!(code(&mut s, "SELECT set_config('ROLE', 'postgres', true)"), "42501");
    assert_eq!(code(&mut s, "SELECT set_config('role', 'nobody', false)"), "22023");
    assert_eq!(code(&mut s, "SELECT set_config('session_authorization', 'boss', false)"), "0A000");
    assert_eq!(text(&mut s, WHO), "low none");
    assert_eq!(code(&mut s, "SELECT * FROM secret"), "42501");
}

#[test]
fn set_config_switches_privileges_like_set_role() {
    let (db, mut admin) = setup();
    let mut s = session(&db, "low");
    assert_eq!(text(&mut s, "SELECT set_config('role', 'mem', false), current_user::text"), "mem mem");
    assert_eq!(text(&mut s, WHO), "mem mem");
    execute(&mut s, "SELECT * FROM shared");
    assert_eq!(text(&mut s, "SELECT set_config('role', 'none', false), current_user::text"), "none low");

    // A superuser that drops to a plain role loses its privileges, and gets them back.
    execute(&mut admin, "BEGIN");
    execute(&mut admin, "SELECT set_config('role', 'mem', true)");
    assert_eq!(text(&mut admin, "SELECT current_setting('is_superuser')"), "off");
    execute(&mut admin, "SAVEPOINT s");
    assert_eq!(code(&mut admin, "SELECT * FROM secret"), "42501");
    execute(&mut admin, "ROLLBACK TO s");
    assert_eq!(text(&mut admin, WHO), "mem mem");
    execute(&mut admin, "COMMIT");
    assert_eq!(text(&mut admin, WHO), "postgres none");
    execute(&mut admin, "SELECT * FROM secret");

    // The autocommit statement ends its local setting at once.
    execute(&mut admin, "SELECT set_config('role', 'mem', true)");
    assert_eq!(text(&mut admin, WHO), "postgres none");
    // An aborted transaction forgets a session-level one.
    execute(&mut admin, "BEGIN");
    execute(&mut admin, "SELECT set_config('role', 'mem', false)");
    execute(&mut admin, "ROLLBACK");
    assert_eq!(text(&mut admin, WHO), "postgres none");
}

#[test]
fn set_role_inside_functions_is_checked_and_applied() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION take(r text) RETURNS text LANGUAGE plpgsql AS $$ BEGIN PERFORM set_config('role', r, false); RETURN current_user; END $$");
    execute(&mut admin, "CREATE FUNCTION grab() RETURNS int LANGUAGE plpgsql AS $$ BEGIN SET role = 'boss'; RETURN 1; END $$");
    execute(&mut admin, "CREATE FUNCTION as_mem() RETURNS text LANGUAGE plpgsql SET role = 'mem' AS $$ BEGIN RETURN current_user; END $$");
    let mut s = session(&db, "low");
    assert_eq!(code(&mut s, "SELECT grab()"), "42501");
    assert_eq!(code(&mut s, "SELECT take('boss')"), "42501");
    assert_eq!(text(&mut s, WHO), "low none");
    assert_eq!(text(&mut s, "SELECT as_mem()"), "mem");
    assert_eq!(text(&mut s, WHO), "low none");
    assert_eq!(text(&mut s, "SELECT take('mem')"), "mem");
    assert_eq!(text(&mut s, WHO), "mem mem");
}

#[test]
fn a_stored_role_setting_applies_at_login_only_for_members() {
    let (db, mut admin) = setup();
    execute(&mut admin, "ALTER ROLE low SET role = 'boss'");
    assert_eq!(text(&mut session(&db, "low"), WHO), "low none");
    execute(&mut admin, "ALTER ROLE low SET role = 'mem'");
    let mut s = session(&db, "low");
    assert_eq!(text(&mut s, WHO), "mem mem");
    execute(&mut s, "SELECT * FROM shared");
}

#[test]
fn a_security_definer_function_cannot_set_the_role() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION d() RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN PERFORM set_config('role', 'none', true); RETURN current_user; END $$");
    assert_eq!(code(&mut session(&db, "low"), "SELECT d()"), "42501");
}

#[test]
fn a_statement_that_fails_after_setting_the_role_leaves_no_trace() {
    let (db, _admin) = setup();
    let mut s = session(&db, "low");
    assert_eq!(code(&mut s, "SELECT set_config('role', 'mem', false), 1 / 0"), "22012");
    assert_eq!(text(&mut s, WHO), "low none");
}

#[test]
fn an_exception_block_takes_the_role_back() {
    let (_db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION t() RETURNS text LANGUAGE plpgsql AS $$ BEGIN BEGIN PERFORM set_config('role', 'mem', false); PERFORM 1 / 0; EXCEPTION WHEN OTHERS THEN NULL; END; RETURN current_user || ' ' || current_setting('role') || ' ' || current_setting('is_superuser'); END $$");
    assert_eq!(text(&mut admin, "SELECT t()"), "postgres none on");
    assert_eq!(text(&mut admin, WHO), "postgres none");
}

#[test]
fn a_definer_function_may_not_set_the_role_by_its_clause() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION d() RETURNS int LANGUAGE plpgsql SECURITY DEFINER SET role = 'mem' AS $$ BEGIN RETURN 1; END $$");
    let mut s = session(&db, "low");
    assert_eq!(code(&mut s, "SELECT d()"), "42501");
    assert_eq!(text(&mut s, WHO), "low none");
}

#[test]
fn a_refresh_may_not_change_the_role() {
    let (_db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION r() RETURNS int LANGUAGE plpgsql AS $$ BEGIN PERFORM set_config('role', 'mem', false); RETURN 1; END $$");
    execute(&mut admin, "CREATE MATERIALIZED VIEW m AS SELECT r() AS x WITH NO DATA");
    assert_eq!(code(&mut admin, "REFRESH MATERIALIZED VIEW m"), "42501");
    assert_eq!(text(&mut admin, WHO), "postgres none");
    execute(&mut admin, "SELECT r()");
    assert_eq!(text(&mut admin, WHO), "mem mem");
}

#[test]
fn a_superuser_only_setting_stored_for_a_role_does_not_block_its_login() {
    let (db, mut admin) = setup();
    execute(&mut admin, "ALTER ROLE low SET log_min_duration_statement = 100");
    let mut s = session(&db, "low");
    assert_eq!(text(&mut s, "SELECT current_setting('log_min_duration_statement')"), "100ms");
    assert_eq!(code(&mut s, "ALTER ROLE low SET log_statement = 'all'"), "42501");
    assert_eq!(code(&mut s, "ALTER ROLE low RESET log_min_duration_statement"), "42501");
}

/// A setting stored by a role that held SET on the parameter applies at login even after the grant is
/// gone, for the role alone and for the role in one database. Without the grant it is not stored.
#[test]
fn a_setting_stored_under_a_parameter_grant_outlives_the_grant() {
    let (db, mut admin) = setup();
    let shown = |db: &Database| text(&mut session(db, "low"), "SELECT current_setting('log_min_messages')");
    let store = |place: &str, value: &str| format!("ALTER ROLE low {place} SET log_min_messages = '{value}'");
    assert_eq!(code(&mut session(&db, "low"), &store("IN DATABASE postgres", "error")), "42501");
    for (place, value) in [("", "fatal"), ("IN DATABASE postgres", "error")] {
        execute(&mut admin, "GRANT SET ON PARAMETER log_min_messages TO low");
        execute(&mut session(&db, "low"), &store(place, value));
        execute(&mut admin, "REVOKE SET ON PARAMETER log_min_messages FROM low");
        assert_eq!(shown(&db), value, "{place}");
    }
}

#[test]
fn reset_role_in_a_routine_returns_to_the_stored_role() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE ROLE other; GRANT other TO low");
    execute(&mut admin, "CREATE FUNCTION pl() RETURNS text LANGUAGE plpgsql AS $$ BEGIN RESET ROLE; RETURN current_user; END $$");
    execute(&mut admin, "CREATE FUNCTION sq() RETURNS text LANGUAGE sql AS $$ RESET ROLE; SELECT current_user::text $$");
    execute(&mut admin, "ALTER ROLE low SET role = 'mem'");
    let mut s = session(&db, "low");
    for function in ["pl", "sq"] {
        execute(&mut s, "SET ROLE other");
        assert_eq!(text(&mut s, &format!("SELECT {function}()")), "mem");
        assert_eq!(text(&mut s, WHO), "mem mem");
    }
    execute(&mut s, "SET ROLE NONE");
    assert_eq!(text(&mut s, "SELECT pl()"), "mem");
    // As for a RESET ROLE statement, the login's role needs no new permission.
    execute(&mut admin, "REVOKE mem FROM low");
    execute(&mut s, "SET ROLE NONE");
    assert_eq!(text(&mut s, "SELECT pl()"), "mem");
}

/// PostgreSQL 18.6 marks these `GUC_DISALLOW_IN_FILE` or `GUC_DISALLOW_IN_AUTO_FILE`. A stored `role` or
/// `allow_alter_system` could not be taken out again.
#[test]
fn alter_system_refuses_what_no_configuration_file_may_set() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    s.simple_query("CREATE ROLE bob LOGIN").expect("role");
    for name in [
        "allow_alter_system",
        "config_file",
        "data_directory",
        "role",
        "seed",
        "session_authorization",
        "transaction_deferrable",
        "transaction_isolation",
        "transaction_read_only",
    ] {
        for sql in [format!("ALTER SYSTEM SET {name} = 'off'"), format!("ALTER SYSTEM RESET {name}")] {
            let refused = s.simple_query(&sql).expect_err(&sql);
            assert_eq!(refused.to_string(), format!("ERROR: parameter \"{name}\" cannot be changed (55P02)"));
        }
    }
    s.simple_query("ALTER SYSTEM SET work_mem = '2MB'").expect("ALTER SYSTEM still works");
}
