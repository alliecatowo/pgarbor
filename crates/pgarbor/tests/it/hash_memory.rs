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

#[test]
fn grouping_sets_and_states_outside_of_the_tuple_count() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE hu(i int, k int, m int, b bigint, n numeric, t text, f float8) WITH (autovacuum_enabled = off);
         INSERT INTO hu SELECT g, g % 100, g % 7, g, g * 1.5, 'v' || g, g FROM generate_series(1, 10000) g;
         SET enable_sort = off",
    )
    .expect("setup");
    for (sql, kilobytes) in [
        ("SELECT k, sum(b) FROM hu GROUP BY k", 32),
        ("SELECT i, sum(b) FROM hu GROUP BY i", 1569),
        // Both have one state.
        ("SELECT i, sum(b), avg(b) FROM hu GROUP BY i", 1569),
        ("SELECT i, max(t) FROM hu GROUP BY i", 1057),
        ("SELECT i, max(t || 'and more') FROM hu GROUP BY i", 1313),
        ("SELECT i, max(repeat('x', 400) || t) FROM hu GROUP BY i", 5921),
        ("SELECT i, max(n) FROM hu GROUP BY i", 1057),
        ("SELECT i, bit_or(b'1010101') FROM hu GROUP BY i", 1057),
        ("SELECT k, array_agg(i) FROM hu GROUP BY k", 280),
        ("SELECT k, array_agg(t) FROM hu GROUP BY k", 536),
        ("SELECT k, string_agg(t, ', ') FROM hu GROUP BY k", 152),
        ("SELECT k, sum(n) FROM hu GROUP BY k", 88),
        ("SELECT i, sum(n) FROM hu GROUP BY i", 3873),
        ("SELECT i, stddev(n) FROM hu GROUP BY i", 4385),
        ("SELECT k, stddev(i) FROM hu GROUP BY k", 32),
        ("SELECT i, sum(n), stddev(n), string_agg(t, ', ') FROM hu WHERE i <= 300 GROUP BY i", 576),
        (
            "SELECT i, any_value(t), min(n), bool_and(i > 1), avg(i), sum(interval '1 day') FROM hu WHERE i <= 2000 GROUP BY i",
            865,
        ),
    ] {
        let plan = explain(&mut s, "COSTS OFF", sql);
        let line = format!("  Batches: 1  Memory Usage: {kilobytes}kB");
        assert!(plan.lines().any(|l| l == line), "{sql}: not {kilobytes}kB\n{plan}");
    }
    // Rows of the same width, counted: the pages of a table nobody counted are still guessed from its column types.
    for sql in [
        "CREATE TABLE ha(i int, k int, m int, b bigint, n numeric, t text, f float8) WITH (autovacuum_enabled = off)",
        "INSERT INTO ha SELECT * FROM hu",
        "ANALYZE ha",
    ] {
        s.simple_query(sql).expect("setup");
    }
    for (sql, kilobytes) in [
        ("SELECT k, m, count(*) FROM ha GROUP BY GROUPING SETS ((k), (m))", 48),
        ("SELECT k, m, sum(i) FROM ha GROUP BY CUBE (k, m)", 97),
    ] {
        let plan = explain(&mut s, "COSTS OFF", sql);
        let line = format!("  Batches: 1  Memory Usage: {kilobytes}kB");
        assert!(plan.lines().any(|l| l == line), "{sql}: not {kilobytes}kB\n{plan}");
    }
    let plan = explain(&mut s, "COSTS OFF", "SELECT k, m, count(*) FROM ha GROUP BY ROLLUP (k, m)");
    let expected = "MixedAggregate (actual rows=801.00 loops=1)
  Hash Key: k, m
  Hash Key: k
  Group Key: ()
  Batches: 1  Memory Usage: 89kB
";
    assert!(plan.starts_with(expected), "{plan}");
}

#[test]
fn a_state_of_unknown_size_drops_the_figure_not_the_query() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE g(k int); INSERT INTO g VALUES (1), (1), (2); SET enable_sort = off").expect("setup");
    let sql = "SELECT k, array_agg(ROW(k, k)) FROM g GROUP BY k";
    assert_eq!(seen(&mut s, "SELECT k, array_agg(ROW(k, k))::text FROM g GROUP BY k ORDER BY k"), "1|{\"(1,1)\",\"(1,1)\"}; 2|{\"(2,2)\"}");
    // PostgreSQL also shows `Batches: 1  Memory Usage: 32kB`.
    let plan = explain(&mut s, "COSTS OFF", sql);
    assert!(plan.starts_with("HashAggregate (actual rows=2.00 loops=1)\n  Group Key: k\n"), "{plan}");
}
