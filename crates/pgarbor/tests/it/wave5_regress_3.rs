//! Targeted integration tests for Wave 5E (`select_distinct`, `stats`, `rowtypes`).
use crate::support;
use pgarbor::Database;
use support::{execute, query, seen, session};

fn explain(s: &mut pgarbor::Session<'_>, sql: &str) -> String {
    query(s, sql)
        .rows
        .into_iter()
        .map(|r| r[0].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn stats_pg_shdescription_tracked_and_reset() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "BEGIN");
    execute(s, "COMMENT ON DATABASE postgres IS 'This is a test comment'");
    execute(s, "SELECT pg_stat_force_next_flush()");
    execute(s, "COMMIT");
    assert_eq!(
        seen(s, "SELECT (n_tup_ins + n_tup_upd) > 0 AS has_data FROM pg_stat_all_tables WHERE relid = 'pg_shdescription'::regclass"),
        "t"
    );
    execute(s, "SELECT pg_stat_reset_single_table_counters('pg_shdescription'::regclass)");
    assert_eq!(
        seen(s, "SELECT (n_tup_ins + n_tup_upd) > 0 AS has_data FROM pg_stat_all_tables WHERE relid = 'pg_shdescription'::regclass"),
        "f"
    );
}

#[test]
fn stats_table_fillfactor_row_estimate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE table_fillfactor (n char(1000)) WITH (fillfactor=10, autovacuum_enabled=off)");
    execute(s, "INSERT INTO table_fillfactor SELECT 'x' FROM generate_series(1, 1000)");
    let plan = explain(s, "EXPLAIN SELECT * FROM table_fillfactor");
    assert!(plan.contains("rows=1000"), "expected rows=1000 in plan:\n{plan}");
}

#[test]
fn stats_pg_stat_io_temp_relation_real_counters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("io.pga");
    let db = Database::create(&path, pgarbor::OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    let before = query(
        s,
        "SELECT coalesce(sum(reads),0), coalesce(sum(writes),0), coalesce(sum(extends),0), coalesce(sum(evictions),0) \
         FROM pg_stat_io WHERE context = 'normal' AND object = 'temp relation'",
    );
    let b = &before.rows[0];
    let (br, bw, be) = (
        b[0].as_i64().unwrap_or(0),
        b[1].as_i64().unwrap_or(0),
        b[2].as_i64().unwrap_or(0),
    );
    execute(s, "BEGIN");
    execute(s, "CREATE TEMPORARY TABLE test_io_local(a int, b text)");
    execute(s, "INSERT INTO test_io_local SELECT generate_series(1, 5000), repeat('a', 200)");
    execute(s, "COMMIT");
    execute(s, "SELECT count(*) FROM test_io_local");
    execute(s, "SELECT pg_stat_force_next_flush()");
    let after = query(
        s,
        "SELECT coalesce(sum(reads),0), coalesce(sum(writes),0), coalesce(sum(extends),0), \
                coalesce(sum(write_bytes),0)::int8, coalesce(sum(extend_bytes),0)::int8 \
         FROM pg_stat_io WHERE context = 'normal' AND object = 'temp relation'",
    );
    let a = &after.rows[0];
    let writes = a[1].as_i64().unwrap_or(0);
    let extends = a[2].as_i64().unwrap_or(0);
    assert!(writes > bw, "expected real temp writes to increase: {before:?} -> {after:?}");
    assert!(extends > be, "expected real temp extends to increase: {before:?} -> {after:?}");
    assert_eq!(a[3].as_i64().unwrap_or(0), writes * 8192);
    assert_eq!(a[4].as_i64().unwrap_or(0), extends * 8192);
    assert!(a[0].as_i64().unwrap_or(0) >= br, "expected temp reads >= before: {before:?} -> {after:?}");
    // No fake checkpointer PID in pg_stat_activity.
    let cp = query(s, "SELECT pid FROM pg_stat_activity WHERE backend_type = 'checkpointer'");
    assert!(cp.rows.is_empty(), "must not fabricate a checkpointer PID");
    // Backend IO matches real counters for our own PID.
    let bio = query(
        s,
        "SELECT writes, extends FROM pg_stat_get_backend_io(pg_backend_pid()) \
         WHERE context = 'normal' AND object = 'temp relation'",
    );
    assert_eq!(bio.rows.len(), 1);
    assert!(bio.rows[0][0].as_i64().unwrap_or(0) > 0);
}

#[cfg(feature = "regress-library")]
#[test]
fn rowtypes_expanded_record_typmod_default_flag() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TYPE expanded_comp AS (a int, b text)");
    execute(s, "CREATE FUNCTION expanded_record_info(record) RETURNS text AS 'regress', 'expanded_record_info' LANGUAGE c STRICT");
    assert_eq!(
        seen(s, "SELECT expanded_record_info(ROW(1, 'named')::expanded_comp)"),
        "type expanded_comp, typmod is default: yes, natts 2"
    );
    assert_eq!(
        seen(s, "SELECT expanded_record_info(ROW(2, 'anonymous'))"),
        "type record, typmod is default: no, natts 2"
    );
}

#[test]
fn rowtypes_values_row_is_null_expands() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    let plan = explain(
        s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         SELECT r, r IS NULL AS isnull, r IS NOT NULL AS isnotnull \
         FROM (VALUES (1, row(1, 2)), (1, row(NULL, NULL)), (1, NULL), \
                      (NULL, row(1, 2)), (NULL, row(NULL, NULL)), (NULL, NULL)) r(a, b)",
    );
    assert!(
        plan.contains("IS NOT DISTINCT FROM NULL") && plan.contains("IS DISTINCT FROM NULL"),
        "expected expanded ROW IS [NOT] NULL in plan:\n{plan}"
    );
}

#[test]
fn rowtypes_cte_false_folds_to_result() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    let cte = explain(
        s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         WITH cte(c) AS MATERIALIZED (SELECT row(1, 2)), \
              cte2(c) AS (SELECT * FROM cte) \
         SELECT (c).f1 FROM cte2 AS t WHERE false",
    );
    assert!(cte.contains("Result") && cte.contains("One-Time Filter: false"), "unexpected cte plan:\n{cte}");
    assert!(cte.contains("CTE cte"), "expected CTE cte preserved:\n{cte}");
    assert!(!cte.contains("CTE Scan"), "unexpected CTE Scan:\n{cte}");
}

#[test]
fn select_distinct_parallel_constant_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t_dist(four int, hundred int, x int, y int)");
    execute(s, "INSERT INTO t_dist SELECT i % 4, i % 100, i, i FROM generate_series(1, 10000) i");
    execute(s, "CREATE INDEX t_dist_x_y_idx ON t_dist(x, y)");
    execute(s, "ANALYZE t_dist");

    execute(s, "SET parallel_setup_cost = 0");
    execute(s, "SET parallel_tuple_cost = 0");
    execute(s, "SET min_parallel_table_scan_size = 0");
    execute(s, "SET min_parallel_index_scan_size = 0");
    execute(s, "SET max_parallel_workers_per_gather = 2");

    let const_plan = explain(s, "EXPLAIN (COSTS OFF) SELECT DISTINCT four FROM t_dist WHERE four = 10");
    assert!(
        const_plan.contains("Limit") && const_plan.contains("Gather") && const_plan.contains("Parallel Seq Scan"),
        "expected Limit -> Gather -> Limit -> Parallel Seq Scan:\n{const_plan}"
    );
    assert_eq!(const_plan.matches("Limit").count(), 2, "expected two Limit nodes:\n{const_plan}");
}
