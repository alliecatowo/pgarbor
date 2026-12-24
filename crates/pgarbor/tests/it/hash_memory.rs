//! What `EXPLAIN ANALYZE` shows of a hash table. The numbers are recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn explain(s: &mut Session, options: &str, sql: &str) -> String {
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line) | Datum::Json(line)) => line.to_string(),
        other => format!("{other:?}"),
    };
    let explain = format!("EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF, BUFFERS OFF, {options}) {sql}");
    rows(s, &explain).into_iter().map(text).collect::<Vec<_>>().join("\n")
}

#[test]
fn hashed_grouping_shows_its_memory() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE hh(a int, b int, t text) WITH (autovacuum_enabled = off);
         INSERT INTO hh SELECT g, g % 10, 'v' || g FROM generate_series(1, 5000) g;
         CREATE TABLE un(a int, b int) WITH (autovacuum_enabled = off);
         INSERT INTO un SELECT g, g FROM generate_series(1, 3000) g;
         SET enable_sort = off",
    )
    .expect("setup");
    for (sql, kilobytes) in [
        ("SELECT b, count(*) FROM hh GROUP BY b", 32),
        ("SELECT a, count(*) FROM hh GROUP BY a", 425),
        ("SELECT t, count(*) FROM hh GROUP BY t", 425),
        // The state of `avg` is kept beside the group.
        ("SELECT a, avg(b) FROM hh GROUP BY a", 929),
        ("SELECT a, sum(b::float8), avg(b::float8) FROM hh GROUP BY a", 1185),
        ("SELECT DISTINCT b FROM hh", 32),
        ("SELECT b, count(*) FROM hh WHERE false GROUP BY b", 32),
        // Without statistics the table starts small and grows.
        ("SELECT a, count(*) FROM un GROUP BY a", 233),
        ("SELECT DISTINCT a, b FROM un", 233),
    ] {
        let plan = explain(&mut s, "COSTS OFF", sql);
        assert!(plan.contains(&format!("\n  Batches: 1  Memory Usage: {kilobytes}kB")), "{sql}: {plan}");
    }
    s.simple_query("SET work_mem = '1MB'").expect("set");
    let plan = explain(&mut s, "COSTS OFF", "SELECT a, avg(b) FROM hh GROUP BY a");
    assert!(plan.contains("Memory Usage: 801kB"), "{plan}");
}

#[test]
fn the_memory_stands_between_the_filter_and_its_count() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE hh(a int, b int); INSERT INTO hh SELECT g, g % 10 FROM generate_series(1, 5000) g; ANALYZE hh")
        .expect("setup");
    let sql = "SELECT b, count(*) FROM hh GROUP BY b HAVING count(*) > 600";
    assert_eq!(
        explain(&mut s, "COSTS OFF", sql),
        "HashAggregate (actual rows=0.00 loops=1)
  Group Key: b
  Filter: (count(*) > 600)
  Batches: 1  Memory Usage: 32kB
  Rows Removed by Filter: 10
  ->  Seq Scan on hh (actual rows=5000.00 loops=1)"
    );
    let json = explain(&mut s, "FORMAT JSON", sql);
    let expected = "      \"Filter\": \"(count(*) > 600)\",
      \"Planned Partitions\": 0,
      \"HashAgg Batches\": 1,
      \"Peak Memory Usage\": 32,
      \"Disk Usage\": 0,
      \"Rows Removed by Filter\": 10,
";
    assert!(json.contains(expected), "{json}");
}
