//! Integration tests for Wave 11 Lane 11d:
//! - `groupingsets:599, 632, 2363, 2396, 2446`: preserve `GroupingExpr::exprs` carrying
//!   `SubPlan`s across planning, `setrefs`, `pull_up`, deparsing, and `EXPLAIN`, emit resjunk
//!   `SubPlan` group keys and arg columns, and pick `GroupAggregate` for a single scalar
//!   uncorrelated `SubLink` key with no aggregates.
//! - `subselect:1040, 1061`: store inlined `ANY`/`ALL` test expressions on
//!   `PlannerState::subplan_tests` and render them via `ColumnNamer::subplan_test`.
//! - `partition_aggregate:490`: preserve whole-row `ConvertRowtypeExpr` cast
//!   `((t1.*)::pagg_tab1)` for partitioned tables with live child partitions while keeping
//!   pruned dummy scans as `t1.*`.
//! - `with:3241, 3290, 3334, 3622`: preserve non-table `MERGE` source outputs (`o.*`,
//!   `merge_source_cte.*`), `ROW_MARK_COPY` `wcte.*` on `DELETE ... USING`, and inheritance
//!   child column ordering.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn plan_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn subselect_inlined_any_test_matches_pg18() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(&mut s, "INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789)");
    execute(&mut s, "CREATE TABLE inner_text (c1 text)");
    execute(&mut s, "INSERT INTO inner_text VALUES ('123'), ('999')");
    execute(
        &mut s,
        "CREATE FUNCTION bogus_int8_text_eq(int8, text) RETURNS boolean \
         LANGUAGE sql AS 'select $1::text = $2 and $1::text = $2'",
    );
    execute(
        &mut s,
        "CREATE OPERATOR = (procedure = bogus_int8_text_eq, leftarg = int8, rightarg = text, merges, hashes)",
    );

    let p1040 = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)",
    );
    assert_eq!(
        p1040,
        "Seq Scan on int8_tbl\n  Filter: (ANY (((q1)::text = (hashed SubPlan 1).col1) AND ((q1)::text = (hashed SubPlan 1).col1)))\n  SubPlan 1\n    ->  Seq Scan on inner_text"
    );
    assert_eq!(rows(&mut s, "SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)").len(), 2);

    execute(
        &mut s,
        "CREATE OR REPLACE FUNCTION bogus_int8_text_eq(int8, text) RETURNS boolean \
         LANGUAGE sql AS 'select $2 = $1::text'",
    );
    let p1061 = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)",
    );
    assert_eq!(
        p1061,
        "Seq Scan on int8_tbl\n  Filter: (ANY ((SubPlan 1).col1 = (q1)::text))\n  SubPlan 1\n    ->  Materialize\n          ->  Seq Scan on inner_text"
    );
    assert_eq!(rows(&mut s, "SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)").len(), 2);
}

#[test]
fn groupingsets_subplan_args_and_groupagg() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(&mut s, "INSERT INTO int8_tbl VALUES (123, 456), (456, 789)");
    execute(&mut s, "SET enable_hashagg = false");

    let q599 = "SELECT grouping(ss.x) FROM int8_tbl i1 \
                CROSS JOIN LATERAL (SELECT (SELECT i1.q1) AS x) ss GROUP BY ss.x";
    let p599 = plan_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q599}"));
    assert_eq!(
        p599,
        "GroupAggregate\n\
         \x20 Output: GROUPING((SubPlan 1)), ((SubPlan 2))\n\
         \x20 Group Key: ((SubPlan 2))\n\
         \x20 ->  Sort\n\
         \x20       Output: ((SubPlan 2)), i1.q1\n\
         \x20       Sort Key: ((SubPlan 2))\n\
         \x20       ->  Seq Scan on public.int8_tbl i1\n\
         \x20             Output: (SubPlan 2), i1.q1\n\
         \x20             SubPlan 2\n\
         \x20               ->  Result\n\
         \x20                     Output: i1.q1"
    );
    assert_eq!(rows(&mut s, q599), vec![vec![Datum::Int4(0)], vec![Datum::Int4(0)]]);

    let q632 = "SELECT (SELECT grouping(ss.x)) FROM int8_tbl i1 \
                CROSS JOIN LATERAL (SELECT (SELECT i1.q1) AS x) ss GROUP BY ss.x";
    let p632 = plan_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q632}"));
    assert!(p632.contains("Output: (SubPlan 2), ((SubPlan 3))"), "p632:\n{p632}");
    assert!(p632.contains("Group Key: ((SubPlan 3))"), "p632:\n{p632}");
    assert!(p632.contains("SubPlan 2"), "p632:\n{p632}");
    assert_eq!(rows(&mut s, q632), vec![vec![Datum::Int4(0)], vec![Datum::Int4(0)]]);

    execute(&mut s, "SET enable_hashagg = true");
    let q2363 = "SELECT (SELECT grouping(v1)) FROM (VALUES ((SELECT 1))) v(v1) GROUP BY v1";
    let p2363 = plan_text(&mut s, &format!("EXPLAIN (COSTS OFF) {q2363}"));
    assert!(p2363.starts_with("GroupAggregate\n"), "p2363:\n{p2363}");
    assert!(!p2363.contains("Group Key:"), "p2363:\n{p2363}");
    assert_eq!(rows(&mut s, q2363), vec![vec![Datum::Int4(0)]]);

    execute(&mut s, "CREATE TEMP TABLE gstest5 (id integer primary key, v integer)");
    execute(&mut s, "INSERT INTO gstest5 SELECT i, i FROM generate_series(1, 5) i");
    let q2396 = "SELECT grouping((SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)), \
                 (SELECT t1.v FROM gstest5 t2 WHERE id = t1.id) AS s \
                 FROM gstest5 t1 GROUP BY GROUPING SETS (v, s) \
                 ORDER BY CASE WHEN grouping((SELECT t1.v FROM gstest5 t2 WHERE id = t1.id)) = 0 \
                 THEN (SELECT t1.v FROM gstest5 t2 WHERE id = t1.id) ELSE NULL END NULLS FIRST";
    let p2396 = plan_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q2396}"));
    assert!(p2396.contains("GROUPING((SubPlan 1))"), "p2396:\n{p2396}");
    assert!(p2396.contains("GROUPING((SubPlan 2))"), "p2396:\n{p2396}");
    assert!(p2396.contains("Hash Key: (SubPlan 3)"), "p2396:\n{p2396}");
    assert_eq!(rows(&mut s, q2396).len(), 10);
}

#[test]
fn partition_aggregate_preserves_wholerow_cast_when_live_only() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pagg_tab1 (x int, y int) PARTITION BY RANGE (x)");
    execute(&mut s, "CREATE TABLE pagg_tab1_p1 PARTITION OF pagg_tab1 FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "CREATE TABLE pagg_tab1_p2 PARTITION OF pagg_tab1 FOR VALUES FROM (10) TO (20)");
    execute(&mut s, "INSERT INTO pagg_tab1 SELECT i % 20, i % 10 FROM generate_series(0, 99) i");
    execute(&mut s, "CREATE TABLE pagg_tab2 (x int, y int) PARTITION BY RANGE (y)");
    execute(&mut s, "CREATE TABLE pagg_tab2_p1 PARTITION OF pagg_tab2 FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "CREATE TABLE pagg_tab2_p2 PARTITION OF pagg_tab2 FOR VALUES FROM (10) TO (20)");
    execute(&mut s, "INSERT INTO pagg_tab2 SELECT i % 10, i % 20 FROM generate_series(0, 99) i");
    execute(&mut s, "SET enable_partitionwise_aggregate = on");
    execute(&mut s, "SET max_parallel_workers_per_gather = 0");

    let live = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.x, sum(t1.y), count(t1) \
         FROM pagg_tab1 t1, pagg_tab2 t2 WHERE t1.x = t2.y GROUP BY t1.x ORDER BY 1, 2, 3",
    );
    assert!(live.contains("(count(((t1.*)::pagg_tab1)))"), "live:\n{live}");
    assert!(!live.contains("count(t1.*)"), "live:\n{live}");

    let pruned = plan_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT count(t1) FROM pagg_tab1 t1 WHERE t1.x = 100");
    assert!(pruned.contains("Output: count(t1.*)"), "pruned:\n{pruned}");
    assert!(!pruned.contains("::pagg_tab1"), "pruned:\n{pruned}");
}

#[test]
fn with_merge_and_delete_using_outputs_match_pg18() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m (k int, v text)");
    execute(&mut s, "INSERT INTO m VALUES (1, 'old')");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(&mut s, "CREATE TABLE a_star (class char, a int, aa int)");
    execute(&mut s, "CREATE TABLE b_star (b text) INHERITS (a_star)");
    execute(&mut s, "INSERT INTO a_star VALUES ('a', 1, 47)");
    execute(&mut s, "INSERT INTO b_star VALUES ('b', 2, 47, 'x')");

    let w3241 = plan_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         WITH cte_basic AS MATERIALIZED (SELECT 1 a, 'cte_basic val' b) \
         MERGE INTO m USING (SELECT 0 k, 'merge source SubPlan' v OFFSET 0) o ON m.k = o.k \
         WHEN MATCHED THEN UPDATE SET v = (SELECT b || ' merge update' FROM cte_basic WHERE a = m.k LIMIT 1) \
         WHEN NOT MATCHED THEN INSERT VALUES (o.k, o.v)",
    );
    assert!(w3241.contains("Output: m.ctid, o.k, o.v, o.*"), "w3241:\n{w3241}");
    assert!(w3241.contains("Output: o.k, o.v, o.*"), "w3241:\n{w3241}");

    let w3290 = plan_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         WITH cte_init AS MATERIALIZED (SELECT 1 a, 'cte_init val' b) \
         MERGE INTO m USING (SELECT 1 k, 'merge source InitPlan' v OFFSET 0) o ON m.k = o.k \
         WHEN MATCHED THEN UPDATE SET v = (SELECT b || ' merge update' FROM cte_init WHERE a = 1 LIMIT 1) \
         WHEN NOT MATCHED THEN INSERT VALUES (o.k, o.v)",
    );
    assert!(w3290.contains("Output: m.ctid, o.k, o.v, o.*"), "w3290:\n{w3290}");
    assert!(w3290.contains("Output: o.k, o.v, o.*"), "w3290:\n{w3290}");

    let w3334_sql = "WITH merge_source_cte AS MATERIALIZED (SELECT 15 a, 'merge_source_cte val' b) \
                     MERGE INTO m USING (SELECT * FROM merge_source_cte) o ON m.k = o.a \
                     WHEN MATCHED THEN UPDATE SET v = (SELECT b || merge_source_cte.*::text || ' merge update' FROM merge_source_cte WHERE a = 15) \
                     WHEN NOT MATCHED THEN INSERT VALUES (o.a, o.b || (SELECT merge_source_cte.*::text || ' merge insert' FROM merge_source_cte))";
    let w3334 = plan_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {w3334_sql}"));
    assert!(w3334.contains("Output: m.ctid, merge_source_cte.a, merge_source_cte.b, merge_source_cte.*"), "w3334:\n{w3334}");
    assert!(w3334.contains("Output: merge_source_cte.a, merge_source_cte.b, merge_source_cte.*"), "w3334:\n{w3334}");
    execute(&mut s, w3334_sql);
    assert_eq!(rows(&mut s, "SELECT k FROM m WHERE k = 15"), vec![vec![Datum::Int4(15)]]);

    let w3622 = plan_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         WITH wcte AS (INSERT INTO int8_tbl VALUES (42, 47) RETURNING q2) \
         DELETE FROM a_star USING wcte WHERE aa = q2",
    );
    assert!(w3622.contains("Output: wcte.*, a_star.tableoid, a_star.ctid"), "w3622:\n{w3622}");
    assert!(w3622.contains("Output: a_star_1.aa, a_star_1.tableoid, a_star_1.ctid"), "w3622:\n{w3622}");
    assert!(w3622.contains("Output: a_star_2.aa, a_star_2.tableoid, a_star_2.ctid"), "w3622:\n{w3622}");
    assert!(w3622.contains("Output: wcte.*, wcte.q2"), "w3622:\n{w3622}");
}
