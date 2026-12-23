//! Parallel plans run in threads and give what the serial plan gives.
mod support;
use pgarbor::{Database, Session};
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> String {
    format!("{:?}", rows(s, sql))
}

#[test]
fn workers_give_the_rows_of_the_serial_plan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int, b int)");
    execute(s, "INSERT INTO t SELECT g, g % 7 FROM generate_series(1, 5000) g");
    execute(s, "UPDATE t SET b = b + 1 WHERE a % 1000 = 0");
    execute(s, "ANALYZE t");
    let queries = [
        "SELECT count(*), sum(a), avg(a), max(a), stddev(a::numeric) FROM t",
        "SELECT b, count(*), min(a) FROM t GROUP BY b",
        "SELECT a FROM t WHERE a % 500 = 0",
        "SELECT a FROM t WHERE a % 500 = 0 ORDER BY b, a",
        "SELECT x.b, count(*) FROM t x JOIN t y ON x.a = y.a GROUP BY x.b ORDER BY 1",
    ];
    execute(s, "SET max_parallel_workers_per_gather = 0");
    let serial: Vec<String> = queries.iter().map(|q| text(s, q)).collect();
    for setting in ["parallel_setup_cost = 0", "parallel_tuple_cost = 0", "min_parallel_table_scan_size = 0"] {
        execute(s, &format!("SET {setting}"));
    }
    execute(s, "SET max_parallel_workers_per_gather = 4");
    for (query, expected) in queries.iter().zip(&serial) {
        assert_eq!(&text(s, query), expected, "{query}");
        let plan = text(s, &format!("EXPLAIN (COSTS OFF) {query}"));
        assert!(plan.contains("Gather"), "{query}: {plan}");
    }
    let run = text(s, "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) SELECT count(*) FROM t");
    assert!(run.contains("Workers Launched: ") && !run.contains("Workers Launched: 0"), "{run}");
    execute(s, "SET max_parallel_workers = 0");
    let run = text(s, "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) SELECT count(*) FROM t");
    assert!(run.contains("Workers Launched: 0"), "{run}");
    assert_eq!(text(s, queries[0]), serial[0]);
}
