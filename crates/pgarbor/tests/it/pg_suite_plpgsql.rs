//! Causes found by PostgreSQL's plpgsql-area test files. Values and errors are PostgreSQL 18.6's.
use crate::support::*;
use pgarbor::Database;

#[test]
fn a_kept_plan_is_dropped_with_the_view_or_regclass_it_names() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int); INSERT INTO t VALUES (2)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t; PREPARE pv AS SELECT * FROM v");
    assert_eq!(seen(&mut s, "EXECUTE pv"), "2");
    execute(&mut s, "CREATE OR REPLACE VIEW v AS SELECT a / 2 AS a FROM t");
    assert_eq!(seen(&mut s, "EXECUTE pv"), "1");
    execute(&mut s, "CREATE SEQUENCE q; PREPARE pq AS SELECT nextval('q')");
    assert_eq!(seen(&mut s, "EXECUTE pq"), "1");
    execute(&mut s, "DROP SEQUENCE q; CREATE SEQUENCE q");
    assert_eq!(seen(&mut s, "EXECUTE pq"), "1");
}

#[test]
fn a_cursor_of_its_transaction_runs_its_query_as_it_is_fetched() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN; DECLARE c CURSOR FOR SELECT 1/(2-x) FROM generate_series(1,3) x");
    assert_eq!(seen(&mut s, "FETCH 1 FROM c"), "1");
    let error = s.simple_query("FETCH 1 FROM c").expect_err("fetch");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("22012", "division by zero"));
}

#[test]
fn a_cursor_argument_after_a_named_one_takes_its_own_place() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION f(int, int) RETURNS int LANGUAGE plpgsql AS $$ DECLARE c1 CURSOR (p1 int, p2 int) FOR \
         SELECT p1 * 10 + p2; r int; BEGIN OPEN c1(p1 := $1, $2); FETCH c1 INTO r; CLOSE c1; RETURN r; END $$",
    );
    assert_eq!(seen(&mut s, "SELECT f(1, 2)"), "12");
    execute(&mut s, "CREATE TABLE tt(u int); INSERT INTO tt VALUES (10), (20)");
    execute(
        &mut s,
        "CREATE FUNCTION multi_datum_use(p1 int) RETURNS bool LANGUAGE plpgsql AS $$ DECLARE x int; y int; BEGIN \
         SELECT INTO x, y u / p1, u / $1 FROM tt GROUP BY u / p1; RETURN x = y; END $$",
    );
    assert_eq!(seen(&mut s, "SELECT multi_datum_use(5)"), "t");
}

#[test]
fn a_regclass_name_in_a_missing_schema_is_a_missing_schema() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let mut error = |sql: &str| {
        let e = s.simple_query(sql).expect_err("regclass");
        (e.sqlstate.code().to_string(), e.message.clone())
    };
    // A constant goes through `regclassin`, a text value through the `regclass(text)` cast.
    assert_eq!(
        error("SELECT 'nonexistent.stuffs'::regclass"),
        ("42P01".to_string(), "relation \"nonexistent.stuffs\" does not exist".to_string())
    );
    assert_eq!(
        error("SELECT 'nonexistent.stuffs'::text::regclass"),
        ("3F000".to_string(), "schema \"nonexistent\" does not exist".to_string())
    );
}

#[test]
fn a_routine_signature_in_a_missing_function_error_names_bpchar_as_character() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION g(text) RETURNS int LANGUAGE sql AS 'SELECT 1'");
    let error = s.simple_query("COMMENT ON FUNCTION g(bpchar, integer) IS 'x'").expect_err("comment");
    assert_eq!(
        (error.sqlstate.code(), error.message.as_str()),
        ("42883", "function g(character, integer) does not exist")
    );
}
