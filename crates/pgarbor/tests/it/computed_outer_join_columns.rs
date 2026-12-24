//! Expressions of a sub-query below an outer join: computed before the join, NULL where it has no partner. Expected values come from PostgreSQL 18.6.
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
fn expressions_that_ignore_null_turn_null_without_a_partner() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t.a, s.x, s.y FROM t LEFT JOIN (SELECT a, coalesce(b, 100) AS x, 7 AS y FROM u) s ON s.a = t.a ORDER BY 1, 2) r",
            "(1,100,7) (2,,) (3,1,7) (3,5,7) (4,,)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a FROM t LEFT JOIN (SELECT a, 7 AS y FROM u) s ON s.a = t.a WHERE s.y IS NULL ORDER BY 1) r",
            "(2) (4)",
        ),
        (
            "SELECT r::text FROM (SELECT s.x, q.y FROM (SELECT a, coalesce(b, 100) AS x FROM u) s FULL JOIN (SELECT a, 1 AS y FROM v) q ON s.a = q.a ORDER BY 1, 2) r",
            "(1,1) (5,1) (100,) (,1)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.b FROM t LEFT JOIN (SELECT a, b > 3 OR a > 2 AS b FROM u) s ON s.a = t.a WHERE s.b IS NOT TRUE ORDER BY 1) r",
            "(1,) (2,) (4,)",
        ),
    ]);
}

#[test]
fn one_sub_query_computes_from_another() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t.a, s.x, q.z FROM t LEFT JOIN (SELECT a, coalesce(b, 100) AS x FROM u) s ON s.a = t.a LEFT JOIN LATERAL (SELECT s.x + 1 AS z, coalesce(s.x, -1) AS n) q ON q.n > 1 ORDER BY 1, 2) r",
            "(1,100,101) (2,,) (3,1,) (3,5,6) (4,,)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, q.x, q.y FROM t LEFT JOIN (SELECT v.a, s.x, coalesce(s.x, v.a) AS y FROM v LEFT JOIN (SELECT a, 5 AS x FROM u) s ON v.a = s.a) q ON t.a = q.a WHERE q.x IS NULL ORDER BY 1) r",
            "(1,,) (2,,) (4,,4)",
        ),
        (
            "SELECT r::text FROM (SELECT q.val, count(*) FROM t LEFT JOIN (SELECT s.z IS NOT NULL AS val FROM v LEFT JOIN (SELECT a, b IS NOT NULL AS z FROM u) s ON v.a = s.a) q ON true GROUP BY 1 ORDER BY 1) r",
            "(f,4) (t,8)",
        ),
    ]);
}

#[test]
fn whole_rows_and_conditions_read_them() {
    check(&[
        (
            "SELECT r::text FROM (SELECT s, s IS NULL FROM t LEFT JOIN (SELECT a, 7 AS y FROM u) s ON s.a = t.a ORDER BY t.a) r",
            "(\"(1,7)\",f) (,t) (\"(3,7)\",f) (\"(3,7)\",f) (,t)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.y FROM t LEFT JOIN (SELECT a, 7 AS y FROM u) s ON s.a = t.a WHERE NOT EXISTS (SELECT 1 FROM v WHERE v.a = t.a AND s.y IS NULL) ORDER BY 1) r",
            "(1,7) (2,) (3,7) (3,7)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, (SELECT count(*) FROM v WHERE coalesce(v.b, 7) = s.y) FROM t LEFT JOIN (SELECT a, 7 AS y FROM u) s ON s.a = t.a ORDER BY 1) r",
            "(1,1) (2,0) (3,1) (3,1) (4,0)",
        ),
    ]);
}

#[test]
fn grouping_sets_make_them_null_one_by_one() {
    check(&[
        (
            "SELECT r::text FROM (SELECT s.y, t.b, count(*) FROM t LEFT JOIN (SELECT a, -1 AS y FROM u) s ON s.a = t.a GROUP BY CUBE (s.y, t.b) ORDER BY 1, 2, 3) r",
            "(-1,1,1) (-1,3,2) (-1,,3) (,0,1) (,0,1) (,1,1) (,3,2) (,,1) (,,1) (,,2) (,,5)",
        ),
        (
            "SELECT r::text FROM (SELECT x, y, count(*) FROM (SELECT 1 AS x, 1 AS y, a FROM t) s GROUP BY GROUPING SETS ((x), (y), ()) ORDER BY 1, 2) r",
            "(1,,4) (,1,4) (,,4)",
        ),
        (
            "SELECT r::text FROM (SELECT x + y, x, sum(z) FROM (VALUES (1, 2, 3)) s(x, y, z) GROUP BY GROUPING SETS ((x + y), (x)) ORDER BY 1, 2) r",
            "(3,,3) (,1,3)",
        ),
    ]);
}

#[test]
fn removed_joins_leave_the_values_of_the_others() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t1.a, s.t1a, s.b FROM t t1 LEFT JOIN LATERAL (SELECT t1.a AS t1a, t2.* FROM t t2) s ON true WHERE t1.a = s.a ORDER BY 1) r",
            "(1,1,1) (2,2,) (3,3,3) (4,4,0)",
        ),
        (
            "SELECT r::text FROM (SELECT s.x FROM t LEFT JOIN (SELECT u.a, coalesce(u.b, 3) AS x FROM u LEFT JOIN (SELECT DISTINCT a FROM v) d ON d.a = u.a) s ON s.a = t.a ORDER BY 1) r",
            "(1) (3) (5) () ()",
        ),
    ]);
}

#[test]
fn a_full_join_matches_a_constant_column() {
    check(&[
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t FULL JOIN (SELECT 3 AS x FROM u WHERE b = 5) s ON t.a = s.x ORDER BY 1) r",
            "(1,) (2,) (3,3) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT q.a, s.x, s.y FROM (SELECT a FROM t WHERE a > 2) q FULL JOIN (SELECT a AS x, 9 AS y FROM u WHERE b IS NULL OR b > 2) s ON q.a = s.x ORDER BY 1, 2) r",
            "(3,3,9) (4,,) (,1,9)",
        ),
    ]);
}

#[test]
fn expressions_of_a_unique_side_keep_their_columns() {
    check(&[
        (
            "SET enable_hashjoin = off; SET enable_mergejoin = off; SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT u.a FROM u WHERE coalesce(u.b, 1) = t.b) ORDER BY 1) r",
            "(1)",
        ),
    ]);
}

/// A value that reads an outer row is a key of the cache over the table where it is computed (PG adds it to the
/// `lateral_vars` of that relation), also where it is only a filter there.
#[test]
fn values_that_read_outer_rows_are_cache_keys() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tk (unique1 int, two int, twenty int);
         INSERT INTO tk SELECT g, g % 2, g % 20 FROM generate_series(0, 9999) g;
         CREATE UNIQUE INDEX tk_u ON tk (unique1);
         ANALYZE tk;
         SET enable_hashjoin = off; SET enable_bitmapscan = off",
    );
    for (select, condition, key) in [
        ("t1.two + 1 AS c1, t2.unique1 AS c2", "ON true", "(t1.two + 1)"),
        ("t1.twenty AS c1, t2.unique1 AS c2, t2.two", "ON t1.two = s.two", "t1.two, t1.twenty"),
    ] {
        let sql = format!(
            "EXPLAIN (COSTS OFF) SELECT count(*) FROM tk t1 LEFT JOIN LATERAL (SELECT {select} FROM tk t2) s {condition} WHERE s.c1 = s.c2 AND t1.unique1 < 1000"
        );
        let plan = rows(&mut s, &sql);
        assert!(plan.contains(&format!("Cache Key: {key}")) && plan.contains("Cache Mode: binary"), "{sql}: {plan}");
    }
}
