//! Targeted integration tests for Wave 9 Lane 9F: `SEARCH BREADTH FIRST` `"*DEPTH*"` /
//! `int8inc`, materialized CTE ordering propagation, nested `Result One-Time Filter` merging,
//! and `explain.rs` paren / `Output:` formatting (`groupingsets:572`, `partition_join:1401-1510`,
//! `subselect:1623`).
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan_text(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn with_search_breadth_first_uses_int8inc_depth_field() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TEMP TABLE graph0(f int, t int, label text);
         INSERT INTO graph0 VALUES
           (1, 2, 'arc 1 -> 2'),
           (1, 3, 'arc 1 -> 3'),
           (2, 3, 'arc 2 -> 3'),
           (1, 4, 'arc 1 -> 4'),
           (4, 5, 'arc 4 -> 5');",
    );

    let g_sql = "WITH RECURSIVE search_graph(f, t, label) AS (
                   SELECT * FROM graph0 g
                   UNION ALL
                   SELECT g.* FROM graph0 g, search_graph sg WHERE g.f = sg.t
                 ) SEARCH BREADTH FIRST BY f, t SET seq
                 SELECT * FROM search_graph ORDER BY seq";
    let g_plan = plan_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {g_sql}"));
    assert!(
        g_plan.contains("ROW(int8inc((sg.seq).\"*DEPTH*\"), g_1.f, g_1.t)"),
        "unexpected graph plan:\n{g_plan}"
    );
    assert!(!g_plan.contains("split_part") && !g_plan.contains("ltrim"), "{g_plan}");
    assert_eq!(rows(&mut s, g_sql).len(), 7);

    let t_sql = "WITH RECURSIVE test AS (
                   SELECT 1 AS x
                   UNION ALL
                   SELECT x + 1 FROM test
                 ) SEARCH BREADTH FIRST BY x SET y
                 SELECT * FROM test LIMIT 5";
    let t_plan = plan_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {t_sql}"));
    assert!(
        t_plan.contains("ROW(int8inc((test_1.y).\"*DEPTH*\"), (test_1.x + 1))"),
        "unexpected test plan:\n{t_plan}"
    );
    assert_eq!(rows(&mut s, t_sql).len(), 5);
}

#[test]
fn with_ordered_materialized_cte_propagates_ordering_to_merge_semi_join() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (unique1 int4, c1 text, c2 text, c3 text, c4 text);
         INSERT INTO tenk1
           SELECT i, repeat('a', 40), repeat('b', 40), repeat('c', 40), repeat('d', 40)
           FROM generate_series(0, 9999) i;
         CREATE UNIQUE INDEX tenk1_unique1 ON tenk1 (unique1);",
    );
    execute(&mut s, "VACUUM ANALYZE tenk1;");

    let ordered_plan = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         WITH x AS MATERIALIZED (SELECT unique1 FROM tenk1 b ORDER BY unique1)
         SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)",
    );
    assert!(
        ordered_plan.contains("Merge Semi Join"),
        "expected Merge Semi Join for ordered CTE:\n{ordered_plan}"
    );

    let plain_plan = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         WITH x AS MATERIALIZED (SELECT unique1 FROM tenk1 b)
         SELECT count(*) FROM tenk1 a WHERE unique1 IN (SELECT * FROM x)",
    );
    assert!(
        plain_plan.contains("Hash Semi Join"),
        "expected Hash Semi Join for unordered CTE:\n{plain_plan}"
    );
}

#[test]
fn partition_prune_merges_nested_one_time_filters() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE p (a int, b int, c int) PARTITION BY LIST (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE q1 (a int, b int, c int) PARTITION BY LIST (a);
         CREATE TABLE q11 PARTITION OF q1 FOR VALUES IN (1) PARTITION BY LIST (b);
         CREATE TABLE q111 PARTITION OF q11 FOR VALUES IN (1);
         SET plan_cache_mode = force_generic_plan;
         PREPARE q (int, int) AS
           SELECT * FROM (
             SELECT * FROM p
             UNION ALL
             SELECT * FROM q1
             UNION ALL
             SELECT 1, 1, 1
           ) s(a, b, c)
           WHERE s.a = $1 AND s.b = $2 AND s.c = (SELECT 1);",
    );
    let plan = plan_text(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q (1, 1)");
    assert!(
        plan.contains("One-Time Filter: ((1 = $1) AND (1 = $2) AND (1 = (InitPlan 1).col1))"),
        "expected single merged One-Time Filter:\n{plan}"
    );
    assert_eq!(plan.matches("->  Result").count(), 2, "unexpected nested Result:\n{plan}");
}

#[test]
fn explain_formats_groupingsets_merge_join_and_subselect_parens() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE i8t (q1 int8, q2 int8);
         CREATE TABLE i4t (f1 int4);
         CREATE TABLE prt_a (a int4, b int4, c text);
         CREATE TABLE prt_b (a int4, b int4, c text);
         SET enable_hashagg TO off;",
    );

    let gs = plan_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT * FROM (
           SELECT 1 AS x, q1, sum(q2) FROM i8t i1 GROUP BY GROUPING SETS (1, 2)
         ) ss
         WHERE x = 1 AND q1 = 123",
    );
    assert!(gs.contains("Output: (1), i1.q1, sum(i1.q2)"), "gs:\n{gs}");
    assert!(gs.contains("Output: (1), i1.q1, i1.q2"), "gs:\n{gs}");
    assert!(gs.contains("Output: 1, i1.q1, i1.q2"), "gs:\n{gs}");

    execute(&mut s, "SET enable_hashjoin TO off; SET enable_nestloop TO off;");
    let mj = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT t1.a FROM prt_a t1 JOIN prt_b t2 ON t2.b = (t1.a + t1.b) / 2",
    );
    assert!(mj.contains("Sort Key: (((t1.a + t1.b) / 2))"), "mj:\n{mj}");
    assert!(
        mj.contains("Merge Cond: ((((t1.a + t1.b) / 2)) = t2.b)")
            || mj.contains("Merge Cond: (t2.b = (((t1.a + t1.b) / 2)))"),
        "mj:\n{mj}"
    );

    execute(&mut s, "RESET enable_hashjoin; RESET enable_nestloop;");
    let ss = plan_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT * FROM i4t i4,
           LATERAL (
             SELECT i4.f1 > 1 AS b, 1 AS id FROM (SELECT random() ORDER BY 1) AS t1
             UNION ALL
             SELECT true AS b, 2 AS id
           ) AS t2
         WHERE b AND f1 >= 0",
    );
    assert!(ss.contains("Output: i4.f1, ((i4.f1 > 1)), (1)"), "ss:\n{ss}");
}
