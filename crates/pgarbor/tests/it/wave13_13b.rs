//! Wave 13 lane 13B integration tests covering `select_parallel:697`,
//! `partition_aggregate:1466,1500`, and `partition_prune:3601,3621,4373,4766,4779,4949`.

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;

fn explain_text(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text line in EXPLAIN output, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `select_parallel:697`: lateral join qual stays on `Subquery Scan on t2` instead of
/// pushing down into `Seq Scan on tenk2 t2_1` (PG 18.7 `allpaths.c` `qual_is_pushdown_safe`).
#[test]
fn select_parallel_697_keeps_lateral_qual_on_subquery_scan() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sp697.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (two int, unique1 int);
         CREATE TABLE tenk2 (two int, unique1 int);
         ALTER TABLE tenk1 SET (parallel_workers = 4);
         ALTER TABLE tenk2 SET (parallel_workers = 0);
         SET min_parallel_table_scan_size = 0;
         SET parallel_setup_cost = 0;
         SET parallel_tuple_cost = 0;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM tenk1 t1
           LEFT JOIN LATERAL
             (SELECT t1.unique1 AS x, * FROM tenk2 t2 ORDER BY 1) t2
           ON true
         WHERE t1.two > t2.two;",
    );
    let expected_block = "->  Subquery Scan on t2\n         Filter: (t1.two > t2.two)\n         ->  Seq Scan on tenk2 t2_1";
    assert!(plan.contains(expected_block), "plan:\n{plan}");
    assert!(!plan.contains("Filter: (t1.two > two)"), "plan:\n{plan}");
    drop(s);
    db.close().unwrap();
    drop(db);
}

/// `partition_aggregate:1466,1500`: when `Partial HashAggregate` stays above `Parallel Append`
/// (because `patype == FULL` has `parallel_workers = 0` partitions), root RTE `pagg_tab_para`
/// claims the bare alias so children are numbered `pagg_tab_para_1..3`.
#[test]
fn partition_aggregate_1466_1500_names_parallel_append_children_1_to_3() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("pagg_names.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_aggregate TO true;
         SET enable_incremental_sort TO off;
         SET min_parallel_table_scan_size TO '8kB';
         SET parallel_setup_cost TO 10;
         CREATE TABLE pagg_tab_para(x int, y int) PARTITION BY RANGE(x);
         CREATE TABLE pagg_tab_para_p1 PARTITION OF pagg_tab_para FOR VALUES FROM (0) TO (12);
         CREATE TABLE pagg_tab_para_p2 PARTITION OF pagg_tab_para FOR VALUES FROM (12) TO (22);
         CREATE TABLE pagg_tab_para_p3 PARTITION OF pagg_tab_para FOR VALUES FROM (22) TO (30);
         INSERT INTO pagg_tab_para SELECT i % 30, i % 20 FROM generate_series(0, 29999) i;
         ALTER TABLE pagg_tab_para_p1 SET (parallel_workers = 0);
         ALTER TABLE pagg_tab_para_p3 SET (parallel_workers = 0);
         ANALYZE pagg_tab_para;",
    );
    let q = "EXPLAIN (COSTS OFF) SELECT x, sum(y), avg(y), sum(x+y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3;";
    let p1466 = explain_text(&mut s, q);
    assert!(p1466.contains("Seq Scan on pagg_tab_para_p1 pagg_tab_para_1"), "p1466:\n{p1466}");
    assert!(p1466.contains("Seq Scan on pagg_tab_para_p3 pagg_tab_para_3"), "p1466:\n{p1466}");
    assert!(p1466.contains("Parallel Seq Scan on pagg_tab_para_p2 pagg_tab_para_2"), "p1466:\n{p1466}");

    execute(&mut s, "ALTER TABLE pagg_tab_para_p2 SET (parallel_workers = 0); ANALYZE pagg_tab_para;");
    let p1500 = explain_text(&mut s, q);
    assert!(p1500.contains("Seq Scan on pagg_tab_para_p1 pagg_tab_para_1"), "p1500:\n{p1500}");
    assert!(p1500.contains("Seq Scan on pagg_tab_para_p2 pagg_tab_para_2"), "p1500:\n{p1500}");
    assert!(p1500.contains("Seq Scan on pagg_tab_para_p3 pagg_tab_para_3"), "p1500:\n{p1500}");
    drop(s);
    db.close().unwrap();
    drop(db);
}

/// `partition_prune:3601,3621`: surviving child after startup pruning renumbers to
/// `stable_qual_pruning_1`.
#[test]
fn partition_prune_3601_3621_renumbers_surviving_alias_after_start_prune() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE stable_qual_pruning (a timestamp) PARTITION BY RANGE (a);
         CREATE TABLE stable_qual_pruning1 PARTITION OF stable_qual_pruning FOR VALUES FROM ('2000-01-01') TO ('2000-02-01');
         CREATE TABLE stable_qual_pruning2 PARTITION OF stable_qual_pruning FOR VALUES FROM ('2000-02-01') TO ('2000-03-01');
         CREATE TABLE stable_qual_pruning3 PARTITION OF stable_qual_pruning FOR VALUES FROM ('3000-02-01') TO ('3000-03-01');",
    );
    for sql in [
        "EXPLAIN (ANALYZE, COSTS OFF, SUMMARY OFF, TIMING OFF, BUFFERS OFF) SELECT * FROM stable_qual_pruning WHERE a = ANY (ARRAY['2000-02-01', LOCALTIMESTAMP]::timestamp[]);",
        "EXPLAIN (ANALYZE, COSTS OFF, SUMMARY OFF, TIMING OFF, BUFFERS OFF) SELECT * FROM stable_qual_pruning WHERE a = ANY (ARRAY['2000-02-01', '2010-01-01']::timestamptz[]);",
    ] {
        let plan = explain_text(&mut s, sql);
        assert!(plan.contains("Subplans Removed: 2"), "plan:\n{plan}");
        assert!(plan.contains("Seq Scan on stable_qual_pruning2 stable_qual_pruning_1"), "plan:\n{plan}");
    }
}

/// `partition_prune:4373`: equal-cost nested `Parallel Append` children match PG 18.7 ordering
/// (`InitPlan 2` before `InitPlan 1`).
#[test]
fn partition_prune_4373_orders_initplan_2_before_initplan_1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("pp4373.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET parallel_setup_cost TO 0;
         SET parallel_tuple_cost TO 0;
         CREATE TABLE listp (a int) PARTITION BY LIST(a);
         CREATE TABLE listp_12 PARTITION OF listp FOR VALUES IN (1, 2) PARTITION BY LIST(a);
         CREATE TABLE listp_12_1 PARTITION OF listp_12 FOR VALUES IN (1);
         CREATE TABLE listp_12_2 PARTITION OF listp_12 FOR VALUES IN (2);
         ALTER TABLE listp_12_1 SET (parallel_workers = 0);",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (ANALYZE ON, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
         SELECT * FROM listp WHERE a = (SELECT 1)
         UNION ALL
         SELECT * FROM listp WHERE a = (SELECT 2);",
    );
    let i2 = plan.find("InitPlan 2").expect("InitPlan 2");
    let i1 = plan.find("InitPlan 1").expect("InitPlan 1");
    assert!(i2 < i1, "expected InitPlan 2 before InitPlan 1:\n{plan}");
    assert!(plan.contains("Seq Scan on listp_12_1 listp_1 (never executed)"), "plan:\n{plan}");
    assert!(plan.contains("Parallel Seq Scan on listp_12_2 listp_2 (actual rows="), "plan:\n{plan}");
    assert!(plan.contains("Seq Scan on listp_12_1 listp_4 (actual rows="), "plan:\n{plan}");
    assert!(plan.contains("Parallel Seq Scan on listp_12_2 listp_5 (never executed)"), "plan:\n{plan}");
    drop(s);
    db.close().unwrap();
    drop(db);
}

/// `partition_prune:4766,4779,4949`: generic UPDATE ... RETURNING names keep `part_abc_1` in
/// `Output:` and bare `part_abc_2` when partition 1 is pruned; `UNION ALL` of `WindowAgg` arms
/// wraps both arms in `Subquery Scan on "*SELECT* 1_1"` and `"*SELECT* 2"` with exact PG 18.7
/// post-prune aliases and `Sort Key: a`.
#[test]
fn partition_prune_4766_4779_4949_match_pg187_plans() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET plan_cache_mode = force_generic_plan;
         CREATE TABLE part_abc (a int, b text, c bool) PARTITION BY LIST (a);
         CREATE TABLE part_abc_1 (b text, a int, c bool);
         CREATE TABLE part_abc_2 (a int, c bool, b text);
         ALTER TABLE part_abc ATTACH PARTITION part_abc_1 FOR VALUES IN (1);
         ALTER TABLE part_abc ATTACH PARTITION part_abc_2 FOR VALUES IN (2);
         INSERT INTO part_abc VALUES (1, 'b', true), (2, 'c', true);
         CREATE VIEW part_abc_view AS SELECT * FROM part_abc WHERE b <> 'a' WITH CHECK OPTION;
         PREPARE update_part_abc_view AS UPDATE part_abc_view SET b = $2 WHERE a = $1 RETURNING *;",
    );
    let p4766 = explain_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) EXECUTE update_part_abc_view (2, 'a');");
    assert!(p4766.contains("Output: part_abc_1.a, part_abc_1.b, part_abc_1.c"), "p4766:\n{p4766}");
    assert!(p4766.contains("Update on public.part_abc_2\n"), "p4766:\n{p4766}");
    assert!(p4766.contains("Seq Scan on public.part_abc_2\n"), "p4766:\n{p4766}");
    assert!(p4766.contains("Filter: ((part_abc_2.b <> 'a'::text) AND (part_abc_2.a = $1))"), "p4766:\n{p4766}");

    let p4779 = explain_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) EXECUTE update_part_abc_view (3, 'a');");
    assert!(p4779.contains("Output: part_abc_1.a, part_abc_1.b, part_abc_1.c"), "p4779:\n{p4779}");
    assert!(p4779.contains("Subplans Removed: 2"), "p4779:\n{p4779}");

    execute(
        &mut s,
        "CREATE FUNCTION stable_one() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql STABLE;
         CREATE INDEX ON part_abc (a);
         ALTER TABLE part_abc ADD d int;
         CREATE TABLE part_abc_3 PARTITION OF part_abc FOR VALUES IN (3, 4) PARTITION BY RANGE (d);
         CREATE TABLE part_abc_3_1 PARTITION OF part_abc_3 FOR VALUES FROM (minvalue) TO (1);
         CREATE TABLE part_abc_3_2 PARTITION OF part_abc_3 FOR VALUES FROM (1) TO (100);
         CREATE TABLE part_abc_3_3 PARTITION OF part_abc_3 FOR VALUES FROM (100) TO (maxvalue);",
    );
    let p4949 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT min(a) OVER (PARTITION BY a ORDER BY a) FROM part_abc WHERE a >= stable_one() + 1 AND d <= stable_one()
         UNION ALL
         SELECT min(a) OVER (PARTITION BY a ORDER BY a) FROM part_abc WHERE a >= stable_one() + 1 AND d >= stable_one();",
    );
    for needle in [
        "Subquery Scan on \"*SELECT* 1_1\"",
        "Output: \"*SELECT* 1_1\".min",
        "PARTITION BY part_abc.a ORDER BY part_abc.a",
        "Index Scan using part_abc_2_a_idx on public.part_abc_2 part_abc_1",
        "Sort Key: part_abc_3.a",
        "Index Scan using part_abc_3_1_a_idx on public.part_abc_3_1 part_abc_3",
        "Index Scan using part_abc_3_2_a_idx on public.part_abc_3_2 part_abc_4",
        "Subquery Scan on \"*SELECT* 2\"",
        "Output: \"*SELECT* 2\".min",
        "PARTITION BY part_abc_5.a ORDER BY part_abc_5.a",
        "Index Scan using part_abc_2_a_idx on public.part_abc_2 part_abc_6",
        "Sort Key: a",
        "Index Scan using part_abc_3_2_a_idx on public.part_abc_3_2 part_abc_8",
        "Index Scan using part_abc_3_3_a_idx on public.part_abc_3_3 part_abc_9",
    ] {
        assert!(p4949.contains(needle), "missing {needle:?} in p4949:\n{p4949}");
    }
}
