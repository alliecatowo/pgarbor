//! Plain literals of a PL/pgSQL body under `standard_conforming_strings = off` (PostgreSQL 18.7,
//! plpgsql.sql "Test handling of string literals"): the body is validated with the
//! `escape_string_warning` warnings of the lexer, twice for a literal of an SQL expression (PG checks
//! the expression after reading it); running the expression warns about the bare expression; and a
//! body compiled before the `SET` is lexed again under the setting in force at the call.

use crate::support::{execute, session};
use pgarbor::Database;

const BODY: &str = "$$\nbegin\n  raise notice 'foo\\\\bar\\041baz';\n  return 'foo\\\\bar\\041baz';\nend\n$$";
const BACKSLASH_WARNING: &str = "nonstandard use of \\\\ in a string literal";

#[test]
fn validating_a_body_warns_for_each_literal_and_twice_for_an_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    let sql = format!("CREATE FUNCTION strtest() RETURNS text LANGUAGE plpgsql AS {BODY}");
    let out = s.simple_query(&sql).unwrap();
    let notices: Vec<_> = out.iter().flat_map(|o| &o.notices).collect();
    // The RAISE format's literal (line 3), then the RETURN expression's literal (line 4) twice. Each
    // warning points at its literal's opening quote, counted in the statement as PostgreSQL reports it.
    let raise_at = sql.find("'foo").unwrap() + 1;
    let return_at = sql.rfind("'foo").unwrap() + 1;
    let want = [(raise_at, BACKSLASH_WARNING), (return_at, BACKSLASH_WARNING), (return_at, BACKSLASH_WARNING)];
    let got: Vec<(Option<u32>, &str)> = notices.iter().map(|n| (n.position, n.message.as_str())).collect();
    assert_eq!(got, want.map(|(p, m)| (Some(p as u32), m)));
    assert!(notices.iter().all(|n| n.hint.as_deref() == Some("Use the escape string syntax for backslashes, e.g., E'\\\\'.")));
}

#[test]
fn running_an_expression_names_the_bare_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut s, &format!("CREATE FUNCTION strtest() RETURNS text LANGUAGE plpgsql AS {BODY}"));
    let out = s.simple_query("SELECT strtest()").unwrap();
    let runtime: Vec<_> = out.iter().flat_map(|o| &o.notices).filter(|n| n.message == BACKSLASH_WARNING).collect();
    assert_eq!(runtime.len(), 1);
    assert_eq!(runtime[0].internal_query.as_deref(), Some("'foo\\\\bar\\041baz'"));
    assert_eq!(runtime[0].internal_position, Some(1));
}

#[test]
fn a_body_compiled_before_the_set_is_lexed_under_the_setting_at_the_call() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION r() RETURNS void LANGUAGE plpgsql AS $$begin raise notice 'a\\\\b\\041c'; end$$");
    execute(&mut s, "SELECT 1");
    execute(&mut s, "SET standard_conforming_strings = off");
    let out = s.simple_query("SELECT r()").unwrap();
    let notices: Vec<&str> = out.iter().flat_map(|o| &o.notices).map(|n| n.message.as_str()).collect();
    assert_eq!(notices, ["a\\b!c"]);
}

/// The messages of the backslash warnings of `sql`, whether it succeeds or not.
fn backslash_warnings(s: &mut pgarbor::Session, sql: &str) -> usize {
    let out = s.simple_query(sql).unwrap();
    out.iter().flat_map(|o| &o.notices).filter(|n| n.message == BACKSLASH_WARNING).count()
}

#[test]
fn an_expression_warns_when_it_is_first_read_not_at_each_execution() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    let create = "CREATE OR REPLACE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ declare x text; begin for i in 1..3 loop x := 'a\\\\b'; end loop; return x; end $$";
    execute(&mut s, create);
    let first = s.simple_query("SELECT f()").unwrap();
    let got: Vec<_> = first.iter().flat_map(|o| &o.notices).map(|n| (n.internal_query.as_deref(), n.internal_position)).collect();
    assert_eq!(got, [(Some("x := 'a\\\\b'"), Some(6))]);
    assert_eq!(backslash_warnings(&mut s, "SELECT f()"), 0);
    execute(&mut s, &create.replace("return x;", "return x || '';"));
    assert_eq!(backslash_warnings(&mut s, "SELECT f()"), 1);
}

#[test]
fn every_sql_statement_of_a_body_is_read_twice_and_under_the_settings_of_the_function() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let body = "AS $$ begin perform 'a\\\\b'; end $$";
    let create = |name: &str, set: &str| format!("CREATE FUNCTION {name}() RETURNS void LANGUAGE plpgsql {set} {body}");
    assert_eq!(backslash_warnings(&mut s, &create("a", "SET standard_conforming_strings = off")), 2);
    assert_eq!(backslash_warnings(&mut s, &create("b", "SET standard_conforming_strings = off SET escape_string_warning = off")), 0);
    execute(&mut s, "SET standard_conforming_strings = off");
    assert_eq!(backslash_warnings(&mut s, &create("c", "")), 2);
    assert_eq!(backslash_warnings(&mut s, &create("d", "SET standard_conforming_strings = on")), 0);
    execute(&mut s, "SET escape_string_warning = off");
    assert_eq!(backslash_warnings(&mut s, &create("e", "")), 0);
}

#[test]
fn a_syntax_error_keeps_the_warnings_of_the_literals_before_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    let sql = "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ begin perform 'a\\\\b'; this is not sql; end $$";
    let out = s.simple_query_raw_with(sql, |_, _| Ok(()));
    assert!(out.error.is_some());
    let warned = out.error_notices.iter().filter(|n| n.message == BACKSLASH_WARNING).count();
    assert_eq!(warned, 2);
}
