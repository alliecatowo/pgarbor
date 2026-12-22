//! PostgreSQL 18.6 review cases for statement binding, stored SQL and grammar.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let s = session(&db, "main");
    (db, s)
}

#[test]
fn constraint_comment_identifiers_follow_quoting() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int, b int, CONSTRAINT my_check CHECK (a > 0), CONSTRAINT \"My_Check\" CHECK (b > 0))");
    execute(&mut s, "COMMENT ON CONSTRAINT MY_CHECK ON t IS 'unquoted'");
    execute(&mut s, "COMMENT ON CONSTRAINT \"My_Check\" ON t IS 'quoted'");
    assert_eq!(s.simple_query("COMMENT ON CONSTRAINT \"MY_CHECK\" ON t IS 'no' ").expect_err("quoted name differs").sqlstate.code(), "42704");
}

#[test]
fn inline_return_literal_has_text_type_as_in_postgres() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE mood AS ENUM ('ok')");
    for sql in [
        "CREATE FUNCTION f() RETURNS mood LANGUAGE SQL RETURN 'ok'",
        "CREATE FUNCTION f() RETURNS int LANGUAGE SQL RETURN '12'",
        "CREATE FUNCTION f() RETURNS int LANGUAGE SQL BEGIN ATOMIC RETURN '12'; END",
    ] {
        let error = s.simple_query(sql).expect_err("PostgreSQL rejects text return type");
        assert_eq!(error.sqlstate.code(), "42P13", "{sql}");
        assert_eq!(error.detail.as_deref(), Some("Actual return type is text."));
    }
    execute(&mut s, "CREATE FUNCTION f() RETURNS mood LANGUAGE SQL RETURN 'ok'::mood");
}

#[test]
fn disabled_body_check_permits_event_trigger_arguments() {
    let (_db, mut s) = setup();
    let sql = "CREATE FUNCTION evt(i int) RETURNS event_trigger LANGUAGE plpgsql AS $$BEGIN END$$";
    assert_eq!(s.simple_query(sql).expect_err("body check active").sqlstate.code(), "42P13");
    execute(&mut s, "SET check_function_bodies=off");
    execute(&mut s, sql);
}

#[test]
fn qualified_function_name_is_never_a_field_projection() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE rec AS (x int)");
    assert_eq!(rows(&mut s, "SELECT x(ROW(2)::rec)"), vec![vec![Datum::Int4(2)]]);
    assert_eq!(s.simple_query("SELECT public.x(ROW(2)::rec)").expect_err("no such function").sqlstate.code(), "42883");
}

#[test]
fn multiple_arrays_use_builtin_unnest_and_fold_unquoted_names() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE FUNCTION public.unnest(integer[]) RETURNS SETOF integer LANGUAGE SQL AS 'SELECT 999'");
    execute(&mut s, "SET search_path=public,pg_catalog");
    for name in ["unnest", "UNNEST", "\"unnest\""] {
        let sql = format!("SELECT * FROM {name}(ARRAY[1], ARRAY[2])");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int4(1), Datum::Int4(2)]]);
    }
    // PG's special rewrite is only for unqualified UNNEST. A qualified function is resolved normally.
    for name in ["pg_catalog.unnest", "PG_CATALOG.UNNEST", "public.unnest", "\"UNNEST\""] {
        let sql = format!("SELECT * FROM {name}(ARRAY[1], ARRAY[2])");
        assert_eq!(s.simple_query(&sql).expect_err("no matching function").sqlstate.code(), "42883");
    }
}

#[test]
fn conflict_column_error_uses_the_inference_list_position() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    let sql = "INSERT INTO t VALUES (1,2) ON CONFLICT ((abs(a)), missing) DO NOTHING";
    let error = s.simple_query(sql).expect_err("missing column");
    assert_eq!(error.sqlstate.code(), "42703");
    assert_eq!(error.position, Some(sql.find("((abs").expect("target") as u32 + 1));
}

#[test]
fn user_alias_does_not_mark_a_coercion_projection() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE dst(x int)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS void LANGUAGE SQL BEGIN ATOMIC INSERT INTO dst SELECT x + 1 FROM (SELECT 1 AS x) AS \"*SELECT*\"; END");
    execute(&mut s, "SELECT f()");
    assert_eq!(rows(&mut s, "SELECT x FROM dst"), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn statistics_aliases_distinguish_quoted_keywords_and_missing_names() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    execute(&mut s, "CREATE STATISTICS stats ON a,b FROM t \"left\"");
    let error = s.simple_query("CREATE STATISTICS stats2 ON a,b FROM t AS").expect_err("AS must have a name");
    assert_eq!(error.sqlstate.code(), "42601");
}

#[test]
fn stored_atomic_body_requires_begin() {
    let error = pgarbor_sql::parse_routine_body("SELECT ATOMIC END").expect_err("missing BEGIN");
    assert_eq!(error.sqlstate.code(), "42601");
    assert_eq!(error.position, Some(1));
}

#[test]
fn field_projection_only_accepts_plain_function_arguments() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE rec AS (x int)");
    assert_eq!(rows(&mut s, "SELECT x(ALL ROW(2)::rec)"), vec![vec![Datum::Int4(2)]]);
    for sql in ["SELECT x(DISTINCT ROW(2)::rec)", "SELECT x(ROW(2)::rec ORDER BY 1)"] {
        assert_eq!(s.simple_query(sql).expect_err("no such aggregate").sqlstate.code(), "42883");
    }
}

#[test]
fn unsupported_update_clause_position_ignores_dollar_quoted_text() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a text)");
    let sql = "UPDATE t SET a = $$x ORDER y$$ ORDER BY a";
    let error = s.simple_query(sql).expect_err("unsupported clause");
    assert_eq!(error.sqlstate.code(), "42601");
    assert_eq!(error.position, Some(sql.find("ORDER BY").expect("clause") as u32 + 1));
}

#[test]
fn stored_conflict_qualifier_stays_excluded_and_constraint_identity_is_retained() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE dst(id int PRIMARY KEY)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE SQL BEGIN ATOMIC WITH ins AS (INSERT INTO dst VALUES (1) ON CONFLICT (id) DO UPDATE SET id = excluded.id RETURNING id) SELECT * FROM ins AS excluded; END");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::Int4(1)]]);
    execute(&mut s, "CREATE FUNCTION g() RETURNS int LANGUAGE SQL BEGIN ATOMIC INSERT INTO dst VALUES (1) ON CONFLICT ON CONSTRAINT dst_pkey DO UPDATE SET id = excluded.id RETURNING id; END");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_depend d JOIN pg_constraint c ON d.refobjid=c.oid WHERE d.objid='g'::regproc AND d.refclassid='pg_constraint'::regclass AND c.conname='dst_pkey'"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn drop_enum_value_requires_a_label_before_reporting_feature_error() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE mood AS ENUM ('ok')");
    for sql in ["ALTER TYPE mood DROP VALUE", "ALTER TYPE mood DROP VALUE ok"] {
        assert_eq!(s.simple_query(sql).expect_err("missing literal").sqlstate.code(), "42601");
    }
    for sql in ["ALTER TYPE mood DROP VALUE 'ok'", "ALTER TYPE mood DROP VALUE 'ok' junk"] {
        assert_eq!(s.simple_query(sql).expect_err("DROP VALUE unsupported").sqlstate.code(), "0A000");
    }
}
