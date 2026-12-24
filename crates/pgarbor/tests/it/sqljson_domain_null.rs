//! SQL/JSON functions with a domain in the RETURNING type. Expected values are from PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn null_input_and_check_errors_reach_the_domain() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE DOMAIN q AS int CHECK (1 / coalesce(value, 0) = 0)",
        "CREATE TYPE cc AS (a int, b q)",
        "CREATE DOMAIN nn AS int NOT NULL",
    ] {
        execute(&mut s, sql);
    }
    for sql in [
        "SELECT json_value(jsonb '0', '$' RETURNING q)",
        "SELECT json_value(jsonb '0', '$' RETURNING q DEFAULT 5 ON ERROR)",
        "SELECT json_query(jsonb '{\"b\":0}', '$' RETURNING cc)",
        "SELECT json_query(jsonb '[{\"b\":2},{\"b\":0}]', '$' RETURNING cc[])",
        "SELECT json_value(NULL::jsonb, '$' RETURNING q)",
        "SELECT json_value(jsonb '\"x\"', '$' RETURNING q DEFAULT 0 ON ERROR)",
        "SELECT json_value(jsonb '{}', '$.a' RETURNING q DEFAULT 0 ON EMPTY)",
        "SELECT * FROM json_table(jsonb '{}', '$' COLUMNS (a q PATH '$.a'))",
    ] {
        assert_eq!(s.simple_query(sql).unwrap_err().message, "division by zero", "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT json_query(jsonb '{\"b\":1}', '$' RETURNING cc)")[0], [Datum::Null]);
    assert_eq!(rows(&mut s, "SELECT json_query(NULL::jsonb, '$' RETURNING nn DEFAULT 3 ON ERROR)")[0], [Datum::Int4(3)]);
    assert_eq!(rows(&mut s, "SELECT json_value(jsonb '1', NULL::jsonpath RETURNING nn DEFAULT 4 ON ERROR)")[0], [Datum::Int4(4)]);
    let err = s.simple_query("SELECT json_value(NULL::jsonb, '$' RETURNING nn ERROR ON ERROR)").unwrap_err();
    assert_eq!(err.message, "domain nn does not allow null values");
    let err = s.simple_query("SELECT json_value(NULL::jsonb, '$' RETURNING nn)").unwrap_err();
    assert_eq!(err.message, "could not coerce ON ERROR expression (NULL) to the RETURNING type");
}
