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
