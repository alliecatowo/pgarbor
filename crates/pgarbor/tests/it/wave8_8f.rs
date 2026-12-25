//! Wave 8 lane 8f regression tests covering `with`, `groupingsets`, and `partition_prune` fixes.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn plan_verbose(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn with_search_and_cycle_worktable_output_matches_named_order() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE graph0(f int, t int, label text)");
    execute(&mut s, "INSERT INTO graph0 VALUES (1, 2, 'a'), (2, 3, 'b')");

    let depth = plan_verbose(
        &mut s,
        "WITH RECURSIVE search_graph(f, t, label) AS (
           SELECT * FROM graph0 g
           UNION ALL
           SELECT g.* FROM graph0 g, search_graph sg WHERE g.f = sg.t
         ) SEARCH DEPTH FIRST BY f, t SET seq
         SELECT * FROM search_graph ORDER BY seq",
    );
    assert!(depth.windows(4).any(|w| {
        w[0] == "Output: sg.seq, sg.t"
            && w[1] == "Sort Key: sg.t"
            && w[2] == "->  WorkTable Scan on search_graph sg"
            && w[3] == "Output: sg.seq, sg.t"
    }), "{depth:?}");

    let cycle = plan_verbose(
        &mut s,
        "WITH RECURSIVE search_graph(f, t, label) AS (
           SELECT * FROM graph0 g
           UNION ALL
           SELECT g.* FROM graph0 g, search_graph sg WHERE g.f = sg.t
         ) CYCLE f, t SET is_cycle USING path
         SELECT * FROM search_graph",
    );
    assert!(cycle.windows(4).any(|w| {
        w[0] == "Output: sg.path, sg.t"
            && w[1] == "Sort Key: sg.t"
            && w[2] == "->  WorkTable Scan on search_graph sg"
            && w[3] == "Output: sg.path, sg.t"
    }), "{cycle:?}");
}

#[test]
fn groupingsets_narrows_values_scan_output_and_keeps_filter_and_results() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");

    let got = plan_verbose(
        &mut s,
        "SELECT generate_series(1, a) AS g
         FROM (VALUES (1, 1), (2, 2)) AS t (a, b)
         GROUP BY rollup(g)
         ORDER BY 1",
    );
    assert!(got.windows(2).any(|w| {
        w[0] == "->  Values Scan on \"*VALUES*\"" && w[1] == "Output: \"*VALUES*\".column1"
    }), "{got:?}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT generate_series(1, a) AS g
             FROM (VALUES (1, 1), (2, 2)) AS t (a, b)
             GROUP BY rollup(g)
             ORDER BY 1",
        ),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Null]]
    );

    assert_eq!(
        rows(&mut s, "SELECT b FROM (VALUES (1, 2), (3, 4)) v(a, b) WHERE a = 1"),
        vec![vec![Datum::Int4(2)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (VALUES (1, 2), (3, 4)) v(a, b)"),
        vec![vec![Datum::Int8(2)]]
    );
}

#[test]
fn groupingsets_pulls_up_sublink_lateral_and_values_under_plain_group_by() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE int8_tbl(q1 int8, q2 int8)");
    execute(&mut s, "INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789)");

    let lateral = plan_verbose(
        &mut s,
        "SELECT (SELECT grouping(ss.x))
         FROM int8_tbl i1
         CROSS JOIN LATERAL (SELECT (SELECT i1.q1) AS x) ss
         GROUP BY ss.x",
    );
    assert!(!lateral.iter().any(|l| l.contains("InitPlan")), "{lateral:?}");
    assert!(!lateral.iter().any(|l| l.contains("Nested Loop")), "{lateral:?}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT (SELECT grouping(ss.x))
             FROM int8_tbl i1
             CROSS JOIN LATERAL (SELECT (SELECT i1.q1) AS x) ss
             GROUP BY ss.x",
        ),
        vec![vec![Datum::Int4(0)]]
    );

    let vals = plan(&mut s, "SELECT (SELECT grouping(v1)) FROM (VALUES ((SELECT 1))) v(v1) GROUP BY v1");
    assert!(!vals.iter().any(|l| l.contains("Values Scan")), "{vals:?}");
    assert_eq!(
        rows(&mut s, "SELECT (SELECT grouping(v1)) FROM (VALUES ((SELECT 1))) v(v1) GROUP BY v1"),
        vec![vec![Datum::Int4(0)]]
    );

    // Constant-only VALUES with nested GROUPING still evaluates cleanly.
    assert_eq!(
        rows(
            &mut s,
            "SELECT (SELECT (SELECT grouping(a,b) FROM (VALUES (1)) v2(c))
                     FROM (VALUES (1,2)) v1(a,b) GROUP BY (a,b))
             FROM (VALUES(6,7)) v3(e,f) GROUP BY ROLLUP(e,f)",
        ),
        vec![vec![Datum::Int4(0)], vec![Datum::Int4(0)], vec![Datum::Int4(0)]]
    );
}

#[test]
fn partition_prune_merge_pulls_up_inner_fromless_subquery_and_prunes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE part_abc (a int, b text, c bool) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE part_abc_1 (b text, a int, c bool)");
    execute(&mut s, "ALTER TABLE part_abc ATTACH PARTITION part_abc_1 FOR VALUES IN (1)");
    execute(&mut s, "CREATE TABLE part_abc_2 PARTITION OF part_abc FOR VALUES IN (2)");
    execute(&mut s, "CREATE VIEW part_abc_view AS SELECT * FROM part_abc WHERE b <> 'a' WITH CHECK OPTION");
    execute(
        &mut s,
        "CREATE FUNCTION stable_one() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql STABLE",
    );

    let p1 = plan(
        &mut s,
        "MERGE INTO part_abc_view pt
         USING (SELECT stable_one() AS pid) AS q JOIN part_abc_1 pt1 ON (q.pid = pt1.a) ON pt.a = pt1.a
         WHEN MATCHED THEN DELETE RETURNING pt.a",
    );
    assert!(!p1.iter().any(|l| l == "Merge on part_abc_2"), "{p1:?}");
    assert!(!p1.iter().any(|l| l == "->  Result"), "{p1:?}");
    assert!(p1.iter().any(|l| l == "Subplans Removed: 1"), "{p1:?}");

    let p2 = plan(
        &mut s,
        "MERGE INTO part_abc_view pt
         USING (SELECT stable_one() + 2 AS pid) AS q JOIN part_abc_1 pt1 ON (q.pid = pt1.a) ON pt.a = pt1.a
         WHEN MATCHED THEN DELETE RETURNING pt.a",
    );
    assert!(!p2.iter().any(|l| l == "Merge on part_abc_2"), "{p2:?}");
    assert!(!p2.iter().any(|l| l == "->  Result"), "{p2:?}");
    assert!(p2.iter().any(|l| l == "Subplans Removed: 2"), "{p2:?}");
}

#[test]
fn partition_prune_parallel_union_all_uses_single_gather_parallel_append() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE listp (a int) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE listp_12 PARTITION OF listp FOR VALUES IN (1, 2) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE listp_12_1 PARTITION OF listp_12 FOR VALUES IN (1)");
    execute(&mut s, "CREATE TABLE listp_12_2 PARTITION OF listp_12 FOR VALUES IN (2)");
    execute(&mut s, "ALTER TABLE listp_12_1 SET (parallel_workers = 0)");
    execute(&mut s, "SET parallel_setup_cost = 0");
    execute(&mut s, "SET parallel_tuple_cost = 0");

    let got = plan(
        &mut s,
        "SELECT * FROM listp WHERE a = (SELECT 1) UNION ALL SELECT * FROM listp WHERE a = (SELECT 2)",
    );
    assert_eq!(got.first().map(String::as_str), Some("Gather"), "{got:?}");
    assert_eq!(got.iter().filter(|l| l.contains("Gather")).count(), 1, "{got:?}");
    assert_eq!(got.iter().filter(|l| l.contains("Parallel Append")).count(), 3, "{got:?}");
}
