//! Sub-queries without FROM, one-row VALUES lists and constant functions as sides of outer joins. Expected values come from PostgreSQL 18.6.
use crate::support::{execute, session};
use pgarbor::{Database, Session, StatementResult};

/// The rows of the last statement, each written as a row.
fn rows(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join(" "),
        other => panic!("expected rows: {other:?}"),
    }
}

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (sql, expected) in cases {
        assert_eq!(rows(&mut s, sql), *expected, "{sql}");
    }
}

const TABLES: &str = "
    CREATE TABLE t (a int, b int); CREATE TABLE u (a int, b int); CREATE TABLE v (a int, b int); CREATE TABLE e (a int);
    INSERT INTO t VALUES (1, 1), (2, NULL), (3, 3), (4, 0);
    INSERT INTO u VALUES (1, NULL), (3, 5), (3, 1);
    INSERT INTO v VALUES (3, NULL), (4, 2);";

#[test]
fn their_columns_are_null_without_a_partner() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t LEFT JOIN (SELECT 1 AS x) s ON t.a > 2 ORDER BY 1) r",
            "(1,) (2,) (3,1) (4,1)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t LEFT JOIN (SELECT 1 AS x) s ON true ORDER BY 1) r",
            "(1,1) (2,1) (3,1) (4,1)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t LEFT JOIN (SELECT 1 AS x WHERE false) s ON true ORDER BY 1) r",
            "(1,) (2,) (3,) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, f FROM t LEFT JOIN abs(-3) f ON f = t.a ORDER BY 1) r",
            "(1,) (2,) (3,3) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT * FROM (VALUES (1, 2)) v(p, q) LEFT JOIN (VALUES (2, 4)) w(p, q) ON v.p = w.p) r",
            "(1,2,,)",
        ),
    ]);
}

#[test]
fn they_compute_from_the_rows_around_them() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t.a, s.x, s.y FROM t LEFT JOIN LATERAL (SELECT coalesce(t.b, 7) AS x, 5 AS y WHERE t.a > 1) s ON true ORDER BY 1) r",
            "(1,,) (2,7,5) (3,3,5) (4,0,5)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.y, q.z FROM t LEFT JOIN LATERAL (SELECT coalesce(t.b, 7) AS x, 5 AS y) s ON s.x > 2 LEFT JOIN LATERAL (SELECT s.x + s.y AS z) q ON q.z > 8 ORDER BY 1) r",
            "(1,,) (2,5,12) (3,5,) (4,,)",
        ),
    ]);
}

#[test]
fn full_joins_have_conditions_and_rows_of_them() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t FULL JOIN (SELECT 9 AS x) s ON t.a = s.x ORDER BY 1) r",
            "(1,) (2,) (3,) (4,) (,9)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t FULL JOIN (SELECT 1 AS x WHERE false) s ON t.a = s.x ORDER BY 1) r",
            "(1,) (2,) (3,) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT * FROM (SELECT 1 AS a) x FULL JOIN (SELECT 1 AS a) y USING (a) FULL JOIN (SELECT 2 AS a) z USING (a) ORDER BY 1) r",
            "(1) (2)",
        ),
    ]);
}

#[test]
fn they_group_beside_nulled_rows() {
    check(&[
        (
            "SELECT r::text FROM (SELECT s.x, u.b, count(*) FROM (SELECT 5 AS x) s CROSS JOIN u RIGHT JOIN t ON u.a = t.a GROUP BY CUBE (s.x, u.b) ORDER BY 1, 2, 3) r",
            "(5,1,1) (5,5,1) (5,,1) (5,,3) (,1,1) (,5,1) (,,2) (,,2) (,,3) (,,5)",
        ),
        (
            "SELECT r::text FROM (SELECT x, y, count(*) FROM (SELECT 1 AS x, 2 AS y) s GROUP BY GROUPING SETS ((x), (y), ()) ORDER BY 1, 2) r",
            "(1,,1) (,2,1) (,,1)",
        ),
    ]);
}
