//! A `DEFAULT ... ON ERROR` / `ON EMPTY` value of SQL/JSON whose conversion fails softly is reported
//! against the clause, with the input function's error as DETAIL. Values from PostgreSQL 18.7.

use crate::support::{execute, session};
use pgarbor::Database;

#[test]
fn a_soft_conversion_error_of_a_default_names_the_clause() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f(text) RETURNS text LANGUAGE plpgsql STABLE AS $$BEGIN RETURN $1; END$$");
    for (sql, clause, detail) in [
        (
            "SELECT json_value(jsonb '\"x\"', '$' RETURNING int DEFAULT f('abc') ON ERROR)",
            "ON ERROR",
            "invalid input syntax for type integer: \"abc\"",
        ),
        (
            "SELECT json_value(jsonb '{}', '$.a' RETURNING date DEFAULT f('zzz') ON EMPTY)",
            "ON EMPTY",
            "invalid input syntax for type date: \"zzz\"",
        ),
        (
            "SELECT json_value(jsonb '\"x\"', '$' RETURNING int DEFAULT f('abc')::smallint ON ERROR)",
            "ON ERROR",
            "invalid input syntax for type smallint: \"abc\"",
        ),
    ] {
        let err = s.simple_query(sql).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42804", "{sql}");
        assert_eq!(err.message, format!("could not coerce {clause} expression (DEFAULT) to the RETURNING type"));
        assert_eq!(err.detail.as_deref(), Some(detail), "{sql}");
    }
    // A function that raises is not a soft error.
    let err = s
        .simple_query("SELECT json_value(jsonb '\"x\"', '$' RETURNING smallint DEFAULT length('a') + 100000 ON ERROR)")
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
}
