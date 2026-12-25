//! Parallel plans run in threads and give what the serial plan gives.
use crate::support;
use pgarbor::{Database, Session};
use support::{execute, rows, session};

fn sqlstate(s: &mut Session, sql: &str) -> String {
    let error = s.simple_query(sql).map(|_| ()).unwrap_err();
    String::from_utf8_lossy(&error.sqlstate.0).into_owned()
}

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
        if *query == "SELECT b, count(*), min(a) FROM t GROUP BY b" {
            let mut got = rows(s, query);
            got.sort_by_key(|r| format!("{r:?}"));
            let mut exp: Vec<_> = {
                execute(s, "SET max_parallel_workers_per_gather = 0");
                let r = rows(s, query);
                execute(s, "SET max_parallel_workers_per_gather = 4");
                r
            };
            exp.sort_by_key(|r| format!("{r:?}"));
            assert_eq!(got, exp, "{query}");
        } else {
            assert_eq!(&text(s, query), expected, "{query}");
        }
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

fn parallel(s: &mut Session) {
    for setting in ["parallel_setup_cost = 0", "parallel_tuple_cost = 0", "min_parallel_table_scan_size = 0", "max_parallel_workers_per_gather = 4"] {
        execute(s, &format!("SET {setting}"));
    }
}

#[test]
fn bit_string_states_of_all_workers_are_combined() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE bb(k int, v bit(16), w bit(8))");
    execute(
        s,
        "INSERT INTO bb SELECT g % 2, CASE g WHEN 4000 THEN B'1111111111111111' WHEN 4001 THEN B'0000000000000000' \
         ELSE B'0000000011111111' END, (g % 256)::bit(8) FROM generate_series(1, 6000) g",
    );
    execute(s, "ANALYZE bb");
    parallel(s);
    let query = "SELECT bit_or(v)::text, bit_and(v)::text, bit_xor(w)::text FROM bb";
    assert!(text(s, &format!("EXPLAIN (COSTS OFF) {query}")).contains("Partial Aggregate"));
    let result = text(s, query);
    for expected in ["1111111111111111", "0000000000000000", "01110000"] {
        assert!(result.contains(expected), "{expected}: {result}");
    }
}

#[test]
fn a_timeout_or_an_error_stops_every_worker() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT g FROM generate_series(1, 5000) g");
    execute(s, "ANALYZE t");
    parallel(s);
    let started = std::time::Instant::now();
    execute(s, "SET statement_timeout = 200");
    assert_eq!(sqlstate(s, "SELECT count(*) FROM t x, t y, t z WHERE x.a + y.a + z.a < 0"), "57014");
    execute(s, "SET statement_timeout = 0");
    assert_eq!(sqlstate(s, "SELECT count(*) FROM t x, t y WHERE 1 / (x.a - 1 + y.a - 1) = 12345"), "22012");
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
}

#[test]
fn rows_beyond_work_mem_are_gathered_in_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int, pad text)");
    execute(s, "INSERT INTO t SELECT g, repeat('x', 100) FROM generate_series(1, 5000) g");
    execute(s, "ANALYZE t");
    execute(s, "SET work_mem = 64");
    let queries = ["SELECT a, pad FROM t", "SELECT a, pad FROM t ORDER BY a DESC"];
    execute(s, "SET max_parallel_workers_per_gather = 0");
    let serial: Vec<String> = queries.iter().map(|q| text(s, q)).collect();
    parallel(s);
    for (query, expected) in queries.iter().zip(&serial) {
        assert!(text(s, &format!("EXPLAIN (COSTS OFF) {query}")).contains("Gather"), "{query}");
        assert_eq!(&text(s, query), expected, "{query}");
    }
}

#[test]
fn a_worker_runs_an_exception_block() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT g FROM generate_series(1, 5000) g");
    execute(s, "ANALYZE t");
    execute(
        s,
        "CREATE FUNCTION ex(x int) RETURNS int LANGUAGE plpgsql PARALLEL SAFE AS \
         'BEGIN RETURN 10 / (x % 100); EXCEPTION WHEN division_by_zero THEN RETURN 0; END'",
    );
    parallel(s);
    assert!(text(s, "EXPLAIN (COSTS OFF) SELECT sum(ex(a)) FROM t").contains("Gather"));
    assert_eq!(text(s, "SELECT sum(ex(a)) FROM t"), "[[Int8(1350)]]");
}

#[test]
fn a_function_behind_an_operator_or_a_domain_keeps_the_plan_serial() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT g FROM generate_series(1, 5000) g");
    execute(s, "ANALYZE t");
    execute(s, "CREATE SEQUENCE sq");
    execute(s, "CREATE FUNCTION opf(int, int) RETURNS bool LANGUAGE plpgsql AS 'BEGIN PERFORM nextval(''sq''); RETURN $1 > $2; END'");
    execute(s, "CREATE OPERATOR >>> (LEFTARG = int, RIGHTARG = int, FUNCTION = opf)");
    execute(s, "CREATE DOMAIN d2 AS int CHECK (VALUE >>> 0)");
    parallel(s);
    let query = "SELECT count(*) FROM t WHERE a >>> 4990";
    assert!(!text(s, &format!("EXPLAIN (COSTS OFF) {query}")).contains("Gather"));
    assert_eq!(text(s, query), "[[Int8(10)]]");
    // PostgreSQL holds a coercion to a domain restricted: the scan below it may still be shared out.
    let query = "SELECT count(a::d2) FROM t";
    let plan = text(s, &format!("EXPLAIN (COSTS OFF) {query}"));
    assert!(plan.contains("Gather") && !plan.contains("Partial Aggregate"), "{plan}");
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
