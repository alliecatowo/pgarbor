//! Wave 10 Lane 10e integration tests:
//! 1. `partition_aggregate:993,1039`: cost-based `dearest_first` ordering of multilevel
//!    `Parallel Append` children (`p1`, `p3`, `p2`).
//! 2. `partition_aggregate:1207`: per-partition `Finalize GroupAggregate -> Gather Merge -> Sort ->
//!    [Partial HashAggregate | Parallel Append -> Partial HashAggregate]` when `parallel_setup_cost = 0`.
//! 3. `partition_aggregate:1281,1387,1424`: `Finalize GroupAggregate -> Gather Merge -> Sort ->
//!    Parallel Append -> Partial HashAggregate`.
//! 4. `partition_aggregate:1312`: `Gather Merge -> Sort -> Parallel Append -> HashAggregate`
//!    when all partition levels are covered by `GROUP BY`.
//! 5. `select_parallel:252`: `Sort -> Finalize HashAggregate -> Gather -> Partial HashAggregate`
//!    for high-cardinality `GROUP BY stringu1 ORDER BY stringu1`.
//! 6. `select_parallel:1217`: `Append -> [Gather(InitPlan 1), Gather(InitPlan 2)]` when `UNION ALL`
//!    branches reference distinct `Limit`/`Gather` `InitPlan`s.
//! 7. `select_parallel:1254`: `ProjectSet` owns `ARRAY(SubPlan 1)` and `SubPlan 1` above `Gather Merge`.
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

fn setup_pagg_tab_ml(s: &mut Session) {
    execute(
        s,
        "CREATE TABLE pagg_tab_ml (a int, b int, c text) PARTITION BY RANGE(a); \
         CREATE TABLE pagg_tab_ml_p1 PARTITION OF pagg_tab_ml FOR VALUES FROM (0) TO (12); \
         CREATE TABLE pagg_tab_ml_p2 PARTITION OF pagg_tab_ml FOR VALUES FROM (12) TO (20) PARTITION BY LIST (c); \
         CREATE TABLE pagg_tab_ml_p2_s1 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0000', '0001', '0002'); \
         CREATE TABLE pagg_tab_ml_p2_s2 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0003'); \
         CREATE TABLE pagg_tab_ml_p3(b int, c text, a int) PARTITION BY RANGE (b); \
         CREATE TABLE pagg_tab_ml_p3_s1(c text, a int, b int); \
         CREATE TABLE pagg_tab_ml_p3_s2 PARTITION OF pagg_tab_ml_p3 FOR VALUES FROM (7) TO (10); \
         ALTER TABLE pagg_tab_ml_p3 ATTACH PARTITION pagg_tab_ml_p3_s1 FOR VALUES FROM (0) TO (7); \
         ALTER TABLE pagg_tab_ml ATTACH PARTITION pagg_tab_ml_p3 FOR VALUES FROM (20) TO (30); \
         INSERT INTO pagg_tab_ml SELECT i % 30, i % 10, to_char(i % 4, 'FM0000') FROM generate_series(0, 29999) i; \
         ANALYZE pagg_tab_ml; \
         SET enable_partitionwise_aggregate = true; \
         SET enable_incremental_sort = off; \
         SET max_parallel_workers_per_gather = 2",
    );
}

#[test]
fn partition_agg_multilevel_orders_p3_before_p2_and_splits_parallel_plans() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_pagg_tab_ml(&mut s);
    execute(&mut s, "SET parallel_setup_cost = 0");

    // 993 / 1039: p1 (12k), p3 (10k), p2 (8k) order under Parallel Append.
    let p993 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), array_agg(distinct c), count(*) \
         FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3",
    );
    let pos_p1 = p993.find("pagg_tab_ml_p1").expect("p1");
    let pos_p3 = p993.find("pagg_tab_ml_p3_s1").expect("p3_s1");
    let pos_p2 = p993.find("pagg_tab_ml_p2_s1").expect("p2_s1");
    assert!(pos_p1 < pos_p3 && pos_p3 < pos_p2, "expected p1 < p3 < p2:\n{p993}");

    // 1207 / 1281 / 1312 with min_parallel_table_scan_size = '8kB'.
    execute(&mut s, "SET min_parallel_table_scan_size = '8kB'");

    let p1207 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), count(*) \
         FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3",
    );
    assert_eq!(p1207.matches("Finalize GroupAggregate").count(), 3, "{p1207}");
    assert_eq!(p1207.matches("Gather Merge").count(), 3, "{p1207}");
    assert_eq!(p1207.matches("Parallel Append").count(), 2, "{p1207}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT a, sum(b), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3",
        )
        .len(),
        9
    );

    let p1281 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT b, sum(a), count(*) \
         FROM pagg_tab_ml GROUP BY b HAVING avg(a) < 15 ORDER BY 1, 2, 3",
    );
    let pos_pa = p1281.find("Parallel Append").expect("Parallel Append");
    let pos_ph = p1281.find("Partial HashAggregate").expect("Partial HashAggregate");
    assert!(pos_pa < pos_ph, "expected Parallel Append above Partial HashAggregate:\n{p1281}");
    assert_eq!(p1281.matches("Partial HashAggregate").count(), 5, "{p1281}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT b, sum(a), count(*) FROM pagg_tab_ml GROUP BY b HAVING avg(a) < 15 ORDER BY 1, 2, 3",
        )
        .len(),
        5
    );

    let p1312 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), count(*) \
         FROM pagg_tab_ml GROUP BY a, b, c HAVING avg(b) > 7 ORDER BY 1, 2, 3",
    );
    assert!(p1312.starts_with("Gather Merge\n"), "{p1312}");
    assert!(p1312.contains("->  Parallel Append\n"), "{p1312}");
    assert_eq!(p1312.matches("->  HashAggregate\n").count(), 5, "{p1312}");
    assert!(!p1312.contains("Partial"), "{p1312}");
    assert!(!p1312.contains("Parallel Seq Scan"), "{p1312}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT a, sum(b), count(*) FROM pagg_tab_ml GROUP BY a, b, c HAVING avg(b) > 7 ORDER BY 1, 2, 3",
        )
        .len(),
        12
    );
}

#[test]
fn partition_agg_para_pushes_partial_hashagg_below_parallel_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE pagg_tab_para(x int, y int) PARTITION BY RANGE(x); \
         CREATE TABLE pagg_tab_para_p1 PARTITION OF pagg_tab_para FOR VALUES FROM (0) TO (12); \
         CREATE TABLE pagg_tab_para_p2 PARTITION OF pagg_tab_para FOR VALUES FROM (12) TO (22); \
         CREATE TABLE pagg_tab_para_p3 PARTITION OF pagg_tab_para FOR VALUES FROM (22) TO (30); \
         INSERT INTO pagg_tab_para SELECT i % 30, i % 20 FROM generate_series(0, 29999) i; \
         ANALYZE pagg_tab_para; \
         SET enable_partitionwise_aggregate = true; \
         SET enable_incremental_sort = off; \
         SET max_parallel_workers_per_gather = 2; \
         SET min_parallel_table_scan_size = '8kB'; \
         SET parallel_setup_cost = 10",
    );

    let p1387 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT x, sum(y), avg(y), count(*) \
         FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    assert!(p1387.find("Parallel Append") < p1387.find("Partial HashAggregate"), "{p1387}");
    assert_eq!(p1387.matches("Partial HashAggregate").count(), 3, "{p1387}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT x, sum(y), avg(y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
        )
        .len(),
        6
    );

    let p1424 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT y, sum(x), avg(x), count(*) \
         FROM pagg_tab_para GROUP BY y HAVING avg(x) < 12 ORDER BY 1, 2, 3",
    );
    assert!(p1424.find("Parallel Append") < p1424.find("Partial HashAggregate"), "{p1424}");
    assert_eq!(p1424.matches("Partial HashAggregate").count(), 3, "{p1424}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT y, sum(x), avg(x), count(*) FROM pagg_tab_para GROUP BY y HAVING avg(x) < 12 ORDER BY 1, 2, 3",
        )
        .len(),
        4
    );
}

#[test]
fn select_parallel_hash_agg_initplans_and_srf_array_subplan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (unique1 int4, unique2 int4, two int4, ten int4, fivethous int4, tenthous int4, stringu1 name); \
         INSERT INTO tenk1 SELECT i, 9999 - i, i % 2, i % 10, i % 5000, i, 'AA' || (i % 1000) || 'A' \
         FROM generate_series(0, 9999) i; \
         ANALYZE tenk1; \
         ALTER TABLE tenk1 SET (parallel_workers = 4); \
         SET parallel_setup_cost = 0; \
         SET parallel_tuple_cost = 0; \
         SET min_parallel_table_scan_size = 0; \
         SET max_parallel_workers_per_gather = 4",
    );

    // 252: high-cardinality GROUP BY stringu1 ORDER BY stringu1 prefers Finalize HashAggregate.
    let p252 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT stringu1, count(*) FROM tenk1 GROUP BY stringu1 ORDER BY stringu1",
    );
    assert!(p252.contains("->  Finalize HashAggregate"), "{p252}");
    assert!(!p252.contains("Gather Merge"), "{p252}");
    assert_eq!(
        rows(&mut s, "SELECT stringu1, count(*) FROM tenk1 GROUP BY stringu1 ORDER BY stringu1").len(),
        1000
    );

    // 1217: UNION ALL with Limit/Gather InitPlans keeps separate Gather nodes and InitPlans under Append.
    let p1217 = explain(
        &mut s,
        "EXPLAIN (COSTS OFF) \
         SELECT unique1 FROM tenk1 WHERE fivethous = (SELECT unique1 FROM tenk1 WHERE fivethous = 1 LIMIT 1) \
         UNION ALL \
         SELECT unique1 FROM tenk1 WHERE fivethous = (SELECT unique2 FROM tenk1 WHERE fivethous = 1 LIMIT 1) \
         ORDER BY 1",
    );
    assert!(p1217.contains("->  Append\n"), "{p1217}");
    assert!(!p1217.contains("Parallel Append"), "{p1217}");
    let app_pos = p1217.find("->  Append\n").expect("Append");
    let init1_pos = p1217.find("InitPlan 1").expect("InitPlan 1");
    let init2_pos = p1217.find("InitPlan 2").expect("InitPlan 2");
    assert!(app_pos < init1_pos && init1_pos < init2_pos, "{p1217}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT unique1 FROM tenk1 WHERE fivethous = (SELECT unique1 FROM tenk1 WHERE fivethous = 1 LIMIT 1) \
             UNION ALL \
             SELECT unique1 FROM tenk1 WHERE fivethous = (SELECT unique2 FROM tenk1 WHERE fivethous = 1 LIMIT 1) \
             ORDER BY 1",
        ),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(5001)]]
    );

    // 1254: ProjectSet owns ARRAY(SubPlan 1) and SubPlan 1 above Gather Merge.
    let p1254 = explain(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         SELECT generate_series(1, two), array(select generate_series(1, two)) \
         FROM tenk1 ORDER BY tenthous",
    );
    let gm_pos = p1254.find("->  Gather Merge").expect("Gather Merge");
    let arr_pos = p1254.find("ARRAY(SubPlan 1)").expect("ARRAY(SubPlan 1)");
    assert!(arr_pos < gm_pos, "expected ARRAY(SubPlan 1) on ProjectSet above Gather Merge:\n{p1254}");
    assert!(p1254.contains("\n  SubPlan 1\n"), "expected SubPlan 1 attached to ProjectSet:\n{p1254}");
    let got_1254 = rows(
        &mut s,
        "SELECT generate_series(1, two), array(select generate_series(1, two)) \
         FROM tenk1 WHERE tenthous < 4 ORDER BY tenthous",
    );
    assert_eq!(got_1254.len(), 2);
}
