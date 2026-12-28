//! `standard_conforming_strings = off` reaches routine bodies and dynamic SQL, as in PostgreSQL 18.

use crate::support::{execute, rows};
use pgarbor_types::Datum;

#[test]
fn routine_text_is_lexed_under_the_session_setting() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$begin return 'a\\\\b'; end$$");
    execute(
        &mut s,
        "CREATE FUNCTION g() RETURNS text LANGUAGE plpgsql AS $$declare r text; begin execute $q$select 'c\\\\d'$q$ into r; return r; end$$",
    );
    assert_eq!(rows(&mut s, "SELECT f(), g()"), vec![vec![Datum::text("a\\b"), Datum::text("c\\d")]]);
}
