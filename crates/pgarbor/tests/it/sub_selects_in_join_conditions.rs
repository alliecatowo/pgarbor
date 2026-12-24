//! EXISTS and IN in the condition of a join, and sub-queries inside them, are joins themselves. Expected values come from PostgreSQL 18.6.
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
fn an_outer_join_asks_them_of_the_side_it_fills() {
    check(&[
        (
            "EXPLAIN (COSTS OFF) SELECT t.a FROM t LEFT JOIN u ON t.a = u.a AND EXISTS (SELECT 1 FROM v WHERE v.a = u.a)",
            "Merge Right Join   Merge Cond: (u.a = t.a)   ->  Sort         Sort Key: u.a         ->  Hash Join               Hash Cond: (u.a = v.a)               ->  Seq Scan on u               ->  Hash                     ->  HashAggregate                           Group Key: v.a                           ->  Seq Scan on v   ->  Sort         Sort Key: t.a         ->  Seq Scan on t",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, u.b FROM t LEFT JOIN u ON t.a = u.a AND u.a IN (SELECT a FROM v) ORDER BY 1, 2) r",
            "(1,) (2,) (3,1) (3,5) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, u.b FROM t LEFT JOIN u ON t.a = u.a AND NOT EXISTS (SELECT 1 FROM v WHERE v.a = u.a) ORDER BY 1, 2) r",
            "(1,) (2,) (3,) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, s.x FROM t LEFT JOIN (SELECT a, coalesce(b, 4) AS x FROM u) s ON t.a = s.a AND s.x IN (SELECT a FROM v) ORDER BY 1, 2) r",
            "(1,4) (2,) (3,) (4,)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, u.a, u.b FROM t RIGHT JOIN u ON t.a = u.a AND t.b IN (SELECT a FROM v) ORDER BY 2, 3) r",
            "(,1,) (3,3,1) (3,3,5)",
        ),
    ]);
}

#[test]
fn conditions_inside_them_are_joined_below() {
    check(&[
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u JOIN v ON u.a = v.a AND u.a IN (SELECT a FROM t) WHERE u.b > t.b) ORDER BY 1) r",
            "(1) (3) (4)",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM (SELECT a, coalesce(b, 3) AS x FROM u) s WHERE s.x = t.a) ORDER BY 1) r",
            "(2) (4)",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT q.y FROM (SELECT a, coalesce(b, 1) AS x FROM u) s LEFT JOIN (SELECT a, 2 AS y FROM v) q ON q.a = s.a) ORDER BY 1) r",
            "(2)",
        ),
    ]);
}

#[test]
fn grouped_and_combined_sub_queries_are_joined_as_they_are() {
    check(&[
        (
            "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a IN (SELECT b FROM u LIMIT 3)",
            "Hash Semi Join   Hash Cond: (t.a = u.b)   ->  Seq Scan on t   ->  Hash         ->  Limit               ->  Seq Scan on u",
        ),
        (
            "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a IN (SELECT b FROM u EXCEPT ALL SELECT a FROM v)",
            "Hash Join   Hash Cond: (t.a = u.b)   ->  Seq Scan on t   ->  Hash         ->  HashAggregate               Group Key: u.b               ->  HashSetOp Except All                     ->  Seq Scan on u                     ->  Seq Scan on v",
        ),
        (
            "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE (a, b) IN (SELECT a, max(b) FROM u GROUP BY a)",
            "Hash Join   Hash Cond: ((t.a = u.a) AND (t.b = (max(u.b))))   ->  Seq Scan on t   ->  Hash         ->  HashAggregate               Group Key: u.a               ->  Seq Scan on u",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT max(b) FROM u GROUP BY a) ORDER BY 1) r",
            "",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT b FROM u UNION SELECT a FROM v) ORDER BY 1) r",
            "(1) (3) (4)",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT a FROM u GROUP BY a, b) ORDER BY 1) r",
            "(1) (3)",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT b FROM u GROUP BY GROUPING SETS ((b), (b))) ORDER BY 1) r",
            "(1)",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE a IN (SELECT b FROM u WHERE u.a > t.b UNION ALL SELECT a FROM v WHERE v.a > t.b) ORDER BY 1) r",
            "(1) (4)",
        ),
        (
            "SELECT r::text FROM (SELECT a FROM t WHERE (a, b) IN (SELECT a, count(*) FROM u GROUP BY a) ORDER BY 1) r",
            "(1)",
        ),
        (
            "SELECT r::text FROM (SELECT t.a, u.b FROM t LEFT JOIN u ON t.a = u.a AND u.b IN (SELECT count(*) FROM v WHERE v.a > t.a) ORDER BY 1, 2) r",
            "(1,) (2,) (3,1) (4,)",
        ),
    ]);
}
