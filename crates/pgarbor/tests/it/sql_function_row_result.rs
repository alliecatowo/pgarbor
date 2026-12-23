//! A SQL function returning a domain over a composite type coerces its ROW(...) result field by field.
use crate::support::{execute, rows, session};
use pgarbor::Database;

#[test]
fn sql_function_row_result_converts_to_domain_over_composite() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE dcomp AS (r float8, i float8)");
    execute(&mut s, "CREATE DOMAIN dcompd AS dcomp CHECK ((VALUE).r > 0)");
    execute(&mut s, "CREATE FUNCTION makedcomp(r float8, i float8) RETURNS dcompd AS 'select row(r, i)' LANGUAGE sql");
    assert_eq!(rows(&mut s, "SELECT * FROM makedcomp(1, 2) m").len(), 1);
    let error = s.simple_query("SELECT * FROM makedcomp(0, 2) m").expect_err("CHECK fails");
    assert_eq!(error.sqlstate.code(), "23514");
}
