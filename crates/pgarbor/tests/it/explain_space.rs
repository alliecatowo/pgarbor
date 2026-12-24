//! Sort methods, hash tables, kept rows and loops in `EXPLAIN ANALYZE`. Every line is recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

const SETUP: &str = "
    CREATE TABLE es(i int, r int, t text) WITH (autovacuum_enabled = off);
    INSERT INTO es SELECT g, (g * 7919) % 10007, repeat('x', g % 50) FROM generate_series(1, 10000) g;
    CREATE TABLE small(i int, t text) WITH (autovacuum_enabled = off);
    INSERT INTO small SELECT g, 'v' || g FROM generate_series(1, 5) g;
    CREATE TABLE w(i int, p int, q int, t text) WITH (autovacuum_enabled = off);
    INSERT INTO w SELECT g, (g - 1) / 10, (g - 1) / 100, repeat('x', 400) FROM generate_series(1, 2000) g;
    ANALYZE es;
    ANALYZE small;
    ANALYZE w;
";

fn explain(s: &mut Session, format: &str, sql: &str) -> Vec<String> {
    let explain = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF, FORMAT {format}) {sql}");
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line) | Datum::Json(line)) => line,
        other => format!("{other:?}"),
    };
    rows(s, &explain).into_iter().map(text).collect::<Vec<_>>().join("\n").lines().map(str::to_string).collect()
}

/// The plan has these lines, in this order.
fn shows(s: &mut Session, sql: &str, expected: &[&str]) {
    let plan = explain(s, "TEXT", sql);
    let mut lines = plan.iter().map(|l| l.trim());
    for line in expected {
        assert!(lines.any(|l| l == *line), "{sql}: no {line:?} in\n{}", plan.join("\n"));
    }
}

#[test]
fn sorts_show_their_method_and_space() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    for (sql, expected) in [
        ("SELECT * FROM es ORDER BY r", "Sort Method: quicksort  Memory: 903kB"),
        ("SELECT * FROM es WHERE i < 0 ORDER BY r", "Sort Method: quicksort  Memory: 25kB"),
        ("SELECT * FROM es ORDER BY r LIMIT 1000", "Sort Method: top-N heapsort  Memory: 180kB"),
        ("SELECT * FROM es ORDER BY i DESC LIMIT 10", "Sort Method: top-N heapsort  Memory: 26kB"),
        // PostgreSQL gives back memory it did not count, which leaves nothing to report.
        ("SELECT t FROM es ORDER BY t LIMIT 10", "Sort Method: still in progress  Memory: 0kB"),
    ] {
        shows(&mut s, sql, &[expected]);
    }
    s.simple_query("SET work_mem = '64kB'").expect("set");
    for (sql, expected) in [
        ("SELECT * FROM es ORDER BY r", "Sort Method: external merge  Disk: 472kB"),
        ("SELECT t FROM es ORDER BY t", "Sort Method: external merge  Disk: 296kB"),
        ("SELECT r FROM es ORDER BY r", "Sort Method: external merge  Disk: 144kB"),
        ("SELECT * FROM es WHERE i < 3000 ORDER BY r", "Sort Method: external merge  Disk: 152kB"),
    ] {
        shows(&mut s, sql, &[expected]);
    }
    let json = explain(&mut s, "JSON", "SELECT * FROM small ORDER BY i").join("\n");
    let expected = "      \"Sort Key\": [\"i\"],
      \"Sort Method\": \"quicksort\",
      \"Sort Space Used\": 25,
      \"Sort Space Type\": \"Memory\",
      \"Plans\": [";
    assert!(json.contains(expected), "{json}");
}

#[test]
fn the_hash_node_shows_its_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    s.simple_query("SET enable_mergejoin = off; SET enable_nestloop = off").expect("set");
    shows(
        &mut s,
        "SELECT * FROM es a LEFT JOIN (SELECT i, t FROM es WHERE i % 2 = 0) b ON a.i = b.i",
        &[
            "->  Hash (actual rows=5000.00 loops=1)",
            "Buckets: 8192 (originally 1024)  Batches: 1 (originally 1)  Memory Usage: 362kB",
        ],
    );
    // An input that cannot matter any more is not read.
    shows(
        &mut s,
        "SELECT * FROM es a JOIN small b ON a.i = b.i WHERE b.i < 0",
        &[
            "->  Seq Scan on es a (actual rows=1.00 loops=1)",
            "->  Hash (actual rows=0.00 loops=1)",
            "Buckets: 1024  Batches: 1  Memory Usage: 8kB",
        ],
    );
    shows(
        &mut s,
        "SELECT * FROM es a JOIN small b ON a.i = b.i WHERE a.i < 0",
        &["->  Hash (never executed)", "->  Seq Scan on small b (never executed)"],
    );
    s.simple_query("SET work_mem = '64kB'").expect("set");
    shows(
        &mut s,
        "SELECT count(*) FROM es a JOIN es b ON a.i = b.i",
        &["->  Hash (actual rows=10000.00 loops=1)", "Buckets: 4096  Batches: 8  Memory Usage: 75kB"],
    );
    shows(
        &mut s,
        "SELECT count(*) FROM es a LEFT JOIN (SELECT i FROM es WHERE i % 2 = 0) b ON a.i = b.i",
        &["Buckets: 4096 (originally 1024)  Batches: 2 (originally 1)  Memory Usage: 121kB"],
    );
}

#[test]
fn kept_rows_show_their_storage() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    shows(
        &mut s,
        "WITH c AS MATERIALIZED (SELECT * FROM es WHERE i <= 100) SELECT * FROM c",
        &["Storage: Memory  Maximum Storage: 22kB", "->  Seq Scan on es (actual rows=100.00 loops=1)"],
    );
    // A CTE is read no further than needed.
    shows(
        &mut s,
        "WITH c AS MATERIALIZED (SELECT * FROM es) SELECT * FROM c LIMIT 3",
        &[
            "->  Seq Scan on es (actual rows=3.00 loops=1)",
            "->  CTE Scan on c (actual rows=3.00 loops=1)",
            "Storage: Memory  Maximum Storage: 17kB",
        ],
    );
    shows(
        &mut s,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100) SELECT * FROM r",
        &[
            "CTE Scan on r (actual rows=100.00 loops=1)",
            "Storage: Memory  Maximum Storage: 20kB",
            "->  Recursive Union (actual rows=100.00 loops=1)",
            "Storage: Memory  Maximum Storage: 33kB",
            "->  Result (actual rows=1.00 loops=1)",
            "->  WorkTable Scan on r r_1 (actual rows=0.99 loops=100)",
        ],
    );
    // The inner side runs once. Its rows are kept for the other loops.
    shows(
        &mut s,
        "SELECT * FROM small a LEFT JOIN small b ON a.i < b.i",
        &[
            "Rows Removed by Join Filter: 15",
            "->  Seq Scan on small a (actual rows=5.00 loops=1)",
            "->  Materialize (actual rows=5.00 loops=5)",
            "Storage: Memory  Maximum Storage: 17kB",
            "->  Seq Scan on small b (actual rows=5.00 loops=1)",
        ],
    );
    s.simple_query("SET work_mem = '256kB'").expect("set");
    shows(
        &mut s,
        "WITH c AS MATERIALIZED (SELECT * FROM es) SELECT * FROM c",
        &["Storage: Disk  Maximum Storage: 424kB"],
    );
}

#[test]
fn sub_plans_show_the_rows_of_an_average_loop() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    shows(
        &mut s,
        "SELECT i, (SELECT max(b.i) FROM small b WHERE b.i <= a.i) FROM small a",
        &["SubPlan 1", "->  Aggregate (actual rows=1.00 loops=5)", "->  Seq Scan on small b (actual rows=3.00 loops=5)", "Rows Removed by Filter: 2"],
    );
    shows(
        &mut s,
        "SELECT i, (SELECT max(b.i) FROM small b) FROM small a WHERE i > 3",
        &["InitPlan 1", "->  Aggregate (actual rows=1.00 loops=1)", "->  Seq Scan on small b (actual rows=5.00 loops=1)"],
    );
}

#[test]
fn a_window_keeps_the_rows_in_reach() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    for (call, kilobytes) in [
        ("sum(i) OVER (ORDER BY p)", 22),
        ("sum(i) OVER (PARTITION BY q)", 59),
        ("sum(i) OVER (ORDER BY i ROWS BETWEEN 5 PRECEDING AND 7 FOLLOWING)", 23),
        ("sum(i) OVER (ORDER BY p GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING)", 34),
        ("lag(i, 30) OVER (ORDER BY i)", 30),
        ("lead(i, 30) OVER (ORDER BY i)", 30),
        ("lag(i, p) OVER (PARTITION BY q ORDER BY i)", 59),
        ("rank() OVER (ORDER BY p)", 17),
        ("ntile(3) OVER (PARTITION BY q ORDER BY p)", 59),
        ("last_value(i) OVER (ORDER BY i ROWS BETWEEN 40 PRECEDING AND 20 PRECEDING)", 26),
        ("nth_value(i, 25) OVER (ORDER BY p)", 866),
        ("sum(i) OVER (ORDER BY p ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE GROUP)", 876),
        ("sum(i) OVER (ORDER BY p ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING EXCLUDE TIES)", 23),
    ] {
        shows(&mut s, &format!("SELECT t, {call} FROM w"), &[&format!("Storage: Memory  Maximum Storage: {kilobytes}kB")]);
    }
}

#[test]
fn a_window_reads_ahead_to_the_row_a_function_asks_for() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("SET work_mem = '64kB'").expect("set");
    for call in [
        "first_value(g) OVER (ROWS BETWEEN 3000 FOLLOWING AND 3000 FOLLOWING)",
        // The frame does not have the row, which is read all the same.
        "nth_value(g, 3001) OVER (ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING)",
    ] {
        shows(&mut s, &format!("SELECT {call} FROM generate_series(1, 6000) g"), &["Storage: Disk  Maximum Storage: 106kB"]);
    }
}

#[test]
fn each_sub_plan_and_cte_shows_its_own_loops() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    shows(
        &mut s,
        "WITH c AS MATERIALIZED (SELECT i FROM es WHERE i <= 3) \
         SELECT (SELECT count(*) FROM es WHERE i <= 5), (SELECT max(i) FROM es WHERE i <= 7), (SELECT count(*) FROM c)",
        &[
            "Filter: (i <= 3)",
            "Rows Removed by Filter: 9997",
            "Filter: (i <= 5)",
            "Rows Removed by Filter: 9995",
            "Filter: (i <= 7)",
            "Rows Removed by Filter: 9993",
            "->  CTE Scan on c (actual rows=3.00 loops=1)",
        ],
    );
}

#[test]
fn a_table_function_stores_all_its_rows_before_the_first_one() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    for sql in [
        "SELECT * FROM json_table((SELECT jsonb_agg(repeat('a', 100)) FROM es), '$[*]' COLUMNS (v text PATH '$')) LIMIT 1",
        "SELECT * FROM xmltable('/r/a' PASSING (SELECT xmlelement(name r, xmlagg(xmlelement(name a, repeat('a', 100)))) FROM es) \
         COLUMNS v text PATH '.') LIMIT 1",
    ] {
        shows(&mut s, sql, &["Storage: Memory  Maximum Storage: 1379kB"]);
    }
    shows(&mut s, "SELECT * FROM json_table(jsonb '[]', '$[*]' COLUMNS (v text PATH '$'))", &["Storage: Memory  Maximum Storage: 17kB"]);
    // A row that the parent never asks for fails all the same.
    for sql in [
        "SELECT * FROM json_table(jsonb '[\"1\", \"x\"]', '$[*]' COLUMNS (v int PATH '$' ERROR ON ERROR)) LIMIT 1",
        "SELECT * FROM xmltable('/r/a' PASSING (XMLPARSE(DOCUMENT '<r><a>1</a><a>x</a></r>')) COLUMNS v int PATH '.') LIMIT 1",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.message, "invalid input syntax for type integer: \"x\"", "{sql}");
    }
}
