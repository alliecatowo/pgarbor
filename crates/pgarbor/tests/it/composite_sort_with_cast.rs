//! A composite type with an implicit cast to a number still sorts and groups as a record (PostgreSQL 18.7).

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn an_implicit_cast_does_not_make_the_sort_operator_ambiguous() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TYPE c AS (v int)",
        "CREATE FUNCTION c_to_int(c) RETURNS int LANGUAGE sql AS 'SELECT ($1).v'",
        "CREATE CAST (c AS int) WITH FUNCTION c_to_int(c) AS IMPLICIT",
        "CREATE TABLE t(a c)",
        "INSERT INTO t VALUES (row(2)), (row(1)), (row(2))",
    ] {
        execute(&mut s, sql);
    }
    let found = rows(&mut s, "SELECT c_to_int(a), count(*) FROM t GROUP BY a ORDER BY a DESC");
    assert_eq!(found, [[Datum::Int4(2), Datum::Int8(2)], [Datum::Int4(1), Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT DISTINCT a FROM t").len(), 2);
    // A column that cannot be compared still says so, whatever rows there are.
    execute(&mut s, "CREATE TYPE j AS (x json)");
    execute(&mut s, "CREATE TABLE jt(a j)");
    let error = s.simple_query("SELECT * FROM jt ORDER BY a").expect_err("json has no order");
    assert_eq!(error.message, "could not identify an ordering operator for type j");
}
