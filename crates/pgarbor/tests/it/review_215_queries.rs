//! Differences that review comments found (issue 215): queries. Expected values were taken from PostgreSQL 18.7.

use crate::support::{execute, seen, session};
use pgarbor::Database;

#[test]
fn a_join_in_parentheses_is_not_the_lone_recursive_reference() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let query = "WITH RECURSIVE r(n) AS (VALUES (1) UNION ALL SELECT * FROM (r CROSS JOIN (VALUES (0)) AS v(x)) \
                 WHERE n < 2) SEARCH DEPTH FIRST BY n SET o SELECT n FROM r";
    // PostgreSQL: each UNION query must have the same number of columns. The join's columns must not be lost.
    assert!(seen(&mut s, query).starts_with("0A000"), "{}", seen(&mut s, query));
    let lone = "WITH RECURSIVE r(n) AS (VALUES (1) UNION ALL SELECT * FROM r WHERE n < 1) \
                SEARCH DEPTH FIRST BY n SET o SELECT n FROM r";
    assert_eq!(seen(&mut s, lone), "1");
}

#[test]
fn a_full_join_on_an_equality_of_two_types_runs() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE d(i int, k date)");
    execute(&mut s, "CREATE TABLE ts(j int, k timestamp)");
    execute(&mut s, "INSERT INTO d VALUES (1,'2024-01-01'),(2,'2024-01-02'),(3,NULL)");
    execute(&mut s, "INSERT INTO ts VALUES (1,'2024-01-01'),(2,'2024-01-01'),(3,'2024-01-03')");
    assert_eq!(
        seen(&mut s, "SELECT d.i, ts.j FROM d FULL JOIN ts ON d.k = ts.k ORDER BY 1, 2"),
        "1|1; 1|2; 2|NULL; 3|NULL; NULL|3"
    );
    // `date = timestamp` cannot hash, so a condition that cannot merge leaves no way to join.
    assert!(seen(&mut s, "SELECT * FROM d FULL JOIN ts ON d.k = ts.k AND d.i < ts.j").starts_with("0A000"));
    execute(&mut s, "CREATE TABLE n(x name)");
    execute(&mut s, "CREATE TABLE t(y text)");
    execute(&mut s, "INSERT INTO n VALUES ('a'),('b')");
    execute(&mut s, "INSERT INTO t VALUES ('b'),('cc')");
    assert_eq!(
        seen(&mut s, "SELECT x::text, y FROM n FULL JOIN t ON x = y AND length(x) < length(y) + 1 ORDER BY 1, 2"),
        "a|NULL; b|b; NULL|cc"
    );
}

#[test]
fn a_prepared_strict_call_of_null_notices_the_replaced_function() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let body = "LANGUAGE plpgsql IMMUTABLE";
    execute(&mut s, &format!("CREATE FUNCTION f(int) RETURNS int {body} STRICT AS 'BEGIN RETURN coalesce($1, 7); END'"));
    execute(&mut s, "PREPARE p AS SELECT f(NULL)");
    assert_eq!(seen(&mut s, "EXECUTE p"), "NULL");
    execute(&mut s, &format!("CREATE OR REPLACE FUNCTION f(int) RETURNS int {body} CALLED ON NULL INPUT AS 'BEGIN RETURN coalesce($1, 7); END'"));
    assert_eq!(seen(&mut s, "EXECUTE p"), "7");
}
