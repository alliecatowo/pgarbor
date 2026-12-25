//! Wave 3B integration tests: native Gather/GatherMerge and partial/final aggregates,
//! unified `make_sort_input_target` and `cost_windowagg`, partitionwise aggregation
//! (including `pagg_tab3`, `pagg_tab_m`, `pagg_tab`, `pagg_tab_para`), and `select_parallel`.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn sqljson_postpones_volatile_agg_wrapper_with_pg_sort_input_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let lines = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) \
         SELECT i % 2 AS g, JSON_ARRAYAGG(i RETURNING text) || random()::text AS ja \
         FROM generate_series(1, 3) i \
         GROUP BY i % 2 \
         ORDER BY count(*)",
    );
    assert!(lines.contains(&"Output: ((i % 2)), (count(*)), (json_agg_strict(i))".to_string()), "{lines:?}");
    assert!(lines.contains(&"Output: ((i % 2)), count(*), json_agg_strict(i)".to_string()), "{lines:?}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT i % 2 AS g, JSON_ARRAYAGG(i RETURNING text) || random()::text AS ja \
             FROM generate_series(1, 3) i GROUP BY i % 2 ORDER BY count(*)",
        )
        .len(),
        2
    );
}

#[test]
fn collate_pagg_tab3_splits_nondeterministic_and_full_matches_c() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE COLLATION case_insensitive (provider = icu, locale = '@colStrength=secondary', deterministic = false); \
         SET max_parallel_workers_per_gather TO 0; \
         SET enable_incremental_sort TO off; \
         SET enable_partitionwise_aggregate TO true; \
         CREATE TABLE pagg_tab3 (a text, c text collate case_insensitive) PARTITION BY LIST(c collate \"C\"); \
         CREATE TABLE pagg_tab3_p1 PARTITION OF pagg_tab3 FOR VALUES IN ('a', 'b'); \
         CREATE TABLE pagg_tab3_p2 PARTITION OF pagg_tab3 FOR VALUES IN ('B', 'A'); \
         INSERT INTO pagg_tab3 SELECT i % 4 + 1, substr('abAB', (i % 4) + 1 , 1) FROM generate_series(0, 19) i; \
         ANALYZE pagg_tab3",
    );
    let partial = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT upper(c collate case_insensitive), count(c) FROM pagg_tab3 \
         GROUP BY c collate case_insensitive ORDER BY 1",
    );
    assert!(partial.contains(&"->  Finalize HashAggregate".to_string()), "{partial:?}");
    assert!(partial.contains(&"->  Partial HashAggregate".to_string()), "{partial:?}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT upper(c collate case_insensitive), count(c) FROM pagg_tab3 \
             GROUP BY c collate case_insensitive ORDER BY 1",
        ),
        vec![
            vec![Datum::Text("A".into()), Datum::Int8(10)],
            vec![Datum::Text("B".into()), Datum::Int8(10)],
        ]
    );

    let full = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT c collate \"C\", count(c) FROM pagg_tab3 GROUP BY c collate \"C\" ORDER BY 1",
    );
    assert!(full.contains(&"->  Append".to_string()), "{full:?}");
    assert!(full.contains(&"->  HashAggregate".to_string()), "{full:?}");
    assert!(!full.iter().any(|l| l.contains("Partial") || l.contains("Finalize")), "{full:?}");
    assert_eq!(
        rows(&mut s, "SELECT c collate \"C\", count(c) FROM pagg_tab3 GROUP BY c collate \"C\" ORDER BY 1").len(),
        4
    );
}

#[test]
fn partition_aggregate_expression_key_and_plain_group() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_aggregate TO true; \
         SET max_parallel_workers_per_gather TO 0; \
         SET enable_incremental_sort TO off; \
         CREATE TABLE pagg_tab_m (a int, b int, c int) PARTITION BY RANGE(a, ((a+b)/2)); \
         CREATE TABLE pagg_tab_m_p1 PARTITION OF pagg_tab_m FOR VALUES FROM (0, 0) TO (12, 12); \
         CREATE TABLE pagg_tab_m_p2 PARTITION OF pagg_tab_m FOR VALUES FROM (12, 12) TO (22, 22); \
         CREATE TABLE pagg_tab_m_p3 PARTITION OF pagg_tab_m FOR VALUES FROM (22, 22) TO (30, 30); \
         INSERT INTO pagg_tab_m SELECT i % 30, i % 40, i % 50 FROM generate_series(0, 2999) i; \
         ANALYZE pagg_tab_m",
    );
    let full_m = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, sum(b), avg(c), count(*) FROM pagg_tab_m \
         GROUP BY a, (a+b)/2 HAVING sum(b) < 50 ORDER BY 1, 2, 3",
    );
    assert!(full_m.contains(&"->  Append".to_string()), "{full_m:?}");
    assert!(full_m.contains(&"->  HashAggregate".to_string()), "{full_m:?}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT a, sum(b), avg(c), count(*) FROM pagg_tab_m \
             GROUP BY a, (a+b)/2 HAVING sum(b) < 50 ORDER BY 1, 2, 3",
        )
        .len(),
        6
    );

    execute(
        &mut s,
        "CREATE TABLE pagg_tab (a int, b int, c text, d int) PARTITION BY LIST(c); \
         CREATE TABLE pagg_tab_p1 PARTITION OF pagg_tab FOR VALUES IN ('0000', '0001', '0002', '0003', '0004'); \
         CREATE TABLE pagg_tab_p2 PARTITION OF pagg_tab FOR VALUES IN ('0005', '0006', '0007', '0008'); \
         CREATE TABLE pagg_tab_p3 PARTITION OF pagg_tab FOR VALUES IN ('0009', '0010', '0011'); \
         INSERT INTO pagg_tab SELECT i % 20, i % 30, to_char(i % 12, 'FM0000'), i % 30 FROM generate_series(0, 2999) i; \
         ANALYZE pagg_tab; \
         SET enable_hashagg TO false",
    );
    let grp = explain_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM pagg_tab WHERE a < 3 GROUP BY a ORDER BY 1");
    assert_eq!(grp[0], "Group", "{grp:?}");
    assert!(!grp.iter().any(|l| l.contains("Partial") || l.contains("Finalize")), "{grp:?}");
    assert_eq!(
        rows(&mut s, "SELECT a FROM pagg_tab WHERE a < 3 GROUP BY a ORDER BY 1"),
        vec![vec![Datum::Int4(0)], vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn select_parallel_native_gather_and_parallel_append_est() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE pagg_tab_para(x int, y int) PARTITION BY RANGE(x); \
         CREATE TABLE pagg_tab_para_p1 PARTITION OF pagg_tab_para FOR VALUES FROM (0) TO (12); \
         CREATE TABLE pagg_tab_para_p2 PARTITION OF pagg_tab_para FOR VALUES FROM (12) TO (22); \
         CREATE TABLE pagg_tab_para_p3 PARTITION OF pagg_tab_para FOR VALUES FROM (22) TO (30); \
         INSERT INTO pagg_tab_para SELECT i % 30, i % 20 FROM generate_series(0, 29999) i; \
         ANALYZE pagg_tab_para; \
         SET max_parallel_workers_per_gather TO 2; \
         SET min_parallel_table_scan_size TO 0; \
         SET parallel_setup_cost TO 10",
    );
    let pa = explain_lines(
        &mut s,
        "EXPLAIN SELECT x, sum(y), avg(y), count(*) FROM pagg_tab_para GROUP BY x HAVING avg(y) < 7 ORDER BY 1, 2, 3",
    );
    let pa_line = pa.iter().find(|l| l.contains("Parallel Append")).expect("Parallel Append");
    assert!(pa_line.contains("rows=12500"), "expected true Parallel Append row estimate, got {pa_line}");

    execute(
        &mut s,
        "CREATE TABLE tenk (unique1 int, hundred int, stringu1 name); \
         INSERT INTO tenk SELECT i, i % 100, 'AAAA' || (i % 10) FROM generate_series(0, 9999) i; \
         CREATE INDEX tenk_hu ON tenk(hundred); \
         ANALYZE tenk; \
         ALTER TABLE tenk SET (parallel_workers = 4); \
         SET parallel_setup_cost = 0; \
         SET parallel_tuple_cost = 0; \
         SET max_parallel_workers_per_gather = 4; \
         CREATE FUNCTION sp_parallel_restricted(int) RETURNS int AS $$BEGIN RETURN $1; END$$ LANGUAGE plpgsql PARALLEL RESTRICTED",
    );
    let restricted = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT sp_parallel_restricted(unique1) FROM tenk WHERE stringu1 = 'GRAAAA'::name ORDER BY 1",
    );
    assert!(restricted.contains(&"Output: unique1".to_string()), "{restricted:?}");
    assert!(restricted.contains(&"Output: sp_parallel_restricted(unique1)".to_string()), "{restricted:?}");

    execute(&mut s, "SET enable_seqscan = off; SET enable_bitmapscan = off; SET random_page_cost = 2; SET enable_material = false");
    let right_join = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT count(unique1) FROM tenk WHERE hundred > 10) ss \
         RIGHT JOIN (VALUES (1),(2),(3)) v(x) ON true",
    );
    assert!(right_join.contains(&"->  Finalize Aggregate".to_string()), "{right_join:?}");
    assert!(right_join.contains(&"->  Partial Aggregate".to_string()), "{right_join:?}");
}

#[test]
fn windowagg_uses_unified_cost_and_executes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE w (p int, o int, v int); INSERT INTO w VALUES (1, 1, 10), (1, 2, 20), (2, 1, 30)");
    let got = rows(&mut s, "SELECT p, o, sum(v) OVER (PARTITION BY p ORDER BY o) FROM w ORDER BY p, o");
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(1), Datum::Int4(1), Datum::Int8(10)],
            vec![Datum::Int4(1), Datum::Int4(2), Datum::Int8(30)],
            vec![Datum::Int4(2), Datum::Int4(1), Datum::Int8(30)],
        ]
    );
}
