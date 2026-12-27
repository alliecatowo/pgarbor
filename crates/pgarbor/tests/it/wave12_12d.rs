//! Wave 12D integration tests: `explain_names.rs` PG 18.7 `select_rtable_names_for_explain`
//! and `stand_ins` alias numbering across `equivclass`, `groupingsets`, `partition_prune`,
//! `inherit`, and `partition_aggregate`.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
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

/// `equivclass:307, 369`: query-level (`rtable`) order keeps bare `ec1` on the base table
/// while union children receive `ec1_1..ec1_3` and `ec1_4..ec1_6`.
#[test]
fn equivclass_307_and_369_base_table_keeps_bare_alias() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE ec1 (f1 int4 PRIMARY KEY, f2 int4, ff int8);
         CREATE INDEX ec1_expr1 ON ec1 ((ff + 1));
         CREATE INDEX ec1_expr2 ON ec1 ((ff + 2 + 1));
         CREATE INDEX ec1_expr3 ON ec1 ((ff + 3 + 1));
         CREATE INDEX ec1_expr4 ON ec1 ((ff + 4));
         SET enable_hashjoin = off;
         SET enable_nestloop = off;
         SET enable_mergejoin = on;",
    );
    let q307 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM ec1,
           (SELECT ff + 1 AS x FROM
              (SELECT ff + 2 AS ff FROM ec1 UNION ALL SELECT ff + 3 AS ff FROM ec1) ss0
            UNION ALL SELECT ff + 4 AS x FROM ec1) AS ss1,
           (SELECT ff + 1 AS x FROM
              (SELECT ff + 2 AS ff FROM ec1 UNION ALL SELECT ff + 3 AS ff FROM ec1) ss0
            UNION ALL SELECT ff + 4 AS x FROM ec1) AS ss2
         WHERE ss1.x = ec1.f1 AND ss1.x = ss2.x AND ec1.ff = 42::int8;",
    );
    assert!(q307.contains("on ec1\n") || q307.ends_with("on ec1"), "q307:\n{q307}");
    assert!(q307.contains("ec1_expr2 on ec1 ec1_1"), "q307:\n{q307}");
    assert!(q307.contains("ec1_expr3 on ec1 ec1_2"), "q307:\n{q307}");
    assert!(q307.contains("ec1_expr4 on ec1 ec1_3"), "q307:\n{q307}");
    assert!(q307.contains("ec1_expr2 on ec1 ec1_4"), "q307:\n{q307}");
    assert!(q307.contains("ec1_expr3 on ec1 ec1_5"), "q307:\n{q307}");
    assert!(q307.contains("ec1_expr4 on ec1 ec1_6"), "q307:\n{q307}");

    execute(&mut s, "DROP INDEX ec1_expr3;");
    let q369 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM ec1,
           (SELECT ff + 1 AS x FROM
              (SELECT ff + 2 AS ff FROM ec1 UNION ALL SELECT ff + 3 AS ff FROM ec1) ss0
            UNION ALL SELECT ff + 4 AS x FROM ec1) AS ss1
         WHERE ss1.x = ec1.f1 AND ec1.ff = 42::int8;",
    );
    assert!(q369.contains("ec1_expr2 on ec1 ec1_1"), "q369:\n{q369}");
    assert!(q369.contains("Seq Scan on ec1 ec1_2"), "q369:\n{q369}");
    assert!(q369.contains("ec1_expr4 on ec1 ec1_3"), "q369:\n{q369}");
    assert!(q369.contains("on ec1\n") || q369.ends_with("on ec1"), "q369:\n{q369}");
}

/// `groupingsets:2405, 2455`: correlated subplans referenced only inside `GROUPING(...)`
/// are never executed and must not consume `t2` / `t2_1` ahead of `SubPlan 3`.
#[test]
fn groupingsets_2405_and_2455_subplan_3_keeps_bare_t2() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TEMP TABLE gstest5 (id integer PRIMARY KEY, v integer);
         INSERT INTO gstest5 SELECT i, i FROM generate_series(1, 5) i;",
    );
    for sql in [
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT grouping((SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)),
                (SELECT t1.v FROM gstest5 t2 WHERE id = t1.id) AS s
         FROM gstest5 t1
         GROUP BY grouping sets(v, s)
         ORDER BY CASE WHEN grouping((SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)) = 0
                       THEN (SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)
                       ELSE NULL END NULLS FIRST;",
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT grouping((SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)),
                (SELECT t1.v FROM gstest5 t2 WHERE id = t1.id) AS s,
                CASE WHEN grouping((SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)) = 0
                     THEN (SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)
                     ELSE NULL END AS o
         FROM gstest5 t1
         GROUP BY grouping sets(v, s)
         ORDER BY o NULLS FIRST;",
    ] {
        let plan = explain_text(&mut s, sql);
        assert!(plan.contains("on pg_temp.gstest5 t2\n"), "plan:\n{plan}");
        assert!(plan.contains("t2.id = t1.id"), "plan:\n{plan}");
        assert!(!plan.contains("t2_2"), "plan:\n{plan}");
    }
}

/// `partition_prune:2939, 2986, 3045`: flattened `UNION ALL` outer subquery RTE claims bare `ab`
/// and flattened direct children precede nested relation `Append` branches.
#[test]
fn partition_prune_union_all_alias_numbering() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE ab (a int NOT NULL, b int NOT NULL) PARTITION BY LIST (a);
         CREATE TABLE ab_a1 PARTITION OF ab FOR VALUES IN (1) PARTITION BY LIST (b);
         CREATE TABLE ab_a1_b1 PARTITION OF ab_a1 FOR VALUES IN (1);
         CREATE TABLE ab_a1_b2 PARTITION OF ab_a1 FOR VALUES IN (2);
         CREATE TABLE ab_a1_b3 PARTITION OF ab_a1 FOR VALUES IN (3);
         CREATE TABLE ab_a2 PARTITION OF ab FOR VALUES IN (2) PARTITION BY LIST (b);
         CREATE TABLE ab_a2_b1 PARTITION OF ab_a2 FOR VALUES IN (1);
         CREATE TABLE ab_a2_b2 PARTITION OF ab_a2 FOR VALUES IN (2);
         CREATE TABLE ab_a2_b3 PARTITION OF ab_a2 FOR VALUES IN (3);
         CREATE TABLE ab_a3 PARTITION OF ab FOR VALUES IN (3) PARTITION BY LIST (b);
         CREATE TABLE ab_a3_b1 PARTITION OF ab_a3 FOR VALUES IN (1);
         CREATE TABLE ab_a3_b2 PARTITION OF ab_a3 FOR VALUES IN (2);
         CREATE TABLE ab_a3_b3 PARTITION OF ab_a3 FOR VALUES IN (3);
         CREATE INDEX ON ab (a);
         CREATE TABLE xy_1 (x int, y int);
         INSERT INTO xy_1 VALUES (100, -10);",
    );
    let p2939 = explain_text(
        &mut s,
        "EXPLAIN (ANALYZE, COSTS OFF, SUMMARY OFF, TIMING OFF, BUFFERS OFF)
         SELECT * FROM (SELECT * FROM ab WHERE a = 1 UNION ALL SELECT * FROM ab) ab WHERE b = (SELECT 1);",
    );
    assert!(p2939.contains("Bitmap Heap Scan on ab_a1_b1 ab_11"), "p2939:\n{p2939}");
    assert!(p2939.contains("Bitmap Heap Scan on ab_a1_b2 ab_12"), "p2939:\n{p2939}");
    assert!(p2939.contains("Bitmap Heap Scan on ab_a1_b3 ab_13"), "p2939:\n{p2939}");
    assert!(p2939.contains("Seq Scan on ab_a1_b1 ab_1"), "p2939:\n{p2939}");
    assert!(p2939.contains("Seq Scan on ab_a3_b3 ab_9"), "p2939:\n{p2939}");

    let p2986 = explain_text(
        &mut s,
        "EXPLAIN (ANALYZE, COSTS OFF, SUMMARY OFF, TIMING OFF, BUFFERS OFF)
         SELECT * FROM (SELECT * FROM ab WHERE a = 1 UNION ALL (VALUES (10, 5)) UNION ALL SELECT * FROM ab) ab WHERE b = (SELECT 1);",
    );
    assert!(p2986.contains("Bitmap Heap Scan on ab_a1_b1 ab_11"), "p2986:\n{p2986}");
    assert!(p2986.contains("Bitmap Heap Scan on ab_a1_b3 ab_13"), "p2986:\n{p2986}");
    assert!(p2986.contains("Seq Scan on ab_a1_b1 ab_1"), "p2986:\n{p2986}");
    assert!(p2986.contains("Seq Scan on ab_a3_b3 ab_9"), "p2986:\n{p2986}");

    execute(
        &mut s,
        "SET enable_bitmapscan = 0;
         SET enable_indexscan = 0;
         PREPARE ab_q6 AS
         SELECT * FROM (
           SELECT tableoid::regclass, a, b FROM ab
           UNION ALL
           SELECT tableoid::regclass, x, y FROM xy_1
           UNION ALL
           SELECT tableoid::regclass, a, b FROM ab
         ) ab WHERE a = $1 AND b = (SELECT -10);",
    );
    let p3045 = explain_text(
        &mut s,
        "EXPLAIN (ANALYZE, COSTS OFF, SUMMARY OFF, TIMING OFF, BUFFERS OFF) EXECUTE ab_q6(1);",
    );
    assert!(p3045.contains("Seq Scan on ab_a1_b1 ab_1"), "p3045:\n{p3045}");
    assert!(p3045.contains("Seq Scan on ab_a1_b3 ab_3"), "p3045:\n{p3045}");
    assert!(p3045.contains("Seq Scan on xy_1"), "p3045:\n{p3045}");
    assert!(p3045.contains("Seq Scan on ab_a1_b1 ab_4"), "p3045:\n{p3045}");
    assert!(p3045.contains("Seq Scan on ab_a1_b3 ab_6"), "p3045:\n{p3045}");
}

/// `inherit:2088`: partitioned `UPDATE` assignment `SubPlan 1` resolves parent `i` to first child `i_1`,
/// while non-partitioned inheritance (`Result -> Append`) keeps parent `i`.
#[test]
fn inherit_2088_partitioned_update_subplan_uses_first_child_alias() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int4_tbl (f1 int4);
         CREATE TABLE inhpar (f1 int PRIMARY KEY, f2 name) PARTITION BY RANGE (f1);
         CREATE TABLE inhcld1 (f2 name, f1 int PRIMARY KEY);
         CREATE TABLE inhcld2 (f1 int PRIMARY KEY, f2 name);
         ALTER TABLE inhpar ATTACH PARTITION inhcld1 FOR VALUES FROM (1) TO (5);
         ALTER TABLE inhpar ATTACH PARTITION inhcld2 FOR VALUES FROM (5) TO (100);
         INSERT INTO inhpar SELECT x, x::text FROM generate_series(1, 10) x;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         UPDATE inhpar i SET (f1, f2) = (SELECT i.f1, i.f2 || '-' FROM int4_tbl LIMIT 1);",
    );
    assert!(plan.contains("Output: (i_1.f1), (((i_1.f2)::text || '-'::text))"), "plan:\n{plan}");
    assert!(plan.contains("Output: i_1.f1, ((i_1.f2)::text || '-'::text)"), "plan:\n{plan}");
    assert!(!plan.contains("Output: (i.f1)"), "plan:\n{plan}");
}

/// `with:936`: main query `CTE Scan on test` keeps bare alias while `WorkTable Scan` gets `test_1`.
#[test]
fn recursive_cte_keeps_bare_alias_on_outer_cte_scan() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH RECURSIVE test AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM test)
         SEARCH BREADTH FIRST BY x SET y
         SELECT * FROM test LIMIT 5;",
    );
    assert!(plan.contains("->  CTE Scan on test\n"), "plan:\n{plan}");
    assert!(plan.contains("->  WorkTable Scan on test test_1\n"), "plan:\n{plan}");
}

/// `union:370, 458`: `SetOp` children are named in plan-traversal order so the first scanned
/// child keeps bare `tenk1` and the second gets `tenk1_1`.
#[test]
fn union_setop_intersect_names_children_in_plan_order() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (unique1 int PRIMARY KEY, fivethous int);
         INSERT INTO tenk1 SELECT i, i % 50 FROM generate_series(1, 200) i;
         ANALYZE tenk1;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT count(*) FROM (SELECT unique1 FROM tenk1 INTERSECT SELECT fivethous FROM tenk1) ss;",
    );
    let first = plan.find("on tenk1").expect("first tenk1 scan");
    let second = plan[first + 8..].find("on tenk1").map(|i| first + 8 + i).expect("second tenk1 scan");
    assert!(plan[first..second].contains("on tenk1\n") || plan[first..second].ends_with("on tenk1"), "plan:\n{plan}");
    assert!(plan[second..].contains("on tenk1 tenk1_1"), "plan:\n{plan}");
}

/// `privileges:590`: `security_barrier` view scans are named in plan-traversal order so the first
/// scanned `atest12` (under `Subquery Scan on y`) keeps bare `atest12` and the second gets `atest12_1`.
#[test]
fn privileges_security_barrier_names_children_in_plan_order() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE atest12 (a int, b int);
         INSERT INTO atest12 SELECT i, i FROM generate_series(1, 20) i;
         ANALYZE atest12;
         CREATE VIEW atest12sbv WITH (security_barrier = true) AS SELECT * FROM atest12 WHERE b < 5;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM atest12sbv x, atest12sbv y WHERE x.a = y.b AND abs(y.a) < 5;",
    );
    let first = plan.find("Seq Scan on atest12").expect("first atest12 scan");
    let rest = &plan[first + "Seq Scan on atest12".len()..];
    assert!(rest.starts_with('\n'), "expected bare atest12 first, plan:\n{plan}");
    assert!(rest.contains("Seq Scan on atest12 atest12_1"), "plan:\n{plan}");
}

/// `returning:1023`: CTE bodies are named in FIFO order ahead of main-query `SubPlan`s so `CTE x`
/// claims bare `returning_e2`, `SubPlan 2` gets `returning_e2_1`, and `SubPlan 3` gets `returning_e2_2`.
#[test]
fn returning_1023_cte_named_before_subplans_in_fifo_order() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE returning_e1 (k int, c int);
         CREATE TABLE returning_e2 (k int, c int);",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH x AS (UPDATE returning_e2 SET c = c + 1 RETURNING WITH (OLD AS o, NEW AS n) o.k)
         UPDATE returning_e1 SET c = c + 1
           RETURNING WITH (OLD AS p, NEW AS q) p.c,
             (SELECT count(*) FROM returning_e2 WHERE returning_e2.c = p.c) AS m,
             (SELECT count(*) FROM returning_e2 WHERE returning_e2.c = q.c) AS m2;",
    );
    let cte = plan.find("CTE x\n").expect("CTE x");
    let sp2 = plan.find("SubPlan 2\n").expect("SubPlan 2");
    let sp3 = plan.find("SubPlan 3\n").expect("SubPlan 3");
    assert!(plan[cte..sp2].contains("Update on public.returning_e2\n"), "plan:\n{plan}");
    assert!(plan[sp2..sp3].contains("Seq Scan on public.returning_e2 returning_e2_1\n"), "plan:\n{plan}");
    assert!(plan[sp3..].contains("Seq Scan on public.returning_e2 returning_e2_2\n"), "plan:\n{plan}");
}
