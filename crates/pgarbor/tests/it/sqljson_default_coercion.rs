//! A JSON `DEFAULT` of a SQL/JSON function is coerced to the RETURNING type when it is used, and `::type COLLATE`
//! parses in a DEFAULT. The expected values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use support::{rows, session};

#[test]
fn unused_default_that_does_not_fit_is_no_error() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let found = r#"SELECT JSON_QUERY(jsonb '{"a":"x"}', '$.a' RETURNING char(2) OMIT QUOTES DEFAULT '"bbbb"'::jsonb ON EMPTY)"#;
    assert_eq!(rows(&mut s, found).len(), 1);
    let used = r#"SELECT JSON_QUERY(jsonb '{}', '$.a' RETURNING char(2) DEFAULT '"bb"'::jsonb ON EMPTY)"#;
    let e = s.simple_query(used).unwrap_err();
    assert_eq!(e.message, "could not coerce ON EMPTY expression (DEFAULT) to the RETURNING type");
    let cast = r#"SELECT JSON_QUERY(jsonb '{}', '$.a' RETURNING int[] DEFAULT (1)::text COLLATE "C" ON EMPTY)"#;
    let e = s.simple_query(cast).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("malformed array literal: \"1\""));
}

#[test]
fn a_soft_error_under_another_node_leaves_the_default_null() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (returning, default, on) in [
        ("int", "(current_setting('TimeZone'))::int8", "EMPTY"),
        ("bigint", "(current_setting('TimeZone'))::int", "EMPTY"),
        ("int", "(current_setting('TimeZone'))::int8", "ERROR"),
        ("int", "abs((current_setting('TimeZone'))::int)", "EMPTY"),
    ] {
        let doc = if on == "ERROR" { r#"{"a":[1]}"# } else { "{}" };
        let sql = format!("SELECT JSON_VALUE(jsonb '{doc}', '$.a' RETURNING {returning} DEFAULT {default} ON {on}) IS NULL");
        assert_eq!(rows(&mut s, &sql), rows(&mut s, "SELECT true"), "{sql}");
    }
    for (returning, default, state) in [
        ("int", "(current_setting('TimeZone'))::int", "42804"),
        ("int", "(length(current_setting('TimeZone'))*1000000000000)::int", "22003"),
        ("varchar(2)", "current_setting('TimeZone')", "22001"),
    ] {
        let sql = format!("SELECT JSON_VALUE(jsonb '{{}}', '$.a' RETURNING {returning} DEFAULT {default} ON EMPTY)");
        assert_eq!(s.simple_query(&sql).unwrap_err().sqlstate.to_string(), state, "{sql}");
    }
}
