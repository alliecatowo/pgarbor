//! Wave 6G regression tests covering planner/optimizer/join/partition fixes across
//! `equivclass`, `subselect`, `partition_prune`, `partition_aggregate`, `partition_join`, and `join`.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn using_alias_duplicate_suppresses_error_position() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE j1 (i int); CREATE TABLE j2 (i int);");
    let err = s
        .simple_query("SELECT * FROM j1 a1 JOIN j2 a2 USING (i) AS a1")
        .expect_err("duplicate USING alias must fail");
    assert_eq!(err.sqlstate.code(), "42712");
    assert_eq!(err.message, "table name \"a1\" specified more than once");
    assert_eq!(err.position, None, "PG suppresses LINE 1: position for USING alias duplicate");
}

#[test]
fn partition_prune_keeps_distinct_explicit_non_icu_collations() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE coll_pruning_multi (a text)
           PARTITION BY RANGE (substr(a, 1) COLLATE \"POSIX\", substr(a, 1) COLLATE \"C\");
         CREATE TABLE coll_pruning_multi1 PARTITION OF coll_pruning_multi FOR VALUES FROM ('a', 'a') TO ('a', 'e');
         CREATE TABLE coll_pruning_multi2 PARTITION OF coll_pruning_multi FOR VALUES FROM ('a', 'e') TO ('a', 'z');
         CREATE TABLE coll_pruning_multi3 PARTITION OF coll_pruning_multi FOR VALUES FROM ('b', 'a') TO ('b', 'e');",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM coll_pruning_multi
         WHERE substr(a, 1) = 'e' COLLATE \"C\" AND substr(a, 1) = 'a' COLLATE \"POSIX\"",
    );
    assert!(
        plan.iter().any(|l| l.contains("Seq Scan on coll_pruning_multi2")),
        "expected pruning to coll_pruning_multi2, got {plan:?}"
    );
    assert!(
        !plan.iter().any(|l| l.contains("coll_pruning_multi1") || l.contains("coll_pruning_multi3")),
        "expected non-matching partitions to be pruned, got {plan:?}"
    );
    assert!(
        !plan.iter().any(|l| l.contains("'a'::text COLLATE \"POSIX\" = 'e'::text COLLATE \"C\"")),
        "C and POSIX collations must not share an equivalence class, got {plan:?}"
    );
}

#[test]
fn partition_aggregate_dummy_result_unqualified_group_key_and_no_redundant_merge_append() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_aggregate TO true;
         SET max_parallel_workers_per_gather TO 0;
         SET enable_incremental_sort TO off;
         CREATE TABLE pagg_tab (a int, b int, c text, d int) PARTITION BY LIST (c);
         CREATE TABLE pagg_tab_p1 PARTITION OF pagg_tab FOR VALUES IN ('0000', '0001', '0002', '0003');
         CREATE TABLE pagg_tab_p2 PARTITION OF pagg_tab FOR VALUES IN ('0004', '0005', '0006', '0007');
         INSERT INTO pagg_tab SELECT i % 20, i % 30, '000' || (i % 8)::text, i % 10 FROM generate_series(0, 199) i;
         ANALYZE pagg_tab;",
    );
    let dummy_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT c, sum(a) FROM pagg_tab WHERE 1 = 2 GROUP BY c",
    );
    assert!(
        dummy_plan.iter().any(|l| l.trim() == "Group Key: c"),
        "expected unqualified Group Key: c over dummy Result, got {dummy_plan:?}"
    );
    execute(&mut s, "SET enable_hashagg TO false;");
    let sort_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT c, sum(a), avg(b), count(*) FROM pagg_tab
         GROUP BY 1 HAVING avg(d) < 15 ORDER BY 1, 2, 3",
    );
    assert!(sort_plan.iter().any(|l| l.contains("->  Append")), "expected Append under Sort, got {sort_plan:?}");
    assert!(!sort_plan.iter().any(|l| l.contains("Merge Append")), "redundant Merge Append under Sort: {sort_plan:?}");
    assert_eq!(rows(&mut s, "SELECT c, sum(a), avg(b), count(*) FROM pagg_tab GROUP BY 1 HAVING avg(d) < 15 ORDER BY 1, 2, 3").len(), 8);
}

#[test]
fn partition_join_dummy_side_avoids_per_partition_dummy_joins() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join TO true;
         CREATE TABLE prt1_l (a int, b int, c varchar) PARTITION BY RANGE (a);
         CREATE TABLE prt1_l_p1 PARTITION OF prt1_l FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt1_l_p2 PARTITION OF prt1_l FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt2_l (a int, b int, c varchar) PARTITION BY RANGE (b);
         CREATE TABLE prt2_l_p1 PARTITION OF prt2_l FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt2_l_p2 PARTITION OF prt2_l FOR VALUES FROM (250) TO (500);
         INSERT INTO prt2_l VALUES (1, 10, 'x'), (2, 300, 'y');",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t2.b FROM
           (SELECT * FROM prt1_l WHERE a = 1 AND a = 2) t1
           RIGHT JOIN prt2_l t2 ON t1.a = t2.b AND t1.b = t2.a AND t1.c = t2.c",
    );
    let dummy_count = plan.iter().filter(|l| l.contains("One-Time Filter: false")).count();
    assert_eq!(dummy_count, 1, "expected single dummy Result instead of per-partition joins: {plan:?}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT t1.a, t2.b FROM
               (SELECT * FROM prt1_l WHERE a = 1 AND a = 2) t1
               RIGHT JOIN prt2_l t2 ON t1.a = t2.b AND t1.b = t2.a AND t1.c = t2.c
             ORDER BY t2.b",
        ),
        vec![vec![Datum::Null, Datum::Int4(10)], vec![Datum::Null, Datum::Int4(300)]]
    );
}

#[test]
fn subselect_lateral_values_in_pulls_up_to_semi_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE vsem (unique1 int, unique2 int, ten int);
         INSERT INTO vsem VALUES (0, 1, 0), (1, 2, 1), (2, 2, 2), (5, 9, 5);",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT ten FROM vsem t WHERE unique1 IN (VALUES (0), (unique2))",
    );
    assert!(
        plan.iter().any(|l| l.contains("Semi Join")),
        "expected lateral VALUES IN to pull up into Semi Join, got {plan:?}"
    );
    assert_eq!(
        rows(&mut s, "SELECT ten FROM vsem t WHERE unique1 IN (VALUES (0), (unique2)) ORDER BY ten"),
        vec![vec![Datum::Int4(0)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn join_keeps_result_rte_referenced_by_nested_placeholder() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT s1.x
               FROM (VALUES (1)) AS v(x),
                    LATERAL (SELECT v.x + 1, 2) AS s1(x, y)
                    CROSS JOIN generate_series(s1.y, s1.y) AS g
               GROUP BY GROUPING SETS (1, 1)";
    let plan = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}"));
    assert!(
        plan.iter().any(|l| l.contains("HashAggregate")),
        "expected HashAggregate plan instead of 2-way join failure, got {plan:?}"
    );
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(2)], vec![Datum::Int4(2)]]);
}

#[test]
fn explain_skips_dead_correlated_subplans_from_discarded_paths() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES (123, 456), (4567890123456789, 123);
         CREATE TABLE tenk1 (unique1 int, unique2 int, ten int, hundred int, odd int, thousand int);
         CREATE TABLE tenk2 (unique1 int, unique2 int, ten int, hundred int, odd int, thousand int);
         CREATE INDEX tenk2_hundred ON tenk2 (hundred);
         INSERT INTO tenk2 SELECT i, i, i % 10, i % 100, i % 2, i % 1000 FROM generate_series(0, 999) i;
         ANALYZE tenk1;
         ANALYZE tenk2;",
    );
    let sub_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM tenk1 a LEFT JOIN tenk2 b
         ON b.hundred IN (SELECT min(c.hundred) FROM tenk2 c WHERE c.odd = b.odd)",
    );
    assert!(
        sub_plan.iter().any(|l| l.contains("Index Scan using tenk2_hundred")),
        "expected minmax index InitPlan without deparse error, got {sub_plan:?}"
    );
    let join_sql = "SELECT * FROM (VALUES (0), (1)) v(id),
                    LATERAL (SELECT * FROM int8_tbl t1,
                             LATERAL (SELECT * FROM
                                        (SELECT * FROM int8_tbl t2
                                         WHERE (q1, random() > 0) = ANY (SELECT q2, random() > 0 FROM int8_tbl t3
                                                         WHERE q2 = (SELECT greatest(t1.q1, t2.q2))
                                                           AND (SELECT v.id = 0)) OFFSET 0) ss2) ss
                             WHERE t1.q1 = ss.q2) ss0";
    let join_plan = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {join_sql}"));
    assert!(
        join_plan.iter().any(|l| l.contains("Subquery Scan on ss2")),
        "expected nested correlated ANY SubPlan without deparse error, got {join_plan:?}"
    );
    assert!(rows(&mut s, join_sql).is_empty());
}

#[test]
fn explain_on_conflict_do_update_attaches_correlated_subplan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE insertconflicttest (key int4, fruit text);
         CREATE UNIQUE INDEX both_index_key ON insertconflicttest (key);",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         INSERT INTO insertconflicttest VALUES (0, 'Crowberry')
         ON CONFLICT (key) DO UPDATE SET fruit = excluded.fruit
         WHERE EXISTS (SELECT 1 FROM insertconflicttest ii WHERE ii.key = excluded.key)",
    );
    assert!(
        plan.iter().any(|l| l.contains("Conflict Filter: EXISTS(SubPlan 1)")),
        "expected Conflict Filter with SubPlan 1, got {plan:?}"
    );
    assert!(
        plan.iter().any(|l| l.trim() == "SubPlan 1"),
        "expected attached SubPlan 1 block under Insert, got {plan:?}"
    );
}

#[test]
fn partitionwise_join_skips_whole_row_reference_above_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join TO on;
         SET enable_partitionwise_aggregate TO on;
         CREATE TABLE pagg_tab1(x int, y int) PARTITION BY RANGE(x);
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
         ANALYZE pagg_tab2;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.x, sum(t1.y), count(t1)
         FROM pagg_tab1 t1, pagg_tab2 t2
         WHERE t1.x = t2.y
         GROUP BY t1.x
         ORDER BY 1, 2, 3",
    );
    assert_eq!(
        plan.iter().filter(|l| l.contains("HashAggregate")).count(),
        1,
        "whole-row count(t1) must disable partitionwise join/agg, got {plan:?}"
    );
    assert!(
        plan.iter().any(|l| l.contains("->  Hash Join")),
        "expected single Hash Join under HashAggregate, got {plan:?}"
    );
}
