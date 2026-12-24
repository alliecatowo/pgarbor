//! PASSING values of the SQL/JSON functions: a value of a type without a jsonpath item passes as
//! its `to_jsonb` value (PG `transformJsonValueExpr` with `isarg`), and a character or name value
//! has no item at all (PG `JsonItemFromDatum`).

use crate::support;

use pgarbor::Database;
use support::{seen, session};

#[test]
fn passing_bytea_and_xml_values_pass_as_their_json_string() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    // Oracle (PostgreSQL 18.6): \xdead | \x78797a | abc | \x7b7d for the same calls.
    assert_eq!(seen(&mut s, "SELECT json_value('{}', '$x' PASSING '\\xdead'::bytea AS x)"), "\\xdead");
    assert_eq!(seen(&mut s, "SELECT json_value('{}', '$x' PASSING 'xyz'::bytea AS x)"), "\\x78797a");
    assert_eq!(seen(&mut s, "SELECT json_value('{}', '$x' PASSING '{}'::bytea AS x)"), "\\x7b7d");
    assert_eq!(seen(&mut s, "SELECT json_value('{}', '$x' PASSING 'abc'::xml AS x)"), "abc");
}

#[test]
fn passing_char_and_name_values_have_no_jsonpath_item() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    assert_eq!(
        seen(&mut s, "SELECT json_value('{}', '$x' PASSING 'x'::char(3) AS x)"),
        "22023 could not convert value of type character to jsonpath"
    );
    assert_eq!(
        seen(&mut s, "SELECT json_value('{}', '$x' PASSING 'abc'::name AS x)"),
        "22023 could not convert value of type name to jsonpath"
    );
    assert_eq!(seen(&mut s, "SELECT json_value('{}', '$x' PASSING 'x'::text AS x)"), "x");
}
