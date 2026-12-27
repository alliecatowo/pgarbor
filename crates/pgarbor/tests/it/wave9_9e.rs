//! Wave 9E integration tests:
//! 1. `Finalize GroupAggregate -> Gather Merge -> Sort -> Partial HashAggregate` (`partition_aggregate`, `select_parallel`).
//! 2. Exclusive per-worker nonpartial `Parallel Append` for whole aggregates (`partition_aggregate:983,1013,1027`)
//!    and mixed serial/parallel `Parallel Append` (`partition_aggregate:1452,1486`).
//! 3. `Result` placement below `Gather Merge` (`select_parallel:753`) and leader-broadcast `InitPlan` with `Limit` (`select_parallel:1217`).
//! 4. Partitioned table `share_of_entry` selectivity fallback (`partition_aggregate:759,799`, `partition_join:1941`).
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn finalize_group_agg_gather_merge_sort_partial_hashagg() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE pagg_tab_para(x int, y int) PARTITION BY RANGE(x); \
         CREATE TABLE pagg_tab_para_p1 PARTITION OF pagg_tab_para FOR VALUES FROM (0) TO (12); \
         CREATE TABLE pagg_tab_para_p2 PARTITION OF pagg_tab_para FOR VALUES FROM (12) TO (22); \
         CREATE TABLE pagg_tab_para_p3 PARTITION OF pagg_tab_para FOR VALUES FROM (22) TO (30); \
         INSERT INTO pagg_tab_para SELECT i % 30, i % 20 FROM generate_series(0, 29999) i; \
         ALTER TABLE pagg_tab_para_p1 SET (parallel_workers = 0); \
         ALTER TABLE pagg_tab_para_p3 SET (parallel_workers = 0); \
         ANALYZE pagg_tab_para; \
         SET enable_partitionwise_aggregate = true; \
         SET max_parallel_workers_per_gather = 2; \
         SET min_parallel_table_scan_size = '8kB'; \
         SET parallel_setup_cost = 10",
    );
    let plan = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT x, sum(y), avg(y), sum(x+y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    assert!(plan.contains("Finalize GroupAggregate"), "{plan}");
    assert!(plan.contains("Gather Merge"), "{plan}");
    assert!(plan.contains("Partial HashAggregate"), "{plan}");
    assert!(plan.contains("Sort Key: pagg_tab_para.x"), "{plan}");
    assert!(plan.contains("->  Seq Scan on pagg_tab_para_p1"), "{plan}");
    assert!(plan.contains("->  Parallel Seq Scan on pagg_tab_para_p2"), "{plan}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT x, sum(y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3"
        )
        .len(),
        6
    );

    // All three partitions with parallel_workers = 0 execute exclusively per worker.
    execute(&mut s, "ALTER TABLE pagg_tab_para_p2 SET (parallel_workers = 0); ANALYZE pagg_tab_para");
    let all_serial = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT x, sum(y), avg(y), sum(x+y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    assert!(all_serial.contains("Finalize GroupAggregate"), "{all_serial}");
    assert!(all_serial.contains("Parallel Append"), "{all_serial}");
    assert!(!all_serial.contains("Parallel Seq Scan"), "{all_serial}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT x, sum(y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3"
        )
        .len(),
        6
    );
}

#[test]
fn nonpartial_parallel_append_keeps_exact_whole_agg_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE pagg_tab_ml (a int, b int, c text) PARTITION BY RANGE(a); \
         CREATE TABLE pagg_tab_ml_p1 PARTITION OF pagg_tab_ml FOR VALUES FROM (0) TO (10); \
         CREATE TABLE pagg_tab_ml_p2 PARTITION OF pagg_tab_ml FOR VALUES FROM (10) TO (20) PARTITION BY LIST (c); \
         CREATE TABLE pagg_tab_ml_p2_s1 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0000', '0001'); \
         CREATE TABLE pagg_tab_ml_p2_s2 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0002', '0003'); \
         CREATE TABLE pagg_tab_ml_p3 PARTITION OF pagg_tab_ml FOR VALUES FROM (20) TO (30) PARTITION BY RANGE (b); \
         CREATE TABLE pagg_tab_ml_p3_s1 PARTITION OF pagg_tab_ml_p3 FOR VALUES FROM (0) TO (5); \
         CREATE TABLE pagg_tab_ml_p3_s2 PARTITION OF pagg_tab_ml_p3 FOR VALUES FROM (5) TO (10); \
         INSERT INTO pagg_tab_ml SELECT i % 30, i % 10, to_char(i % 4, 'FM0000') FROM generate_series(0, 29999) i; \
         ANALYZE pagg_tab_ml; \
         SET enable_partitionwise_aggregate = true; \
         SET parallel_setup_cost = 0",
    );
    let plan = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), array_agg(distinct c), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3",
    );
    assert!(plan.starts_with("Gather\n"), "{plan}");
    assert!(plan.contains("Parallel Append"), "{plan}");
    assert!(!plan.contains("Partial"), "{plan}");
    assert!(!plan.contains("Parallel Seq Scan"), "{plan}");

    let got = rows(
        &mut s,
        "SELECT a, sum(b), array_agg(distinct c), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3",
    );
    assert_eq!(got.len(), 9, "expected 9 exact rows, got {got:?}");
    assert_eq!(got[0][0], Datum::Int4(0));
    assert_eq!(got[0][3], Datum::Int8(1000));
    assert_eq!(got[8][0], Datum::Int4(22));
    assert_eq!(got[8][3], Datum::Int8(1000));
}

#[test]
fn select_parallel_result_below_gather_merge_and_initplan_broadcast() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1(unique1 int, unique2 int, two int, ten int, twenty int, fivethous int); \
         INSERT INTO tenk1 SELECT i, 9999 - i, i % 2, i % 10, i % 20, i % 5000 FROM generate_series(0, 9999) i; \
         ANALYZE tenk1; \
         ALTER TABLE tenk1 SET (parallel_workers = 4); \
         SET parallel_setup_cost = 0; \
         SET parallel_tuple_cost = 0; \
         SET max_parallel_workers_per_gather = 4; \
         CREATE FUNCTION sp_simple_func(var1 integer) RETURNS integer AS $$ BEGIN RETURN var1 + 10; END; $$ LANGUAGE plpgsql PARALLEL SAFE; \
         CREATE FUNCTION parallel_safe_volatile(a int) RETURNS int AS $$ BEGIN RETURN a; END; $$ LANGUAGE plpgsql VOLATILE PARALLEL SAFE",
    );
    let sp753 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF, VERBOSE) SELECT ten, sp_simple_func(ten) FROM tenk1 WHERE ten < 100 ORDER BY ten",
    );
    assert_eq!(
        sp753,
        "Gather Merge\n  Output: ten, (sp_simple_func(ten))\n  Workers Planned: 4\n  ->  Result\n        Output: ten, sp_simple_func(ten)\n        ->  Sort\n              Output: ten\n              Sort Key: tenk1.ten\n              ->  Parallel Seq Scan on public.tenk1\n                    Output: ten\n                    Filter: (tenk1.ten < 100)"
    );

    let sp1049 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM tenk1 GROUP BY twenty, parallel_safe_volatile(two)",
    );
    assert!(sp1049.contains("Finalize GroupAggregate"), "{sp1049}");
    assert!(sp1049.contains("Gather Merge"), "{sp1049}");
    assert!(sp1049.contains("Sort Key: twenty, (parallel_safe_volatile(two))"), "{sp1049}");
    assert!(sp1049.contains("Partial HashAggregate"), "{sp1049}");

    let sp1217 = rows(
        &mut s,
        "SELECT unique1 FROM tenk1 WHERE fivethous = (SELECT unique1 FROM tenk1 WHERE fivethous = 1 LIMIT 1) \
         UNION ALL \
         SELECT unique1 FROM tenk1 WHERE fivethous = (SELECT unique2 FROM tenk1 WHERE fivethous = 1 LIMIT 1) \
         ORDER BY 1",
    );
    assert_eq!(sp1217, vec![vec![Datum::Int4(1)], vec![Datum::Int4(5001)]]);
}

#[test]
fn clausesel_partitioned_table_prefers_hash_aggregate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE plt1 (a int, b int, c text) PARTITION BY LIST(c); \
         CREATE TABLE plt1_p1 PARTITION OF plt1 FOR VALUES IN ('0000', '0001'); \
         CREATE TABLE plt1_p2 PARTITION OF plt1 FOR VALUES IN ('0002', '0003'); \
         CREATE TABLE plt1_p3 PARTITION OF plt1 DEFAULT; \
         INSERT INTO plt1 SELECT i, i, to_char(i % 5, 'FM0000') FROM generate_series(0, 499) i; \
         ANALYZE plt1; \
         CREATE TABLE plt2 (a int, b int, c text) PARTITION BY LIST(c); \
         CREATE TABLE plt2_p1 PARTITION OF plt2 FOR VALUES IN ('0000', '0001'); \
         CREATE TABLE plt2_p2 PARTITION OF plt2 FOR VALUES IN ('0002', '0003'); \
         CREATE TABLE plt2_p3 PARTITION OF plt2 DEFAULT; \
         INSERT INTO plt2 SELECT i, i, to_char(i % 5, 'FM0000') FROM generate_series(0, 499) i; \
         ANALYZE plt2; \
         SET enable_partitionwise_join = true; \
         SET enable_partitionwise_aggregate = true",
    );
    let plan = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT avg(t1.a), avg(t2.b), t1.c, t2.c FROM plt1 t1 RIGHT JOIN plt2 t2 ON t1.c = t2.c WHERE t1.a % 25 = 0 GROUP BY t1.c, t2.c ORDER BY t1.c, t2.c",
    );
    assert!(plan.contains("HashAggregate"), "{plan}");
    assert!(!plan.contains("GroupAggregate"), "{plan}");
}
