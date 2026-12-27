//! Wave 2 `2A-planner-upper` integration tests: PG 18.7 upper pathification, partial paths,
//! parallel hash join / partial aggregate / gather merge exact row parity, and safety gates.
use crate::support;
use pgarbor::Session;
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> String {
    format!("{:?}", rows(s, sql))
}

fn enable_parallel(s: &mut Session) {
    for setting in [
        "parallel_setup_cost = 0",
        "parallel_tuple_cost = 0",
        "min_parallel_table_scan_size = 0",
        "min_parallel_index_scan_size = 0",
        "max_parallel_workers_per_gather = 4",
    ] {
        execute(s, &format!("SET {setting}"));
    }
}

#[test]
fn parallel_upper_paths_match_serial_rows() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int, b int, c text)");
    execute(s, "INSERT INTO t SELECT g, g % 11, 'v' || (g % 13)::text FROM generate_series(1, 2000) g");
    execute(s, "CREATE TABLE u(k int, v int)");
    execute(s, "INSERT INTO u SELECT g, g * 2 FROM generate_series(1, 1000) g");
    execute(s, "ANALYZE t");
    execute(s, "ANALYZE u");

    let queries = [
        "SELECT a, a + b FROM t WHERE a % 97 = 0 ORDER BY a",
        "SELECT count(*), sum(a), min(a), max(a) FROM t",
        "SELECT b, count(*), sum(a) FROM t GROUP BY b ORDER BY b",
        "SELECT count(*) FROM t JOIN u ON t.a = u.k",
        "SELECT count(*) FROM t LEFT JOIN u ON t.a = u.k",
        "SELECT count(*) FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.k = t.a)",
        "SELECT count(*) FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.k = t.a)",
        "SELECT a FROM t ORDER BY b, a LIMIT 25",
        "SELECT DISTINCT b FROM t ORDER BY b",
        "SELECT DISTINCT ON (b) b, a FROM t ORDER BY b, a",
    ];

    execute(s, "SET max_parallel_workers_per_gather = 0");
    let serial: Vec<String> = queries.iter().map(|q| text(s, q)).collect();

    enable_parallel(s);
    for (q, expected) in queries.iter().zip(&serial) {
        assert_eq!(&text(s, q), expected, "row mismatch for: {q}");
    }

    let agg_plan = text(s, "EXPLAIN (COSTS OFF) SELECT b, count(*), sum(a) FROM t GROUP BY b");
    assert!(agg_plan.contains("Gather"), "expected Gather in grouped agg plan: {agg_plan}");
    assert!(agg_plan.contains("Partial"), "expected Partial agg in grouped agg plan: {agg_plan}");

    let plain_agg_plan = text(s, "EXPLAIN (COSTS OFF) SELECT count(*), sum(a) FROM t");
    assert!(plain_agg_plan.contains("Gather"), "expected Gather in plain agg plan: {plain_agg_plan}");
    assert!(plain_agg_plan.contains("Partial"), "expected Partial agg in plain agg plan: {plain_agg_plan}");

    let order_plan = text(s, "EXPLAIN (COSTS OFF) SELECT a FROM t ORDER BY a");
    assert!(order_plan.contains("Gather Merge") || order_plan.contains("Gather"), "expected Gather [Merge] in ordered plan: {order_plan}");

    let join_plan = text(s, "EXPLAIN (COSTS OFF) SELECT count(*) FROM t JOIN u ON t.a = u.k");
    assert!(join_plan.contains("Gather"), "expected Gather in join plan: {join_plan}");
}

#[test]
fn parallel_safety_gates_block_unsafe_and_locking_queries() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT g FROM generate_series(1, 500) g");
    execute(s, "ANALYZE t");
    execute(s, "CREATE FUNCTION unsafe_id(x int) RETURNS int LANGUAGE sql PARALLEL UNSAFE AS 'SELECT x'");
    enable_parallel(s);

    let unsafe_plan = text(s, "EXPLAIN (COSTS OFF) SELECT unsafe_id(a) FROM t");
    assert!(!unsafe_plan.contains("Gather"), "unsafe function must not use Gather: {unsafe_plan}");

    let lock_plan = text(s, "EXPLAIN (COSTS OFF) SELECT a FROM t FOR UPDATE");
    assert!(!lock_plan.contains("Gather"), "FOR UPDATE must not use Gather: {lock_plan}");

    execute(s, "SET max_parallel_workers_per_gather = 0");
    let disabled_plan = text(s, "EXPLAIN (COSTS OFF) SELECT count(*) FROM t");
    assert!(!disabled_plan.contains("Gather"), "max_parallel_workers_per_gather = 0 must not use Gather: {disabled_plan}");
}

#[test]
fn sqljson_volatile_agg_postponed_above_sort() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    let plan = text(
        s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT i % 2 AS g, JSON_ARRAYAGG(i RETURNING text) || random()::text AS ja \
         FROM generate_series(1, 3) i GROUP BY i % 2 ORDER BY count(*)",
    );
    assert!(plan.contains("Sort"), "expected Sort in plan: {plan}");
    assert!(plan.contains("Aggregate"), "expected Aggregate in plan: {plan}");
    let out = rows(
        s,
        "SELECT i % 2 AS g, JSON_ARRAYAGG(i RETURNING text) || random()::text AS ja \
         FROM generate_series(1, 3) i GROUP BY i % 2 ORDER BY count(*)",
    );
    assert_eq!(out.len(), 2, "expected 2 grouped rows: {out:?}");
}
