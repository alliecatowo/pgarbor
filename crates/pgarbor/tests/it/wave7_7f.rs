//! Targeted tests for PG 18.7 Wave 7 Lane 7F: `aggregates`, `union`, `groupingsets`, and `with`.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn setup_int8_tbl(s: &mut Session) {
    execute(s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(
        s,
        "INSERT INTO int8_tbl VALUES
            (123, 456),
            (123, 4567890123456789),
            (4567890123456789, 123),
            (4567890123456789, 4567890123456789),
            (4567890123456789, -4567890123456789)",
    );
    execute(s, "VACUUM int8_tbl");
}

#[test]
fn array_agg_of_anonymous_record_skips_partial_aggregate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pagg_test (x int, y int)");
    execute(&mut s, "INSERT INTO pagg_test SELECT i % 20, i % 10 FROM generate_series(1, 5000) i");
    execute(&mut s, "ANALYZE pagg_test");
    execute(&mut s, "SET parallel_setup_cost = 0");
    execute(&mut s, "SET parallel_tuple_cost = 0");
    execute(&mut s, "SET min_parallel_table_scan_size = 0");
    execute(&mut s, "SET max_parallel_workers_per_gather = 2");

    let sql = "SELECT array_dims(array_agg(s)) FROM (SELECT * FROM pagg_test) s";
    assert_eq!(
        plan(&mut s, sql),
        [
            "Aggregate",
            "->  Gather",
            "Workers Planned: 2",
            "->  Parallel Seq Scan on pagg_test",
        ]
    );
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Text("[1:5000]".to_string())]]);
}

#[test]
fn union_all_distinct_arms_keep_select_subquery_scan_under_merge_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_int8_tbl(&mut s);

    let filtered = "SELECT DISTINCT q1
        FROM (SELECT DISTINCT * FROM int8_tbl i81
              UNION ALL
              SELECT DISTINCT * FROM int8_tbl i82) ss
        WHERE -q1 = q2";
    assert_eq!(
        plan(&mut s, filtered),
        [
            "Unique",
            "->  Merge Append",
            "Sort Key: \"*SELECT* 1\".q1",
            "->  Subquery Scan on \"*SELECT* 1\"",
            "->  Unique",
            "->  Sort",
            "Sort Key: i81.q1, i81.q2",
            "->  Seq Scan on int8_tbl i81",
            "Filter: ((- q1) = q2)",
            "->  Subquery Scan on \"*SELECT* 2\"",
            "->  Unique",
            "->  Sort",
            "Sort Key: i82.q1, i82.q2",
            "->  Seq Scan on int8_tbl i82",
            "Filter: ((- q1) = q2)",
        ]
    );
    assert_eq!(rows(&mut s, filtered), vec![vec![Datum::Int8(4567890123456789)]]);

    let all_cols = plan(
        &mut s,
        "SELECT * FROM (SELECT DISTINCT * FROM int8_tbl i81 UNION ALL SELECT DISTINCT * FROM int8_tbl i82) ss",
    );
    assert!(
        !all_cols.iter().any(|l| l.contains("Subquery Scan")),
        "trivial Subquery Scan must be elided when all columns pass through: {all_cols:?}"
    );
}

#[test]
fn grouping_sets_keep_literal_constant_sort_and_mixed_agg() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_int8_tbl(&mut s);

    execute(&mut s, "SET enable_hashagg = off");
    let got_gs = plan(
        &mut s,
        "SELECT * FROM (
            SELECT 1 AS x, q1, sum(q2)
            FROM int8_tbl i1
            GROUP BY GROUPING SETS(1, 2)
        ) ss
        WHERE x = 1 AND q1 = 123",
    );
    assert!(
        got_gs.windows(2).any(|w| w[0] == "->  Sort" && w[1] == "Sort Key: (1)"),
        "expected Sort Key on literal grouping-set key (1): {got_gs:?}"
    );
    assert!(rows(
        &mut s,
        "SELECT * FROM (
            SELECT 1 AS x, q1, sum(q2)
            FROM int8_tbl i1
            GROUP BY GROUPING SETS(1, 2)
        ) ss
        WHERE x = 1 AND q1 = 123",
    )
    .is_empty());

    execute(&mut s, "SET enable_hashagg = on");
    let got_rollup = plan(
        &mut s,
        "SELECT 1 AS one GROUP BY ROLLUP(one) ORDER BY one NULLS FIRST",
    );
    assert!(
        got_rollup.iter().any(|l| l == "->  MixedAggregate"),
        "expected MixedAggregate for ROLLUP(1) with hashagg enabled: {got_rollup:?}"
    );
    assert_eq!(
        rows(&mut s, "SELECT 1 AS one GROUP BY ROLLUP(one) ORDER BY one NULLS FIRST"),
        vec![vec![Datum::Null], vec![Datum::Int4(1)]]
    );
}
