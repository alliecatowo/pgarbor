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
            other => panic!("expected text line in EXPLAIN output, got {other:?}"),
        })
        .collect()
}

/// `updatable_views:3537, 3549` (bug #17972): outer `security_barrier` view `InitPlan 1`
/// hoists onto `Update on t1` while remaining referenced by `One-Time Filter` inside `v1`.
#[test]
fn updatable_views_3537_hoists_outer_barrier_initplan_to_update() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t1 (a int);
         CREATE VIEW v1 WITH (security_barrier = true) AS SELECT * FROM t1;
         CREATE RULE v1_upd_rule AS ON UPDATE TO v1 DO INSTEAD
           UPDATE t1 SET a = NEW.a WHERE a = OLD.a;
         CREATE VIEW v2 WITH (security_barrier = true) AS
           SELECT * FROM v1 WHERE EXISTS (SELECT 1);",
    );
    let plan = explain_lines(&mut s, "EXPLAIN (COSTS OFF) UPDATE v2 SET a = 1;");
    assert_eq!(
        plan,
        vec![
            "Update on t1",
            "  InitPlan 1",
            "    ->  Result",
            "  ->  Merge Join",
            "        Merge Cond: (t1.a = v1.a)",
            "        ->  Sort",
            "              Sort Key: t1.a",
            "              ->  Seq Scan on t1",
            "        ->  Sort",
            "              Sort Key: v1.a",
            "              ->  Subquery Scan on v1",
            "                    ->  Result",
            "                          One-Time Filter: (InitPlan 1).col1",
            "                          ->  Seq Scan on t1 t1_1",
        ],
        "unexpected plan:\n{}",
        plan.join("\n")
    );
}

/// `OFFSET 0` subquery `InitPlan` inside `UPDATE ... FROM` must stay inside its `Subquery Scan`.
#[test]
fn offset_zero_subquery_keeps_initplan_inside_subquery_scan() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t1 (a int);
         CREATE TABLE t2 (a int);",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         UPDATE t1 SET a = 1
         FROM (SELECT a FROM t2 WHERE EXISTS (SELECT 1) OFFSET 0) s
         WHERE t1.a = s.a;",
    );
    let joined = plan.join("\n");
    let p_sq = joined.find("Subquery Scan on s").expect("Subquery Scan on s");
    let p_init = joined.find("InitPlan 1").expect("InitPlan 1");
    assert!(p_sq < p_init, "expected InitPlan 1 inside Subquery Scan on s:\n{joined}");
}

/// `partition_aggregate:993, 1039, 1072, 1223, 1280, 1386, 1423`: intermediate partitioned parent
/// RTEs are counted for sub-partition `Append`s and root RTE is skipped under pushed partial agg.
#[test]
fn partition_aggregate_multilevel_and_para_aliases() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_aggregate TO true;
         SET max_parallel_workers_per_gather TO 2;
         SET parallel_setup_cost = 0;
         CREATE TABLE pagg_tab_ml (a int, b int, c text) PARTITION BY RANGE(a);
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
         ANALYZE pagg_tab_ml;",
    );
    let ml_a = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), array_agg(distinct c), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3;",
    )
    .join("\n");
    assert!(ml_a.contains("Seq Scan on pagg_tab_ml_p1 pagg_tab_ml\n") || ml_a.ends_with("Seq Scan on pagg_tab_ml_p1 pagg_tab_ml"), "{ml_a}");
    assert!(ml_a.contains("Seq Scan on pagg_tab_ml_p2_s1 pagg_tab_ml_2"), "{ml_a}");
    assert!(ml_a.contains("Seq Scan on pagg_tab_ml_p2_s2 pagg_tab_ml_3"), "{ml_a}");
    assert!(ml_a.contains("Seq Scan on pagg_tab_ml_p3_s1 pagg_tab_ml_5"), "{ml_a}");
    assert!(ml_a.contains("Seq Scan on pagg_tab_ml_p3_s2 pagg_tab_ml_6"), "{ml_a}");

    execute(&mut s, "RESET parallel_setup_cost;");
    let ml_1072 = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3;",
    )
    .join("\n");
    assert!(ml_1072.contains("Seq Scan on pagg_tab_ml_p1 pagg_tab_ml\n") || ml_1072.ends_with("Seq Scan on pagg_tab_ml_p1 pagg_tab_ml"), "{ml_1072}");
    assert!(ml_1072.contains("Seq Scan on pagg_tab_ml_p2_s1 pagg_tab_ml_2"), "{ml_1072}");
    assert!(ml_1072.contains("Seq Scan on pagg_tab_ml_p2_s2 pagg_tab_ml_3"), "{ml_1072}");
    assert!(ml_1072.contains("Seq Scan on pagg_tab_ml_p3_s1 pagg_tab_ml_5"), "{ml_1072}");
    assert!(ml_1072.contains("Seq Scan on pagg_tab_ml_p3_s2 pagg_tab_ml_6"), "{ml_1072}");

    execute(&mut s, "SET parallel_setup_cost TO 0;");
    let ml_par_a = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3;",
    )
    .join("\n");
    assert!(ml_par_a.contains("Parallel Seq Scan on pagg_tab_ml_p1 pagg_tab_ml\n") || ml_par_a.ends_with("Parallel Seq Scan on pagg_tab_ml_p1 pagg_tab_ml"), "{ml_par_a}");
    assert!(ml_par_a.contains("Parallel Seq Scan on pagg_tab_ml_p2_s1 pagg_tab_ml_2"), "{ml_par_a}");
    assert!(ml_par_a.contains("Parallel Seq Scan on pagg_tab_ml_p2_s2 pagg_tab_ml_3"), "{ml_par_a}");
    assert!(ml_par_a.contains("Parallel Seq Scan on pagg_tab_ml_p3_s1 pagg_tab_ml_5"), "{ml_par_a}");
    assert!(ml_par_a.contains("Parallel Seq Scan on pagg_tab_ml_p3_s2 pagg_tab_ml_6"), "{ml_par_a}");

    let ml_b = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT b, sum(a), count(*) FROM pagg_tab_ml GROUP BY b HAVING avg(a) < 15 ORDER BY 1, 2, 3;",
    )
    .join("\n");
    assert!(ml_b.contains("Parallel Seq Scan on pagg_tab_ml_p1 pagg_tab_ml\n") || ml_b.ends_with("Parallel Seq Scan on pagg_tab_ml_p1 pagg_tab_ml"), "{ml_b}");
    assert!(ml_b.contains("Parallel Seq Scan on pagg_tab_ml_p2_s1 pagg_tab_ml_1"), "{ml_b}");
    assert!(ml_b.contains("Parallel Seq Scan on pagg_tab_ml_p2_s2 pagg_tab_ml_2"), "{ml_b}");
    assert!(ml_b.contains("Parallel Seq Scan on pagg_tab_ml_p3_s1 pagg_tab_ml_3"), "{ml_b}");
    assert!(ml_b.contains("Parallel Seq Scan on pagg_tab_ml_p3_s2 pagg_tab_ml_4"), "{ml_b}");

    execute(
        &mut s,
        "SET parallel_setup_cost TO 10;
         CREATE TABLE pagg_tab_para(x int, y int) PARTITION BY RANGE(x);
         CREATE TABLE pagg_tab_para_p1 PARTITION OF pagg_tab_para FOR VALUES FROM (0) TO (12);
         CREATE TABLE pagg_tab_para_p2 PARTITION OF pagg_tab_para FOR VALUES FROM (12) TO (22);
         CREATE TABLE pagg_tab_para_p3 PARTITION OF pagg_tab_para FOR VALUES FROM (22) TO (30);
         INSERT INTO pagg_tab_para SELECT i % 30, i % 20 FROM generate_series(0, 29999) i;
         ANALYZE pagg_tab_para;",
    );
    let para = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT x, sum(y), avg(y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3;",
    )
    .join("\n");
    assert!(para.contains("Parallel Seq Scan on pagg_tab_para_p1 pagg_tab_para\n") || para.ends_with("Parallel Seq Scan on pagg_tab_para_p1 pagg_tab_para"), "{para}");
    assert!(para.contains("Parallel Seq Scan on pagg_tab_para_p2 pagg_tab_para_1"), "{para}");
    assert!(para.contains("Parallel Seq Scan on pagg_tab_para_p3 pagg_tab_para_2"), "{para}");
}

/// `subselect:1410, 2868`: correlated and worktable-reading CTEs attach to their owning `BindCtes` node.
#[test]
fn subselect_1410_and_2868_attach_ctes_to_owning_nodes() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE onek (four int, ten int);
         INSERT INTO onek SELECT i % 4, i % 10 FROM generate_series(0, 99) i;",
    );
    let q1410 = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         select sum(o.four), sum(ss.a) from
           onek o cross join lateral (
             with recursive x(a) as
               (select o.four as a
                union
                select a + 1 from x
                where a < 10)
             select * from x
           ) ss
         where o.ten = 1;",
    )
    .join("\n");
    let p_scan = q1410.find("->  CTE Scan on x").expect("CTE Scan on x");
    let p_cte = q1410.find("CTE x").expect("CTE x");
    assert!(p_scan < p_cte, "expected CTE x under CTE Scan on x:\n{q1410}");

    let q2868 = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         with recursive x(a) as
           ((values ('a'), ('b'))
            union all
            (with z as not materialized (select * from x)
             select z.a || z1.a as a from z cross join z as z1
             where length(z.a || z1.a) < 5))
         select * from x;",
    )
    .join("\n");
    let p_nl = q2868.find("->  Nested Loop").expect("Nested Loop");
    let p_z = q2868.find("CTE z").expect("CTE z");
    let p_scan_z = q2868.find("->  CTE Scan on z").expect("CTE Scan on z");
    assert!(p_nl < p_z && p_z < p_scan_z, "expected CTE z under Nested Loop:\n{q2868}");
    assert_eq!(q2868.matches("CTE z").count(), 1, "{q2868}");
}

/// `inherit:2088`: `UPDATE` assignment `SubPlan` attaches to the first `Append` child scan, not `Append`.
#[test]
fn inherit_2088_attaches_update_subplan_to_first_append_child() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int4_tbl (f1 int);
         INSERT INTO int4_tbl VALUES (1);
         CREATE TABLE inhpar (f1 int primary key, f2 name) PARTITION BY RANGE (f1);
         CREATE TABLE inhcld1 (f2 name, f1 int primary key);
         CREATE TABLE inhcld2 (f1 int primary key, f2 name);
         ALTER TABLE inhpar ATTACH PARTITION inhcld1 FOR VALUES FROM (1) TO (5);
         ALTER TABLE inhpar ATTACH PARTITION inhcld2 FOR VALUES FROM (5) TO (100);
         INSERT INTO inhpar SELECT x, x::text FROM generate_series(1, 10) x;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         UPDATE inhpar i SET (f1, f2) = (SELECT i.f1, i.f2 || '-' FROM int4_tbl LIMIT 1);",
    )
    .join("\n");
    let p_c1 = plan.find("Seq Scan on public.inhcld1 i_1").expect("inhcld1");
    let p_sp = plan.find("SubPlan 1").expect("SubPlan 1");
    let p_c2 = plan.find("Seq Scan on public.inhcld2 i_2").expect("inhcld2");
    assert!(p_c1 < p_sp && p_sp < p_c2, "expected SubPlan 1 under inhcld1:\n{plan}");
}

/// `select_parallel:627`: parallel `Sort` emits real per-worker `Sort Method` lines under `EXPLAIN ANALYZE`.
#[test]
fn select_parallel_627_reports_per_worker_sort_stats() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (ten int);
         ALTER TABLE tenk1 SET (parallel_workers = 4);
         INSERT INTO tenk1 SELECT i % 10 FROM generate_series(1, 10000) i;
         ANALYZE tenk1;
         SET max_parallel_workers = 8;
         SET max_parallel_workers_per_gather = 4;
         SET parallel_setup_cost = 0;
         SET parallel_tuple_cost = 0;
         SET min_parallel_table_scan_size = 0;
         SET enable_indexscan = off;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;
         SET enable_material = off;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF, COSTS OFF, BUFFERS OFF)
         SELECT * FROM
           (SELECT ten FROM tenk1 WHERE ten < 100 ORDER BY ten) ss
           RIGHT JOIN (VALUES (1), (2), (3)) v(x) ON true;",
    )
    .join("\n");
    assert!(plan.contains("Workers Launched: 4"), "{plan}");
    assert!(plan.contains("Sort Method: quicksort  Memory: "), "{plan}");
    for w in 0..4 {
        let needle = format!("Worker {w}:  Sort Method: quicksort  Memory: ");
        assert!(plan.contains(&needle), "missing {needle:?} in:\n{plan}");
    }
}
