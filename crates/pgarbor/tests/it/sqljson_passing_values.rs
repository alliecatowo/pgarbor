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

/// `JSON_SERIALIZE` of a `jsonb` hands on PostgreSQL 18.6's binary value up to its first zero byte: the
/// member count of the outermost container, or nothing.
#[test]
fn json_serialize_of_jsonb_is_the_head_of_its_binary_value() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    let array = |n: u32| format!("(SELECT coalesce(jsonb_agg(g), '[]') FROM generate_series(1, {n}) g)");
    for (value, expected) in [
        ("'{\"a\":1}'::jsonb".to_string(), "01"),
        ("'[1, 2]'::jsonb".to_string(), "02"),
        ("'1'::jsonb".to_string(), "01"),
        ("'{}'::jsonb".to_string(), ""),
        (array(127), "7f"),
        (array(256), ""),
        (array(257), "0101"),
    ] {
        let sql = format!("SELECT encode(JSON_SERIALIZE({value} RETURNING bytea), 'hex')");
        let found = crate::support::rows(&mut s, &sql);
        assert_eq!(found, [[pgarbor_types::Datum::Text(expected.into())]], "{value}");
    }
    let sql = format!("SELECT JSON_SERIALIZE({} RETURNING bytea)", array(200));
    let e = s.simple_query(&sql).expect_err("encoding");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("22021", "invalid byte sequence for encoding \"UTF8\": 0xc8"));
}
