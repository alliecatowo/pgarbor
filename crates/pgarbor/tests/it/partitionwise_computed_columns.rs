//! Values of merged sub-queries in joins that are done partition by partition. Expected values come from PostgreSQL 18.6.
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
    CREATE TABLE p (a int, b int) PARTITION BY RANGE (a); CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (3);
    CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (3) TO (9); CREATE TABLE q (a int, b int) PARTITION BY RANGE (a);
    CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (3); CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (3) TO (9);
    INSERT INTO p VALUES (1, 1), (2, 2), (4, 4), (5, 5); INSERT INTO q VALUES (2, NULL), (4, 6);";

#[test]
fn each_part_of_the_join_computes_its_own() {
    check(&[
        (
            "SET enable_partitionwise_join = on; EXPLAIN (COSTS OFF) SELECT p.a, s.y FROM p LEFT JOIN (SELECT a, 7 AS y FROM q) s ON p.a = s.a",
            "Append   ->  Merge Left Join         Merge Cond: (p_1.a = q_1.a)         ->  Sort               Sort Key: p_1.a               ->  Seq Scan on p1 p_1         ->  Sort               Sort Key: q_1.a               ->  Seq Scan on q1 q_1   ->  Merge Left Join         Merge Cond: (p_2.a = q_2.a)         ->  Sort               Sort Key: p_2.a               ->  Seq Scan on p2 p_2         ->  Sort               Sort Key: q_2.a               ->  Seq Scan on q2 q_2",
        ),
        (
            "SELECT r::text FROM (SELECT p.a, s.x, s.y FROM p LEFT JOIN (SELECT a, coalesce(b, 3) AS x, 7 AS y FROM q) s ON p.a = s.a ORDER BY 1) r",
            "(1,,) (2,3,7) (4,6,7) (5,,)",
        ),
        (
            "SELECT r::text FROM (SELECT s.x, r.y FROM (SELECT a, 50 AS x FROM p) s FULL JOIN (SELECT a, b, 6 AS y FROM q) r ON s.a = r.a WHERE s.x > 60 OR r.y = r.b ORDER BY 1) r",
            "(50,6)",
        ),
        (
            "SELECT r::text FROM (SELECT s.y, count(*) FROM p LEFT JOIN (SELECT a, 7 AS y FROM q) s ON p.a = s.a GROUP BY s.y ORDER BY 1) r",
            "(7,2) (,2)",
        ),
    ]);
}

#[test]
fn partitions_test_what_a_value_from_other_rows_is_compared_with() {
    check(&[
        (
            "SELECT r::text FROM (SELECT p.a, s.a AS sa, s.pb FROM p LEFT JOIN LATERAL (SELECT p.b AS pb, q.* FROM q) s ON p.a = s.a WHERE s.pb = s.b - 2 ORDER BY 1) r",
            "(4,4,4)",
        ),
        (
            "SET enable_partitionwise_join = on; SELECT r::text FROM (SELECT p.a, s.a AS sa, s.pb FROM p LEFT JOIN LATERAL (SELECT p.b AS pb, q.* FROM q) s ON p.a = s.a WHERE s.pb = s.b - 2 ORDER BY 1) r",
            "(4,4,4)",
        ),
    ]);
}
