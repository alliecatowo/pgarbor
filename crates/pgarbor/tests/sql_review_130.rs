//! Catalog guards: composite attribute changes, per-branch rights, multirange schemas and
//! REASSIGN OWNED.
mod support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, state: &str, message: &str) {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (state, message), "{sql}");
}

#[test]
fn composite_changes_see_nested_storage() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE inn AS (a int, b text)");
    execute(&mut s, "CREATE TYPE outt AS (i inn, k int)");
    execute(&mut s, "CREATE DOMAIN d AS outt");
    execute(&mut s, "CREATE TABLE t (o d[])");
    let uses = "cannot alter type \"inn\" because column \"t.o\" uses it";
    fails(&mut s, "ALTER TYPE inn ALTER ATTRIBUTE a TYPE text", "0A000", uses);
    execute(&mut s, "INSERT INTO t VALUES (ARRAY[row(row(1,'x'),9)::outt]::d[])");
    fails(&mut s, "ALTER TYPE inn DROP ATTRIBUTE a", "0A000", uses);
}

#[test]
fn stored_definitions_keep_the_fields_they_select() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE pt AS (x int, y int)");
    execute(&mut s, "CREATE FUNCTION f(p pt) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (p).x; END");
    execute(&mut s, "CREATE TABLE t (k int DEFAULT ((row(1,2)::pt).y))");
    for attribute in ["x", "y"] {
        fails(
            &mut s,
            &format!("ALTER TYPE pt DROP ATTRIBUTE {attribute}"),
            "2BP01",
            &format!("cannot drop column {attribute} of composite type pt because other objects depend on it"),
        );
    }
}

#[test]
fn branch_rights_are_checked_in_the_target_branch() {
    let db = Database::in_memory().unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE app LOGIN");
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    let mut dev = session(&db, "dev");
    execute(&mut dev, "ALTER ROLE app SUPERUSER");
    execute(&mut dev, "SET ROLE app");
    for call in ["reset_branch('main', 'dev')", "delete_branch('main')", "create_snapshot('main', 'x')"] {
        fails(&mut dev, &format!("SELECT pgarbor_{call}"), "42501", "permission denied for branch \"main\"");
    }
}

#[test]
fn a_range_type_needs_create_on_the_multirange_schema() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r");
    execute(&mut s, "CREATE SCHEMA locked");
    execute(&mut s, "CREATE SCHEMA mine AUTHORIZATION r");
    execute(&mut s, "SET ROLE r");
    fails(
        &mut s,
        "CREATE TYPE mine.r1 AS RANGE (subtype = int4, multirange_type_name = locked.mr1)",
        "42501",
        "permission denied for schema locked",
    );
}

#[test]
fn reassign_owned_keeps_event_triggers() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE su SUPERUSER");
    execute(&mut s, "CREATE ROLE plain");
    execute(
        &mut s,
        "CREATE FUNCTION block() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'blocked'; END $$",
    );
    execute(&mut s, "CREATE TABLE keep (k int)");
    execute(&mut s, "SET ROLE su");
    execute(&mut s, "CREATE EVENT TRIGGER guard ON ddl_command_start WHEN TAG IN ('DROP TABLE') EXECUTE FUNCTION block()");
    execute(&mut s, "RESET ROLE");
    fails(&mut s, "REASSIGN OWNED BY su TO plain", "42501", "permission denied to change owner of event trigger \"guard\"");
    execute(&mut s, "REASSIGN OWNED BY su TO CURRENT_USER");
    execute(&mut s, "DROP OWNED BY su");
    execute(&mut s, "DROP ROLE su");
    fails(&mut s, "DROP TABLE keep", "P0001", "blocked");
}

#[test]
fn restricted_catalogs_need_the_privilege() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(4242, 'secret')");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "SET ROLE reader");
    for name in ["pg_largeobject", "pg_authid"] {
        let sql = format!("SELECT count(*) FROM {name}");
        let error = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((error.sqlstate.code(), error.message), ("42501", format!("permission denied for table {name}")));
    }
}

#[test]
fn explain_shows_the_subplan_of_a_sampling_argument() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t TABLESAMPLE bernoulli((SELECT 50))");
    assert!(plan.iter().flatten().any(|d| matches!(d, Datum::Text(t) if t.contains("InitPlan 1"))), "{plan:?}");
}
