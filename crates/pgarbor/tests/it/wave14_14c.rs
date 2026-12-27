//! Wave 14C integration tests: `subselect:1572` ProjectSet SRF ordering,
//! `subselect:2427,2540,2610,2681` join Output ordering (PHVs after plain Vars) with `2478`
//! preserved, `subselect:2833` pseudoconstant `now() = now()` gating Result over Nested Loop,
//! `join:5659` lateral qual preservation keeping LEFT JOIN unreduced, and `join:9226,9240`
//! prepended pulled-up subquery quals.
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

/// `subselect:1572`: split inner `ProjectSet` emits `generate_series(1, 50), i.f1`.
#[test]
fn subselect_1572_project_set_puts_srf_first() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int4_tbl (f1 int);
         INSERT INTO int4_tbl VALUES (0),(123456),(-123456),(2147483647),(-2147483647);
         ANALYZE int4_tbl;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT * FROM int4_tbl o WHERE (f1, f1) IN
           (SELECT f1, generate_series(1, 50) / 10 g FROM int4_tbl i GROUP BY f1)",
    );
    assert!(plan.contains("Output: generate_series(1, 50), i.f1"), "{plan}");
}

/// `subselect:2427,2540,2610,2681` (plus `2478` regression guard): join `Output:` places
/// `PlaceHolderVar`s after plain Vars while keeping `2478`'s plain-Var order.
#[test]
fn subselect_2427_2540_2610_2681_phv_join_output_order() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES
           (123,456),(123,4567890123456789),(4567890123456789,123),
           (4567890123456789,4567890123456789),(4567890123456789,-4567890123456789);
         ANALYZE int8_tbl;",
    );
    let has_adjacent = |plan: &str, a: &str, b: &str| {
        let lines: Vec<&str> = plan.lines().map(str::trim).collect();
        lines.windows(2).any(|w| w[0].ends_with(a) && w[1] == b)
    };

    let p2427 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT t1.q1, x FROM int8_tbl t1 LEFT JOIN
           (int8_tbl t2 LEFT JOIN LATERAL (SELECT t2.q1 + 1 AS x, * FROM int8_tbl t3) t3 ON t2.q2 = t3.q2)
           ON t1.q2 = t2.q2
         ORDER BY 1, 2",
    );
    assert!(
        has_adjacent(&p2427, "Nested Loop Left Join", "Output: t2.q2, ((t2.q1 + 1))"),
        "{p2427}"
    );

    let p2478 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT t1.q1, x FROM int8_tbl t1 LEFT JOIN
           (int8_tbl t2 INNER JOIN LATERAL (SELECT t2.q2 AS x, * FROM int8_tbl t3) ss ON t2.q2 = ss.q1)
           ON t1.q1 = t2.q1
         ORDER BY 1, 2",
    );
    assert!(p2478.contains("Output: t2.q2, t2.q1"), "{p2478}");

    let p2540 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT t1.q1, x FROM int8_tbl t1 LEFT JOIN
           (int8_tbl t2 LEFT JOIN LATERAL (SELECT t2.q2 AS x, * FROM int8_tbl t3) ss ON t2.q2 = ss.q1)
           ON t1.q1 = t2.q1
         ORDER BY 1, 2",
    );
    assert!(
        has_adjacent(&p2540, "Nested Loop Left Join", "Output: t2.q1, (t2.q2)"),
        "{p2540}"
    );

    execute(&mut s, "SET join_collapse_limit = 1;");
    let p2610 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT ss2.* FROM int8_tbl t1 LEFT JOIN
           (int8_tbl t2 LEFT JOIN (SELECT coalesce(q1) AS x, * FROM int8_tbl t3) ss1 ON t2.q1 = ss1.q2
            INNER JOIN LATERAL (SELECT ss1.x AS y, * FROM int8_tbl t4) ss2 ON t2.q2 = ss2.q1)
           ON t1.q2 = ss2.q1
         ORDER BY 1, 2, 3",
    );
    assert!(p2610.contains("Output: t2.q2, (COALESCE(t3.q1))"), "{p2610}");
    execute(&mut s, "RESET join_collapse_limit;");

    let p2681 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT ss2.* FROM int8_tbl t1 LEFT JOIN
           (int8_tbl t2 LEFT JOIN (SELECT coalesce(q1) AS x, * FROM int8_tbl t3) ss1 ON t2.q1 = ss1.q2
            LEFT JOIN LATERAL (SELECT ss1.x AS y, * FROM int8_tbl t4) ss2 ON t2.q2 = ss2.q1)
           ON t1.q2 = ss2.q1
         ORDER BY 1, 2, 3",
    );
    assert!(
        has_adjacent(&p2681, "Nested Loop", "Output: t4.q1, t4.q2, ((COALESCE(t3.q1)))"),
        "{p2681}"
    );
}

/// `subselect:2833`: pseudoconstant `now() = now()` across inlined `NOT MATERIALIZED` CTEs
/// becomes a gating `Result (One-Time Filter: (now() = now())) -> Nested Loop -> Materialize`.
#[test]
fn subselect_2833_now_eq_now_gates_nested_loop() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE subselect_tbl (f1 int, f2 int, f3 float);
         INSERT INTO subselect_tbl VALUES (1,2,3),(2,3,4),(3,4,5),(1,1,1),(2,2,2),(3,3,3),(6,7,8),(8,9,null);",
    );
    let q = "WITH x AS NOT MATERIALIZED (SELECT * FROM (SELECT f1, now() AS n FROM subselect_tbl) ss)
             SELECT * FROM x, x x2 WHERE x.n = x2.n";
    let plan = explain_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q}"));
    assert!(plan.starts_with("Result\n"), "{plan}");
    assert!(plan.contains("One-Time Filter: (now() = now())"), "{plan}");
    assert!(plan.contains("->  Nested Loop"), "{plan}");
    assert!(plan.contains("->  Materialize"), "{plan}");
    assert!(!plan.contains("Merge Join"), "{plan}");
    assert_eq!(rows(&mut s, q).len(), 64);
}

/// `join:5659` and `join:9226,9240`: lateral subquery quals keep `LEFT JOIN` unreduced,
/// and pulled-up subquery quals prepend before outer `WHERE` quals after self-join removal.
#[test]
fn join_5659_9226_9240_pull_up_quals() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES
           (123,456),(123,4567890123456789),(4567890123456789,123),
           (4567890123456789,4567890123456789),(4567890123456789,-4567890123456789);
         CREATE TABLE sl (a int, b int, c int, bool_col bool);
         CREATE UNIQUE INDEX sl_ab_idx ON sl (a, b);",
    );
    let q5659 = "SELECT * FROM int8_tbl t1 LEFT JOIN int8_tbl t2 ON t1.q2 = t2.q1,
                 LATERAL (SELECT * FROM int8_tbl t3 WHERE t2.q1 = t2.q2) ss";
    let p5659 = explain_text(&mut s, &format!("EXPLAIN (COSTS OFF) {q5659}"));
    assert!(p5659.contains("Left Join"), "t1 LEFT JOIN t2 must not be reduced to INNER JOIN:\n{p5659}");
    assert!(p5659.contains("Filter: (t2.q1 = t2.q2)"), "{p5659}");
    assert_eq!(rows(&mut s, q5659).len(), 10);

    let p9226 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT s.a FROM (SELECT * FROM sl WHERE c IS NOT NULL) s, sl t
         WHERE t.a = s.a AND t.b = s.b",
    );
    assert!(p9226.contains("Filter: ((c IS NOT NULL) AND (a IS NOT NULL) AND (b IS NOT NULL))"), "{p9226}");

    execute(&mut s, "SET enable_indexscan = off; SET enable_bitmapscan = off;");
    let p9240 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT t1.a, ss.a FROM sl t1
           LEFT JOIN (SELECT s.a FROM (SELECT * FROM sl WHERE c IS NOT NULL) s
                                      JOIN sl t ON t.a = s.a AND t.b = s.b) ss
             ON ss.a = t1.a",
    );
    assert!(p9240.contains("Filter: ((c IS NOT NULL) AND (a IS NOT NULL) AND (b IS NOT NULL))"), "{p9240}");
}

/// `limit:444`: a non-split `ProjectSet` directly under `Limit` (`Mode::Loose`) keeps SQL target order.
#[test]
fn limit_444_non_split_project_set_keeps_sql_order() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t (a int, b int);
         CREATE INDEX t_b_idx ON t (b);
         INSERT INTO t SELECT g, g FROM generate_series(1, 100) g;
         ANALYZE t;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT a, b, generate_series(1, 10) FROM t ORDER BY b LIMIT 7",
    );
    let lines: Vec<&str> = plan.lines().map(str::trim).collect();
    assert!(
        lines.windows(2).any(|w| w[0].ends_with("ProjectSet") && w[1] == "Output: a, b, generate_series(1, 10)"),
        "{plan}"
    );
}
