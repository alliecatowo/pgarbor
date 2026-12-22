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
    // Stored rows do not block ADD or DROP ATTRIBUTE, and keep their surviving fields.
    let text = |s: &mut Session| rows(s, "SELECT o::text FROM t");
    execute(&mut s, "ALTER TYPE inn DROP ATTRIBUTE a");
    assert_eq!(text(&mut s), [[Datum::text(r#"{"(\"(x)\",9)"}"#)]]);
    execute(&mut s, "ALTER TYPE inn ADD ATTRIBUTE c int");
    assert_eq!(text(&mut s), [[Datum::text(r#"{"(\"(x,)\",9)"}"#)]]);
    execute(&mut s, "ALTER TYPE inn DROP ATTRIBUTE b");
    assert_eq!(text(&mut s), [[Datum::text(r#"{"(\"()\",9)"}"#)]]);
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
fn drop_type_cascade_rewrites_stored_composites() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE inner_e AS ENUM ('x')");
    execute(&mut s, "CREATE TYPE pair AS (a int, e inner_e, b int)");
    execute(&mut s, "CREATE TABLE t(p pair, ps pair[])");
    execute(&mut s, "INSERT INTO t VALUES (ROW(1, 'x', 2), ARRAY[ROW(3, 'x', 4)::pair])");
    execute(&mut s, "DROP TYPE inner_e CASCADE");
    let got = rows(&mut s, "SELECT p::text, ps::text, (p).b FROM t");
    let want = vec![Datum::Text("(1,2)".into()), Datum::Text("{\"(3,4)\"}".into()), Datum::Int4(2)];
    assert_eq!(got, vec![want]);
}

#[test]
fn input_collation_passes_through_ctes_and_computed_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ct(x text COLLATE \"C\")");
    execute(&mut s, "INSERT INTO ct VALUES ('É')");
    for sql in [
        "WITH c AS (SELECT x FROM ct) SELECT lower(x) FROM c",
        "SELECT lower(y) FROM (SELECT x || '' AS y FROM ct) s",
        "WITH c AS (SELECT x || '' AS y FROM ct) SELECT lower(y) FROM c",
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![Datum::Text("É".into())]], "{sql}");
    }
}

#[test]
fn on_conflict_on_a_view_maps_expressions_and_sub_queries_to_the_base_table() {
    let db = pgarbor::Database::in_memory().expect("database");
    let mut s = support::session(&db, "main");
    support::execute(
        &mut s,
        "CREATE TABLE u(a int PRIMARY KEY, b text);
         CREATE UNIQUE INDEX ON u(lower(b));
         CREATE VIEW v AS SELECT b AS name, a AS id FROM u;
         INSERT INTO u VALUES (1, 'x');
         INSERT INTO v VALUES ('X', 2) ON CONFLICT (lower(name)) DO NOTHING;
         INSERT INTO v VALUES ('y', 1) ON CONFLICT (id) DO UPDATE SET name = (SELECT excluded.name || v.name)",
    );
    let found = support::rows(&mut s, "SELECT a, b FROM u");
    assert_eq!(found, vec![vec![pgarbor_types::Datum::Int4(1), pgarbor_types::Datum::Text("yx".into())]]);
}

#[test]
fn copy_evaluates_defaults_of_rows_it_skips() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE c (id serial, a int, b int)");
    for input in ["x\t1\n", "1\t1\n2\tx\n3\t3\n"] {
        s.set_copy_channel(Some(Box::new(pgarbor::MemChannel { input: Some(input.into()), output: Vec::new() })));
        execute(&mut s, "COPY c (a, b) FROM STDIN (ON_ERROR ignore)");
    }
    assert_eq!(rows(&mut s, "SELECT id FROM c ORDER BY id"), [[Datum::Int4(2)], [Datum::Int4(4)]]);
}

#[test]
fn legacy_strings_decode_backslashes_in_plain_literals() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut s, "SET escape_string_warning = off");
    let got = rows(&mut s, r"SELECT 'a\nb' = E'a\nb', 'it\'s', $$a\n$$, '\\'");
    assert_eq!(got, [[Datum::Bool(true), Datum::text("it's"), Datum::text(r"a\n"), Datum::text(r"\")]]);
}

#[test]
fn plpgsql_statements_keep_the_now_literal_of_their_cached_plan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE stamps (x timestamptz, y timestamptz)");
    execute(
        &mut s,
        "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO stamps VALUES ('now'::timestamptz, 'now'::text::timestamptz); END $$",
    );
    execute(&mut s, "SELECT f()");
    execute(&mut s, "SELECT pg_sleep(0.05)");
    execute(&mut s, "SELECT f()");
    let got = rows(&mut s, "SELECT count(DISTINCT x), count(DISTINCT y) FROM stamps");
    assert_eq!(got, [[Datum::Int8(1), Datum::Int8(2)]]);
}

#[test]
fn distinct_records_compare_only_as_far_as_they_must() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let count = |s: &mut Session, sql: &str| rows(s, sql).len();
    assert_eq!(count(&mut s, "SELECT DISTINCT row(point '(1,1)')"), 1);
    assert_eq!(count(&mut s, "SELECT DISTINCT row(x, point '(1,1)') FROM generate_series(1,3) x"), 3);
    fails(
        &mut s,
        "SELECT DISTINCT row(x % 2, point '(1,1)') FROM generate_series(1,3) x",
        "42883",
        "could not identify a comparison function for type point",
    );
}

#[test]
fn returned_rows_are_checked_against_declared_types() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION f() RETURNS TABLE(a text) LANGUAGE plpgsql AS \
         $$ DECLARE r record; BEGIN SELECT 'x'::varchar(3) AS a INTO r; RETURN QUERY SELECT (row(r.a)).*; END $$",
    );
    fails(&mut s, "SELECT * FROM f()", "42804", "structure of query does not match function result type");
    execute(&mut s, "CREATE TYPE ct AS (a text, b int)");
    execute(&mut s, "CREATE DOMAIN dct AS ct");
    execute(
        &mut s,
        "CREATE FUNCTION g() RETURNS dct LANGUAGE plpgsql AS \
         $$ DECLARE r record; BEGIN SELECT 'x'::varchar AS a, 1 AS b INTO r; RETURN r; END $$",
    );
    fails(&mut s, "SELECT g()", "42804", "returned record type does not match expected record type");
}
