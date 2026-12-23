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

/// An order that the serial plan gets from an index or a merge is kept under `Gather`.
#[test]
fn workers_keep_the_order_that_the_steps_above_read() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int, b int, c int)");
    execute(s, "INSERT INTO t SELECT g, g % 70, g % 3 FROM generate_series(1, 20000) g");
    execute(s, "CREATE INDEX ON t (a)");
    execute(s, "CREATE INDEX ON t (b)");
    execute(s, "ANALYZE t");
    let queries = [
        "SELECT a FROM t ORDER BY a",
        "SELECT a FROM t WHERE c = 1 ORDER BY a",
        "SELECT a, c FROM t ORDER BY a, c",
        "SELECT b, c FROM t ORDER BY b, c",
        "SELECT b, count(*) FROM t GROUP BY b ORDER BY b",
        "SELECT DISTINCT b FROM t",
        "SELECT DISTINCT ON (b) b, c FROM t ORDER BY b, c",
        "SELECT a, row_number() OVER (ORDER BY a) FROM t",
        "SELECT b, sum(a) OVER (PARTITION BY b) FROM t ORDER BY b",
        "SELECT a FROM t WHERE a < 9000 UNION ALL SELECT a FROM t WHERE a > 11000 ORDER BY 1",
        "SELECT a FROM t WHERE a < 9000 UNION SELECT b FROM t ORDER BY 1",
        "SELECT b FROM t INTERSECT SELECT a FROM t ORDER BY 1",
        "SELECT x.a FROM t x JOIN t y USING (a) ORDER BY x.a",
        "SELECT a FROM t ORDER BY a LIMIT 7 OFFSET 100",
    ];
    for off in ["enable_hashagg", "enable_seqscan", "enable_bitmapscan"] {
        execute(s, &format!("SET {off} = off"));
        execute(s, "SET max_parallel_workers_per_gather = 0");
        let serial: Vec<String> = queries.iter().map(|q| text(s, q)).collect();
        for setting in ["parallel_setup_cost", "parallel_tuple_cost", "min_parallel_table_scan_size"] {
            execute(s, &format!("SET {setting} = 0"));
        }
        execute(s, "SET max_parallel_workers_per_gather = 4");
        for (query, expected) in queries.iter().zip(&serial) {
            let plan = rows(s, &format!("EXPLAIN (COSTS OFF) {query}"));
            assert!(&text(s, query) == expected, "{off} off: {query}: {plan:?}");
        }
    }
}
