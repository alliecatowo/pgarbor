//! `SECURITY DEFINER` routines act as their owner; `session_user` and `role` do not change.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows};

fn session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn text(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Datum::Text(t)) => t,
        other => panic!("expected text, got {other:?}"),
    }
}

const WHO: &str = "current_user || ' ' || session_user || ' ' || current_setting('role') || ' ' || current_setting('is_superuser')";

/// Routines owned by `boss`, a plain role that owns `secret`; `low` may only call them.
fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    for sql in [
        "CREATE ROLE low LOGIN".to_string(),
        "CREATE ROLE boss".to_string(),
        "GRANT CREATE ON SCHEMA public TO boss".to_string(),
        "SET ROLE boss".to_string(),
        "CREATE TABLE secret(id int)".to_string(),
        "INSERT INTO secret VALUES (7)".to_string(),
        format!("CREATE FUNCTION d() RETURNS text LANGUAGE sql SECURITY DEFINER AS $$ SELECT {WHO} || ' ' || (SELECT id FROM secret) $$"),
        format!("CREATE FUNCTION p() RETURNS text LANGUAGE plpgsql SECURITY DEFINER SET work_mem = '8MB' AS $$ BEGIN RETURN {WHO} || ' ' || (SELECT id FROM secret); END $$"),
        "CREATE FUNCTION i() RETURNS text LANGUAGE sql AS $$ SELECT current_user::text $$".to_string(),
        "RESET ROLE".to_string(),
    ] {
        execute(&mut s, &sql);
    }
    (db, s)
}

#[test]
fn a_definer_function_runs_with_the_owners_privileges() {
    let (db, mut admin) = setup();
    let mut s = session(&db, "low");
    assert_eq!(error(&mut s, "SELECT id FROM secret").0, "42501");
    for f in ["d", "p"] {
        assert_eq!(text(&mut s, &format!("SELECT {f}()")), "boss low none off 7");
    }
    // The caller is back within the same statement, and an invoker function never switches.
    assert_eq!(text(&mut s, "SELECT d() || '|' || current_user || '|' || i()"), "boss low none off 7|low|low");
    assert_eq!(error(&mut s, "SELECT d(), id FROM secret").0, "42501");
    // A superuser caller is restricted to the owner too, without losing its own setting.
    assert_eq!(text(&mut admin, "SELECT d()"), "boss postgres none on 7");
}

#[test]
fn the_caller_is_restored_after_an_error_in_a_definer_function() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION boom() RETURNS int LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$");
    execute(&mut admin, "CREATE FUNCTION t() RETURNS text LANGUAGE plpgsql AS $$ BEGIN BEGIN PERFORM boom(); EXCEPTION WHEN OTHERS THEN NULL; END; RETURN current_user; END $$");
    let mut s = session(&db, "low");
    assert_eq!(text(&mut s, "SELECT t()"), "low");
    assert_eq!(error(&mut s, "SELECT boom()").0, "P0001");
    assert_eq!(text(&mut s, "SELECT current_user::text"), "low");
    assert_eq!(error(&mut s, "SELECT id FROM secret").0, "42501");
}

#[test]
fn the_caller_is_restored_when_a_definer_set_clause_fails() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION bad_config() RETURNS int LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog SET role = 'none' AS 'SELECT 1'");
    execute(&mut admin, "CREATE FUNCTION catch_config() RETURNS text LANGUAGE plpgsql AS $$ BEGIN BEGIN PERFORM bad_config(); EXCEPTION WHEN insufficient_privilege THEN RETURN current_user || '|' || current_setting('search_path'); END; RETURN 'unexpected success'; END $$");
    let mut s = session(&db, "low");
    assert_eq!(error(&mut s, "SELECT bad_config()").0, "42501");
    assert_eq!(text(&mut s, "SELECT catch_config()"), "low|\"$user\", public");
}

#[test]
fn objects_created_in_a_definer_function_belong_to_the_owner() {
    let (db, mut admin) = setup();
    execute(&mut admin, "SET ROLE boss");
    execute(&mut admin, "CREATE FUNCTION mk() RETURNS int LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN CREATE TABLE made(x int); RETURN 1; END $$");
    execute(&mut admin, "RESET ROLE");
    let mut s = session(&db, "low");
    execute(&mut s, "SELECT mk()");
    assert_eq!(text(&mut admin, "SELECT tableowner::text FROM pg_tables WHERE tablename = 'made'"), "boss");
    assert_eq!(text(&mut s, "SELECT current_user::text"), "low");
}

#[test]
fn caller_path_is_resolved_again_after_a_definer_creates_a_schema() {
    let (db, mut admin) = setup();
    execute(&mut admin, "CREATE FUNCTION create_low_schema() RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN CREATE SCHEMA low AUTHORIZATION low; RETURN current_schema()::text; END $$");
    let mut s = session(&db, "low");
    assert_eq!(
        text(&mut s, "SELECT create_low_schema() || '|' || current_user || '|' || current_schema()"),
        "public|low|low"
    );
}

#[test]
fn a_definer_path_change_persists_and_dollar_user_uses_the_effective_role() {
    let (db, mut admin) = setup();
    for sql in [
        "CREATE SCHEMA boss AUTHORIZATION boss",
        "CREATE SCHEMA low AUTHORIZATION low",
        "SET ROLE boss",
        r#"CREATE FUNCTION public.change_path() RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN PERFORM set_config('search_path', '"$user"', false); RETURN current_schema()::text; END $$"#,
        "RESET ROLE",
    ] {
        execute(&mut admin, sql);
    }
    let mut s = session(&db, "low");
    execute(&mut s, "SET search_path = public");
    assert_eq!(
        text(&mut s, "SELECT public.change_path() || '|' || current_user || '|' || current_schema()"),
        "boss|low|low"
    );
    assert_eq!(text(&mut s, "SHOW search_path"), r#""$user""#);
}

#[test]
fn procedures_switch_to_the_owner_and_run_atomically() {
    let (db, mut admin) = setup();
    for sql in [
        "SET ROLE boss",
        "CREATE PROCEDURE pp(INOUT r text) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN r := current_user; END $$",
        "CREATE PROCEDURE ps(INOUT r text) LANGUAGE sql SECURITY DEFINER AS $$ SELECT current_user::text $$",
        "CREATE PROCEDURE pc() LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN COMMIT; END $$",
        "CREATE PROCEDURE hidden() LANGUAGE sql SECURITY DEFINER AS $$ SELECT 1 $$",
        "REVOKE EXECUTE ON PROCEDURE hidden() FROM PUBLIC",
        "RESET ROLE",
    ] {
        execute(&mut admin, sql);
    }
    let mut s = session(&db, "low");
    assert_eq!(text(&mut s, "CALL pp(NULL)"), "boss");
    assert_eq!(text(&mut s, "CALL ps(NULL)"), "boss");
    assert_eq!(error(&mut s, "CALL pc()").0, "2D000");
    assert_eq!(error(&mut s, "CALL hidden()"), ("42501".into(), "permission denied for procedure hidden".into()));
    assert_eq!(text(&mut s, "SELECT current_user::text"), "low");
}

#[test]
fn a_failed_definer_routine_leaves_neither_its_changes_nor_its_identity() {
    let (db, mut admin) = setup();
    execute(&mut admin, "SET ROLE boss");
    execute(&mut admin, "CREATE PROCEDURE half() LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN CREATE TABLE made(x int); PERFORM set_config('search_path', 'nowhere', true); RAISE EXCEPTION 'boom'; END $$");
    execute(&mut admin, "RESET ROLE");
    execute(&mut admin, "CREATE FUNCTION t() RETURNS text LANGUAGE plpgsql AS $$ BEGIN BEGIN CALL half(); EXCEPTION WHEN OTHERS THEN NULL; END; RETURN current_user || ' ' || current_setting('search_path'); END $$");
    let mut s = session(&db, "low");
    assert_eq!(text(&mut s, "SELECT t()"), "low \"$user\", public");
    assert_eq!(error(&mut s, "SELECT id FROM secret").0, "42501");
    assert_eq!(error(&mut admin, "SELECT * FROM made").0, "42P01");
}

#[test]
fn create_conversion_needs_execute_on_its_function() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let proc = "utf8_to_iso8859_1(integer, integer, cstring, internal, integer, boolean)";
    execute(&mut s, "CREATE ROLE r; CREATE SCHEMA cs; GRANT CREATE ON SCHEMA cs TO r");
    execute(&mut s, &format!("REVOKE EXECUTE ON FUNCTION {proc} FROM PUBLIC; SET ROLE r"));
    let create = "CREATE CONVERSION cs.c FOR 'UTF8' TO 'LATIN1' FROM utf8_to_iso8859_1";
    assert_eq!(
        error(&mut s, create),
        ("42501".into(), "permission denied for function utf8_to_iso8859_1".into())
    );
    execute(&mut s, &format!("RESET ROLE; GRANT EXECUTE ON FUNCTION {proc} TO r; SET ROLE r"));
    execute(&mut s, create);
}
