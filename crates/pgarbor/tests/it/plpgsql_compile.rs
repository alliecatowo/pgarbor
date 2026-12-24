//! `CREATE FUNCTION` and `DO` compile a PL/pgSQL body: a body PostgreSQL refuses is refused, with the first
//! of its errors at the same position. Expected results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(k int, v text)");
    (db, s)
}

/// `SQLSTATE message` and the text from the error's position on.
fn refused(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    let rest = e.position.map_or(String::new(), |p| sql.chars().skip(p as usize - 1).collect());
    (format!("{} {}", e.sqlstate.code(), e.message), rest)
}

#[test]
fn a_function_with_a_wrong_body_is_not_created() {
    let (_db, mut s) = setup();
    for (signature, body, expected, at) in [
        ("() RETURNS int", "BEGIN RETURN NEXT 1; END", "42804 cannot use RETURN NEXT in a non-SETOF function", "RETURN NEXT 1"),
        ("() RETURNS int", "BEGIN RETURN QUERY SELECT 1; END", "42804 cannot use RETURN QUERY in a non-SETOF function", "RETURN QUERY"),
        ("() RETURNS void", "BEGIN RETURN 1; END", "42804 RETURN cannot have a parameter in function returning void", "1; END"),
        ("() RETURNS SETOF int", "BEGIN RETURN 1; END", "42804 RETURN cannot have a parameter in function returning set", "1; END"),
        ("(OUT a int)", "BEGIN RETURN 1; END", "42804 RETURN cannot have a parameter in function with OUT parameters", "1; END"),
        ("() RETURNS int", "BEGIN RETURN; END", "42601 missing expression at or near \";\"", "; END"),
        ("() RETURNS int", "BEGIN OPEN x; END", "42601 \"x\" is not a known variable", "x; END"),
        ("() RETURNS int", "DECLARE v nosuch; BEGIN END", "42704 type \"nosuch\" does not exist", "nosuch;"),
        ("() RETURNS int", "DECLARE x int COLLATE \"C\"; BEGIN END", "42804 collations are not supported by type integer", "COLLATE"),
        ("() RETURNS int", "DECLARE c CONSTANT int := 1; BEGIN SELECT 1 INTO c; END", "22005 variable \"c\" is declared CONSTANT", "c; END"),
        ("() RETURNS int", "BEGIN GET DIAGNOSTICS n = ROW_COUNT; END", "42601 \"n\" is not a known variable", "n = ROW"),
        ("() RETURNS int", "BEGIN MOVE c; END", "42601 missing \"FROM or IN\" at end of SQL expression", "; END"),
        ("() RETURNS int", "DECLARE c int; BEGIN CLOSE c; END", "42804 variable \"c\" must be of type cursor or refcursor", "c; END"),
        ("() RETURNS int", "DECLARE r record; x int; BEGIN SELECT 1 INTO r, x; END", "42601 record variable cannot be part of multiple-item INTO list", ", x; END"),
        ("() RETURNS int", "BEGIN FOR r IN SELECT 1 LOOP END LOOP; END", "42601 loop variable of loop over rows must be a record variable or list of scalar variables", "r IN"),
        ("() RETURNS int", "BEGIN SELECT 1 +; END", "42601 syntax error at end of input", "; END"),
        ("() RETURNS int", "BEGIN RETURN 1 2; END", "42601 syntax error at or near \"2\"", "2; END"),
        // The first mistake counts, as PostgreSQL compiles in order.
        ("() RETURNS int", "BEGIN x := 1; RETURN NEXT 'a; END", "42601 \"x\" is not a known variable", "x := 1"),
        ("() RETURNS trigger", "BEGIN NEW.v := 'a'; RETURN; END", "42601 missing expression at or near \";\"", "; END"),
    ] {
        let sql = format!("CREATE FUNCTION f{signature} LANGUAGE plpgsql AS $$ {body} $$");
        let (message, rest) = refused(&mut s, &sql);
        assert_eq!(message, expected, "{sql}");
        assert!(rest.starts_with(at), "{sql}: at {rest:?}");
    }
    assert!(rows(&mut s, "SELECT 1 FROM pg_proc WHERE proname = 'f'").is_empty());
    assert_eq!(refused(&mut s, "DO $$ BEGIN RETURN 1; END $$").1, "1; END $$");
}

#[test]
fn an_error_without_a_position_names_the_line() {
    let (_db, mut s) = setup();
    let e = s.simple_query("DO $$\nDECLARE a int;\n  v nosuch%ROWTYPE;\nBEGIN END $$").expect_err("no relation");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42P01", "relation \"nosuch\" does not exist"));
    let near = "compilation of PL/pgSQL function \"inline_code_block\" near line 3";
    assert_eq!(e.context.as_deref(), Some(near));
}

#[test]
fn an_unchecked_function_is_compiled_when_it_is_called() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET check_function_bodies = off");
    execute(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS 'BEGIN RAISE NOTICE ''no''; RETURN NEXT 1; END'");
    let e = s.simple_query("SELECT f()").expect_err("compiled");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42804", "cannot use RETURN NEXT in a non-SETOF function"));
    assert_eq!(e.internal_query.as_deref(), Some("BEGIN RAISE NOTICE 'no'; RETURN NEXT 1; END"));
    assert_eq!(e.internal_position, Some(26));
}

#[test]
fn names_that_are_also_keywords_and_every_kind_of_variable_compile() {
    let (_db, mut s) = setup();
    for sql in [
        "CREATE FUNCTION many(anyelement, a anyarray, OUT b anyelement) LANGUAGE plpgsql AS $$
         DECLARE x $1%TYPE; y ALIAS FOR $2; r t; q t.k%TYPE[]; open int; c CURSOR (p int, z t.v%TYPE) FOR SELECT p, z;
         BEGIN
           open := 1; r.k := open; q[1] := r.k; x := $1; many.b := x;
           FOR rec IN c(z => 'a', p := 2) LOOP r := rec; END LOOP;
           <<l>> FOR i IN 1..2 LOOP CONTINUE l WHEN i = 1; EXIT; END LOOP;
         EXCEPTION WHEN OTHERS THEN RAISE NOTICE '% %', SQLSTATE, SQLERRM;
         END $$",
        "SELECT many(1, '{1}'::int[])",
        "CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN NEW.v := TG_OP; NEW.k := TG_NARGS; RETURN NEW; END $$",
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tr()",
        "INSERT INTO t VALUES (1, 'x')",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(support::seen(&mut s, "SELECT * FROM t"), "0|INSERT");
}

#[test]
fn a_collation_of_another_database_is_refused() {
    let (_db, mut s) = setup();
    let e = s.simple_query("DO $$ DECLARE x text COLLATE otherdb.pg_catalog.\"C\"; BEGIN END $$").expect_err("other database");
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(e.message, "cross-database references are not implemented: otherdb.pg_catalog.C");
    let current = match &rows(&mut s, "SELECT current_database()")[0][0] {
        pgarbor_types::Datum::Text(name) => name.to_string(),
        other => panic!("not a name: {other:?}"),
    };
    execute(&mut s, &format!("DO $$ DECLARE x text COLLATE \"{current}\".pg_catalog.\"C\"; BEGIN END $$"));
}
