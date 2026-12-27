//! Integration tests for Wave 14 lane 14E: PG 18.7 optimizer equivclass and indxpath parity.

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions};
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

#[test]
fn wave14_14e_equivclass_and_indxpath_join_parity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave14_14e.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    for stmt in [
        "CREATE TABLE int4_tbl (f1 int)",
        "INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647)",
        "CREATE TABLE int8_tbl (q1 int8, q2 int8)",
        "INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789), (4567890123456789, 123), (4567890123456789, 4567890123456789), (4567890123456789, -4567890123456789)",
        "CREATE TABLE tenk1 (unique1 int, unique2 int, stringu1 name, stringu2 name)",
        "INSERT INTO tenk1 SELECT i, i, 'A', 'B' FROM generate_series(0, 999) i",
        "CREATE INDEX tenk1_unique1 ON tenk1 (unique1)",
        "CREATE INDEX tenk1_unique2 ON tenk1 (unique2)",
        "CREATE TABLE rescan_bhs (a int)",
        "INSERT INTO rescan_bhs VALUES (1), (2)",
        "CREATE INDEX rescan_bhs_a_idx ON rescan_bhs (a)",
        "CREATE TABLE m10k (unique1 int, two int, twenty int)",
        "INSERT INTO m10k SELECT i, i % 2, i % 20 FROM generate_series(0, 99) i",
        "ANALYZE",
        // Keep sj/sk unanalyzed like join.sql lines 8808-8814.
        "CREATE TABLE sj (a int UNIQUE, b int, c int)",
        "CREATE TABLE sk (a int, b int)",
        "CREATE INDEX sk_a_idx ON sk (a)",
    ] {
        execute(&mut s, stmt);
    }

    // join:4119 — single multi-rel const EC preserves original operand order `1 = (SubPlan 1)`.
    let p4119 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM int8_tbl t1 LEFT JOIN
           (SELECT q1 AS x, 42 AS y FROM int8_tbl t2) ss ON t1.q2 = ss.x
         WHERE 1 = (SELECT 1 FROM int8_tbl t3 WHERE ss.y IS NOT NULL LIMIT 1)
         ORDER BY 1, 2",
    );
    assert!(
        p4119.contains("Filter: (1 = (SubPlan 1))"),
        "expected `Filter: (1 = (SubPlan 1))` in:\n{p4119}"
    );

    // join:6535 — single multi-rel const EC preserves original operand order `1 = COALESCE((1))`.
    let p6535 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM (SELECT 1 AS id) AS xx
         LEFT JOIN (tenk1 AS a1 FULL JOIN (SELECT 1 AS id) AS yy ON (a1.unique1 = yy.id))
           ON (xx.id = COALESCE(yy.id))",
    );
    assert!(
        p6535.contains("Filter: (1 = COALESCE((1)))"),
        "expected `Filter: (1 = COALESCE((1)))` in:\n{p6535}"
    );

    // join:8812 — skip unselective whole-index Bitmap Heap Scan when forward index has useful pathkeys.
    execute(&mut s, "SET join_collapse_limit TO 1");
    execute(&mut s, "SET enable_seqscan TO off");
    execute(&mut s, "SET enable_hashjoin TO off");
    execute(&mut s, "SET enable_mergejoin TO off");
    let p8812 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT 1 FROM
           (sk k1 JOIN sk k2 ON k1.a = k2.a)
           JOIN (sj j1 JOIN sj j2 ON j1.a = j2.a) ON j1.b = k1.b",
    );
    assert!(
        p8812.contains("Index Scan using sk_a_idx on sk k1")
            && p8812.contains("Index Only Scan using sk_a_idx on sk k2")
            && p8812.contains("Index Cond: (a = k1.a)")
            && !p8812.contains("Bitmap Heap Scan on sk"),
        "expected Index Scan k1 -> Index Only Scan k2 in:\n{p8812}"
    );
    execute(&mut s, "RESET join_collapse_limit");
    execute(&mut s, "RESET enable_hashjoin");
    execute(&mut s, "RESET enable_mergejoin");

    // join:11483 non-regression — rescan_bhs keeps whole-index Bitmap Heap Scan when no useful pathkeys exist.
    execute(&mut s, "SET enable_indexscan TO off");
    let p11483 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM rescan_bhs t1 LEFT JOIN rescan_bhs t2 ON t1.a IN
           (SELECT a FROM rescan_bhs t3 WHERE t2.a > 1)",
    );
    assert!(
        p11483.contains("Bitmap Heap Scan on rescan_bhs t1")
            && p11483.contains("Bitmap Index Scan on rescan_bhs_a_idx"),
        "expected whole-index Bitmap Heap Scan for rescan_bhs in:\n{p11483}"
    );
    execute(&mut s, "RESET enable_indexscan");
    execute(&mut s, "RESET enable_seqscan");

    // memoize:184 non-regression — Seq Scan Filter keeps baserestrictinfo before ppi_clauses.
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = off");
    let p_mem = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT COUNT(*), AVG(t1.twenty) FROM m10k t1 LEFT JOIN
         LATERAL (SELECT t1.twenty AS c1, t2.unique1 AS c2, t2.two FROM m10k t2) s
         ON t1.two = s.two
         WHERE s.c1 = s.c2 AND t1.unique1 < 1000",
    );
    assert!(
        p_mem.contains("Filter: ((t1.twenty = unique1) AND (t1.two = two))"),
        "expected baserestrictinfo before ppi_clauses in:\n{p_mem}"
    );

    drop(s);
    db.close().unwrap();
    drop(db);
}
