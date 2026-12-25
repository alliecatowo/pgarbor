//! Wave 7 Lane 7g integration tests: EXISTS-to-ANY hashing and parallel InitPlan safety.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, seen, session};

fn enable_parallel(s: &mut Session) {
    for setting in [
        "parallel_setup_cost = 0",
        "parallel_tuple_cost = 0",
        "min_parallel_table_scan_size = 0",
        "max_parallel_workers_per_gather = 4",
    ] {
        execute(s, &format!("SET {setting}"));
    }
}

fn plan_text(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|r| match r.as_slice() {
            [Datum::Text(line)] => line.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn exists_in_or_converts_to_hashed_any_and_preserves_rows() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t_ex (a int PRIMARY KEY, b int, c int)");
    execute(s, "CREATE TABLE u_ex (k int PRIMARY KEY, v int)");
    execute(s, "INSERT INTO t_ex SELECT g, g % 100, g % 10 FROM generate_series(1, 5000) g");
    execute(s, "INSERT INTO u_ex SELECT g * 2, g FROM generate_series(1, 2500) g");
    execute(s, "INSERT INTO t_ex VALUES (9999, NULL, -1), (10000, NULL, 1)");
    execute(s, "ANALYZE t_ex");
    execute(s, "ANALYZE u_ex");

    let q_big = "SELECT count(*) FROM t_ex t WHERE (EXISTS (SELECT 1 FROM u_ex u WHERE u.k = t.b) OR c < 0)";
    let p_big = plan_text(s, q_big);
    assert!(p_big.contains("hashed SubPlan 2"), "expected hashed SubPlan 2:\n{p_big}");
    // b in 0..99: evens in 2..98 (49 values) * 50 rows each = 2450 rows, plus (9999, NULL, -1) => 2451.
    assert_eq!(rows(s, q_big), vec![vec![Datum::Int8(2451)]]);

    let q_comm = "SELECT count(*) FROM t_ex t WHERE (EXISTS (SELECT 1 FROM u_ex u WHERE t.b = u.k) OR c < 0)";
    let p_comm = plan_text(s, q_comm);
    assert!(p_comm.contains("hashed SubPlan 2"), "expected hashed SubPlan 2 for commuted eq:\n{p_comm}");
    assert_eq!(rows(s, q_comm), vec![vec![Datum::Int8(2451)]]);

    let q_small = "SELECT count(*) FROM t_ex t WHERE (EXISTS (SELECT 1 FROM u_ex u WHERE u.k = t.b) OR c < 0) AND a = 2";
    let p_small = plan_text(s, q_small);
    assert!(p_small.contains("EXISTS(SubPlan 1)"), "expected EXISTS(SubPlan 1) with selective filter:\n{p_small}");
    assert_eq!(rows(s, q_small), vec![vec![Datum::Int8(1)]]);

    // NOT EXISTS must keep EXISTS semantics for NULLs (never rewrite to NOT (NULL = ANY (...))).
    let q_not = "SELECT count(*) FROM t_ex t WHERE NOT EXISTS (SELECT 1 FROM u_ex u WHERE u.k = t.b)";
    let p_not = plan_text(s, q_not);
    assert!(!p_not.contains("hashed SubPlan"), "NOT EXISTS must not convert to hashed ANY:\n{p_not}");
    assert_eq!(rows(s, q_not), vec![vec![Datum::Int8(2552)]]);
}

#[test]
fn exists_to_any_in_values_cell_preserves_null_vs_false() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE tv_outer (x int)");
    execute(s, "CREATE TABLE tv_inner (y int)");
    execute(s, "INSERT INTO tv_outer VALUES (NULL), (1)");
    execute(s, "INSERT INTO tv_inner VALUES (1)");
    let got = seen(
        s,
        "SELECT x, v FROM tv_outer t, LATERAL (VALUES (EXISTS (SELECT 1 FROM tv_inner i WHERE i.y = t.x))) AS s(v) ORDER BY x NULLS FIRST",
    );
    assert_eq!(got, "NULL|f; 1|t");
}

#[test]
fn parallel_outer_scan_allows_gather_initplan_without_limit() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p_outer (unique1 int, payload int)");
    execute(s, "CREATE TABLE p_inner (unique1 int)");
    execute(s, "INSERT INTO p_outer SELECT g, g FROM generate_series(1, 5000) g");
    execute(s, "INSERT INTO p_inner SELECT g FROM generate_series(1, 5000) g");
    execute(s, "ANALYZE p_outer");
    execute(s, "ANALYZE p_inner");
    execute(s, "ALTER TABLE p_inner SET (parallel_workers = 2)");
    execute(s, "SET enable_indexscan = off");
    execute(s, "SET enable_indexonlyscan = off");
    execute(s, "SET enable_bitmapscan = off");

    let q_max = "SELECT count(*) FROM p_outer WHERE p_outer.unique1 = (SELECT max(p_inner.unique1) FROM p_inner)";
    execute(s, "SET max_parallel_workers_per_gather = 0");
    let serial = rows(s, q_max);
    assert_eq!(serial, vec![vec![Datum::Int8(1)]]);

    enable_parallel(s);
    let plan = plan_text(s, q_max);
    assert!(plan.contains("Parallel Seq Scan on p_outer"), "expected parallel outer scan:\n{plan}");
    assert!(plan.contains("InitPlan 1"), "expected InitPlan 1:\n{plan}");
    assert_eq!(rows(s, q_max), serial);

    // Limit-bearing InitPlans with Gather stay restricted so workers never observe different arbitrary rows.
    let q_lim = "SELECT count(*) FROM p_outer WHERE p_outer.unique1 = (SELECT p_inner.unique1 FROM p_inner WHERE p_inner.unique1 > 10 LIMIT 1)";
    let plan_lim = plan_text(s, q_lim);
    assert!(!plan_lim.contains("Parallel Seq Scan on p_outer"), "Limit InitPlan must not run Gather in workers:\n{plan_lim}");
    assert_eq!(rows(s, q_lim), vec![vec![Datum::Int8(1)]]);
}
