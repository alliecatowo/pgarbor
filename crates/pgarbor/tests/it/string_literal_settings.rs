//! `standard_conforming_strings = off`, `escape_string_warning` and `backslash_quote`. Expected values were
//! taken from PostgreSQL 18.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn backslash_escapes_in_plain_literals() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    assert_eq!(
        rows(&mut s, "SELECT 'a\\\\b', 'a\\'b', 'x\\ty', 'p'\n 'q\\'r', $$a\\n$$"),
        vec![vec![Datum::text("a\\b"), Datum::text("a'b"), Datum::text("x\ty"), Datum::text("pq'r"), Datum::text("a\\n")]]
    );

    let out = s.simple_query_raw("SELECT 'a\\\\b', nope");
    let error = out.error.expect("unknown column");
    assert_eq!(error.position, Some(16));
    let seen: Vec<_> = out.error_notices.iter().map(|n| (n.sqlstate.code().to_string(), n.message.clone(), n.position)).collect();
    assert_eq!(seen, [("22P06".to_string(), "nonstandard use of \\\\ in a string literal".to_string(), Some(8))]);

    let error = s.simple_query("SELECT 'a' 'b\\q' x").expect_err("adjacent literals");
    assert_eq!((error.message.as_str(), error.position), ("syntax error at or near \"'b\\q'\"", Some(12)));
    let error = s.simple_query("SELECT U&'a\\0061'").expect_err("unicode literal");
    assert_eq!((error.sqlstate.code().to_string().as_str(), error.position), ("0A000", Some(8)));

    execute(&mut s, "SET standard_conforming_strings = on; SET backslash_quote = off");
    let error = s.simple_query("SELECT E'a\\'b'").expect_err("backslash quote");
    assert_eq!((error.message.as_str(), error.position), ("unsafe use of \\' in a string literal", Some(8)));
}

#[test]
fn routine_bodies_and_dynamic_sql_follow_the_setting_in_effect_when_they_are_read() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE sql VOLATILE AS $$ SELECT 'a\\tb'::text $$");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::text("a\\tb")]]);
    execute(&mut s, "SET standard_conforming_strings = off");
    assert_eq!(rows(&mut s, "SELECT f()"), vec![vec![Datum::text("a\tb")]]);
    execute(
        &mut s,
        "CREATE FUNCTION g() RETURNS text LANGUAGE plpgsql AS \
         $$ DECLARE r text; BEGIN EXECUTE $q$ SELECT 'c\\'d'::text $q$ INTO r; RETURN r || 'e\\'f'; END $$",
    );
    assert_eq!(rows(&mut s, "SELECT g()"), vec![vec![Datum::text("c'de'f")]]);
}
