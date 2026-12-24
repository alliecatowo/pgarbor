//! What `pg_get_viewdef` prints for a written alias and a boolean SQL/JSON default (expected values from
//! PostgreSQL 18.6).
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn written_alias_and_boolean_default() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE tt(a int)");
    execute(s, "CREATE VIEW v1 AS SELECT a FROM tt AS tt");
    assert_eq!(rows(s, "SELECT pg_get_viewdef('v1')"), [[Datum::text(" SELECT a\n   FROM tt tt;")]]);
    execute(s, "CREATE VIEW v2 AS SELECT json_value(jsonb '{}', '$.a' RETURNING text DEFAULT true ON EMPTY) x");
    let def = " SELECT JSON_VALUE('{}'::jsonb, '$.\"a\"' RETURNING text DEFAULT 'false'::jsonb ON EMPTY) AS x;";
    assert_eq!(rows(s, "SELECT pg_get_viewdef('v2')"), [[Datum::text(def)]]);
    assert_eq!(rows(s, "SELECT x FROM v2"), [[Datum::text("false")]]);
    let json = "SELECT json_value(jsonb '{}', '$.a' RETURNING text DEFAULT 'true'::jsonb ON EMPTY)";
    assert_eq!(rows(s, json), [[Datum::text("true")]]);
}
