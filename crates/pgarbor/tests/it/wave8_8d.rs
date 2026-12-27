//! Targeted tests for Wave 8 Lane 8D: PartitionAgg (`Finalize GroupAggregate -> Sort -> Append ->
//! Partial HashAggregate`), `union` `int8_tbl` distinct estimate, and materialized `CTE Scan` stats.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn partition_agg_outer_joins_pick_finalize_groupagg_over_sort_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE pagg_tab1(x int, y int) PARTITION BY RANGE(x);
         CREATE TABLE pagg_tab1_p1 PARTITION OF pagg_tab1 FOR VALUES FROM (0) TO (10);
         CREATE TABLE pagg_tab1_p2 PARTITION OF pagg_tab1 FOR VALUES FROM (10) TO (20);
         CREATE TABLE pagg_tab1_p3 PARTITION OF pagg_tab1 FOR VALUES FROM (20) TO (30);
         CREATE TABLE pagg_tab2(x int, y int) PARTITION BY RANGE(y);
         CREATE TABLE pagg_tab2_p1 PARTITION OF pagg_tab2 FOR VALUES FROM (0) TO (10);
         CREATE TABLE pagg_tab2_p2 PARTITION OF pagg_tab2 FOR VALUES FROM (10) TO (20);
         CREATE TABLE pagg_tab2_p3 PARTITION OF pagg_tab2 FOR VALUES FROM (20) TO (30);
         INSERT INTO pagg_tab1 SELECT i % 30, i % 20 FROM generate_series(0, 299, 2) i;
         INSERT INTO pagg_tab2 SELECT i % 20, i % 30 FROM generate_series(0, 299, 3) i;
         ANALYZE pagg_tab1;
         ANALYZE pagg_tab2;
         SET enable_partitionwise_join TO true;
         SET enable_partitionwise_aggregate TO true;",
    );

    let left_sql = "SELECT b.y, sum(a.y) FROM pagg_tab1 a LEFT JOIN pagg_tab2 b ON a.x = b.y GROUP BY b.y ORDER BY 1 NULLS LAST";
    let left_plan = plan_lines(&mut s, left_sql);
    assert_eq!(
        left_plan.iter().take(6).map(String::as_str).collect::<Vec<_>>(),
        [
            "Finalize GroupAggregate",
            "Group Key: b.y",
            "->  Sort",
            "Sort Key: b.y",
            "->  Append",
            "->  Partial HashAggregate",
        ],
        "unexpected LEFT JOIN plan: {left_plan:?}"
    );
    let left_rows = rows(&mut s, left_sql);
    assert_eq!(left_rows.len(), 6);
    assert_eq!(left_rows[0], vec![Datum::Int4(0), Datum::Int8(500)]);
    assert_eq!(left_rows[5][0], Datum::Null);

    let full_sql = "SELECT a.x, sum(b.x) FROM pagg_tab1 a FULL OUTER JOIN pagg_tab2 b ON a.x = b.y GROUP BY a.x ORDER BY 1 NULLS LAST";
    let full_plan = plan_lines(&mut s, full_sql);
    assert_eq!(
        full_plan.iter().take(6).map(String::as_str).collect::<Vec<_>>(),
        [
            "Finalize GroupAggregate",
            "Group Key: a.x",
            "->  Sort",
            "Sort Key: a.x",
            "->  Append",
            "->  Partial HashAggregate",
        ],
        "unexpected FULL JOIN plan: {full_plan:?}"
    );
    assert_eq!(rows(&mut s, full_sql).len(), 16);
}

#[test]
fn partition_agg_multilevel_uses_finalize_groupagg_over_sort_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE pagg_tab_ml (a int, b int, c text) PARTITION BY RANGE(a);
         CREATE TABLE pagg_tab_ml_p1 PARTITION OF pagg_tab_ml FOR VALUES FROM (0) TO (12);
         CREATE TABLE pagg_tab_ml_p2 PARTITION OF pagg_tab_ml FOR VALUES FROM (12) TO (20) PARTITION BY LIST (c);
         CREATE TABLE pagg_tab_ml_p2_s1 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0000', '0001', '0002');
         CREATE TABLE pagg_tab_ml_p2_s2 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0003');
         CREATE TABLE pagg_tab_ml_p3(b int, c text, a int) PARTITION BY RANGE (b);
         CREATE TABLE pagg_tab_ml_p3_s1(c text, a int, b int);
         CREATE TABLE pagg_tab_ml_p3_s2 PARTITION OF pagg_tab_ml_p3 FOR VALUES FROM (7) TO (10);
         ALTER TABLE pagg_tab_ml_p3 ATTACH PARTITION pagg_tab_ml_p3_s1 FOR VALUES FROM (0) TO (7);
         ALTER TABLE pagg_tab_ml ATTACH PARTITION pagg_tab_ml_p3 FOR VALUES FROM (20) TO (30);
         INSERT INTO pagg_tab_ml SELECT i % 30, i % 10, to_char(i % 4, 'FM0000') FROM generate_series(0, 29999) i;
         ANALYZE pagg_tab_ml;
         SET enable_partitionwise_aggregate TO true;",
    );

    let ml_a = "SELECT a, sum(b), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3";
    let ml_a_plan = plan_lines(&mut s, ml_a);
    assert!(
        ml_a_plan.iter().filter(|l| *l == "->  Finalize GroupAggregate").count() == 2,
        "expected two Finalize GroupAggregate subplans: {ml_a_plan:?}"
    );
    assert!(ml_a_plan.iter().any(|l| l == "->  Sort"), "{ml_a_plan:?}");
    let ml_a_rows = rows(&mut s, ml_a);
    assert_eq!(ml_a_rows.len(), 9);

    let ml_b = "SELECT b, sum(a), count(*) FROM pagg_tab_ml GROUP BY b HAVING avg(a) < 15 ORDER BY 1, 2, 3";
    let ml_b_plan = plan_lines(&mut s, ml_b);
    assert!(
        ml_b_plan.iter().any(|l| l == "->  Finalize GroupAggregate"),
        "expected Finalize GroupAggregate for GROUP BY b: {ml_b_plan:?}"
    );
    assert_eq!(rows(&mut s, ml_b).len(), 5);
}

#[test]
fn union_distinct_int8_tbl_self_eq_uses_merge_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES
            (123, 456),
            (123, 4567890123456789),
            (4567890123456789, 123),
            (4567890123456789, 4567890123456789),
            (4567890123456789, -4567890123456789)",
    );
    execute(&mut s, "VACUUM int8_tbl");

    let sql = "SELECT DISTINCT q1
        FROM (SELECT DISTINCT * FROM int8_tbl i81
              UNION ALL
              SELECT DISTINCT * FROM int8_tbl i82) ss
        WHERE q2 = q2";
    let got = plan_lines(&mut s, sql);
    assert_eq!(
        got,
        [
            "Unique",
            "->  Merge Append",
            "Sort Key: \"*SELECT* 1\".q1",
            "->  Subquery Scan on \"*SELECT* 1\"",
            "->  Unique",
            "->  Sort",
            "Sort Key: i81.q1, i81.q2",
            "->  Seq Scan on int8_tbl i81",
            "Filter: (q2 IS NOT NULL)",
            "->  Subquery Scan on \"*SELECT* 2\"",
            "->  Unique",
            "->  Sort",
            "Sort Key: i82.q1, i82.q2",
            "->  Seq Scan on int8_tbl i82",
            "Filter: (q2 IS NOT NULL)",
        ]
    );
    assert_eq!(
        rows(&mut s, sql),
        vec![vec![Datum::Int8(123)], vec![Datum::Int8(4567890123456789)]]
    );
}

#[test]
fn materialized_cte_scan_propagates_distinct_stats_to_semijoin() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tenk1 (unique1 int4, unique2 int4, ten int4)");
    execute(&mut s, "INSERT INTO tenk1 SELECT i, i, i % 10 FROM generate_series(0, 9999) i");
    execute(&mut s, "CREATE UNIQUE INDEX tenk1_unique1 ON tenk1(unique1)");
    execute(&mut s, "ANALYZE tenk1");

    let q1 = "WITH x AS MATERIALIZED (SELECT unique1 FROM tenk1 b)
              SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)";
    let p1 = plan_lines(&mut s, q1);
    assert!(
        p1.iter().any(|l| l.contains("Semi Join")),
        "expected Semi Join instead of Nested Loop: {p1:?}"
    );
    assert_eq!(rows(&mut s, q1), vec![vec![Datum::Int8(10000)]]);

    let q2 = "WITH x AS MATERIALIZED (SELECT unique1 FROM tenk1 b ORDER BY unique1)
              SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)";
    let p2 = plan_lines(&mut s, q2);
    assert!(
        p2.iter().any(|l| l.contains("Semi Join")),
        "expected Semi Join instead of Nested Loop: {p2:?}"
    );
    assert_eq!(rows(&mut s, q2), vec![vec![Datum::Int8(10000)]]);
}
