//! Review findings on the parity change; the expected values are PostgreSQL 18.6's.

use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

fn ints(values: &[i32]) -> Vec<Datum> {
    values.iter().map(|v| Datum::Int4(*v)).collect()
}

fn refused(s: &mut pgarbor::Session, sql: &str, sqlstate: &[u8; 5], message: &str) -> pgarbor_common::PgError {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((&error.sqlstate.0, error.message.as_str()), (sqlstate, message), "{sql}");
    error
}

#[test]
fn a_column_of_a_view_keeps_its_dependency_on_its_type() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS ENUM ('a')");
    execute(&mut s, "CREATE VIEW v AS SELECT 'a'::e AS c");
    let sql = "SELECT pg_describe_object(classid, objid, objsubid) FROM pg_depend \
               WHERE refobjid = 'e'::regtype AND deptype = 'n' AND classid <> 'pg_type'::regclass ORDER BY 1";
    assert_eq!(rows(&mut s, sql), vec![vec![text("column c of view v")], vec![text("rule _RETURN on view v")]]);
}

#[test]
fn a_tablespace_with_a_moved_information_schema_table_is_not_empty() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "SET allow_in_place_tablespaces = on");
    execute(&mut s, "CREATE TABLESPACE ts LOCATION ''");
    execute(&mut s, "ALTER TABLE information_schema.sql_sizing SET TABLESPACE ts");
    refused(&mut s, "DROP TABLESPACE ts", b"55000", "tablespace \"ts\" is not empty");
    execute(&mut s, "ALTER TABLE information_schema.sql_sizing SET TABLESPACE pg_default");
    execute(&mut s, "DROP TABLESPACE ts");
}
