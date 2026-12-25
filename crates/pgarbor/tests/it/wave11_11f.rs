//! Wave 11F integration tests: minmax `UNION ALL` + `Result -> Merge Append`, `Subquery Scan`
//! retention over `LockRows` / non-merged lateral outer refs, `Hash Semi Join` over `LIMIT`
//! subquery, `Hash Right Semi Join` lateral subquery pull-up, and `Merge Left Join` inner
//! `Materialize` for `Subquery Scan`.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn minmax_result_above_merge_append_for_inherited_table() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE matest0 (id serial PRIMARY KEY, name text)");
    execute(&mut s, "CREATE TABLE matest1 (id integer PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE TABLE matest2 (id integer PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE TABLE matest3 (id integer PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE INDEX matest0i ON matest0 ((1-id))");
    execute(&mut s, "CREATE INDEX matest1i ON matest1 ((1-id))");
    execute(&mut s, "CREATE INDEX matest3i ON matest3 ((1-id))");
    execute(&mut s, "INSERT INTO matest1 (name) VALUES ('Test 1'), ('Test 2')");
    execute(&mut s, "INSERT INTO matest2 (name) VALUES ('Test 3'), ('Test 4')");
    execute(&mut s, "INSERT INTO matest3 (name) VALUES ('Test 5'), ('Test 6')");
    execute(&mut s, "SET enable_seqscan = off");
    execute(&mut s, "SET enable_parallel_append = off");
    let plan = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT min(1-id) FROM matest0");
    assert!(plan.contains("->  Result\n"), "expected Result above Merge Append:\n{plan}");
    assert!(plan.contains("->  Merge Append\n"), "expected Merge Append:\n{plan}");
    assert_eq!(rows(&mut s, "SELECT min(1-id) FROM matest0"), vec![vec![Datum::Int4(-5)]]);
}

#[test]
fn minmax_union_all_subquery_uses_merge_append_initplan() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ma_u (unique1 int4, unique2 int4)");
    execute(&mut s, "INSERT INTO ma_u SELECT i, 1000 - i FROM generate_series(0, 1000) i");
    execute(&mut s, "CREATE UNIQUE INDEX ma_u_unique1 ON ma_u (unique1)");
    execute(&mut s, "CREATE UNIQUE INDEX ma_u_unique2 ON ma_u (unique2)");
    execute(&mut s, "ANALYZE ma_u");
    let q1 = "EXPLAIN (COSTS OFF) SELECT min(x) FROM (SELECT unique1 AS x FROM ma_u a UNION ALL SELECT unique2 AS x FROM ma_u b) s";
    let p1 = explain_lines(&mut s, q1);
    let expected = [
        "Result",
        "  InitPlan 1",
        "    ->  Limit",
        "          ->  Merge Append",
        "                Sort Key: a.unique1",
        "                ->  Index Only Scan using ma_u_unique1 on ma_u a",
        "                      Index Cond: (unique1 IS NOT NULL)",
        "                ->  Index Only Scan using ma_u_unique2 on ma_u b",
        "                      Index Cond: (unique2 IS NOT NULL)",
    ]
    .join("\n");
    assert_eq!(p1, expected);
    assert_eq!(
        rows(&mut s, "SELECT min(x) FROM (SELECT unique1 AS x FROM ma_u a UNION ALL SELECT unique2 AS x FROM ma_u b) s"),
        vec![vec![Datum::Int4(0)]]
    );
    let q2 = "EXPLAIN (COSTS OFF) SELECT min(y) FROM (SELECT unique1 AS x, unique1 AS y FROM ma_u a UNION ALL SELECT unique2 AS x, unique2 AS y FROM ma_u b) s";
    let p2 = explain_lines(&mut s, q2);
    assert_eq!(p2, expected);
}

#[test]
fn subquery_scan_kept_above_lock_rows() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE subselect_tbl (f1 int4, f2 int4, f3 float8)");
    execute(&mut s, "INSERT INTO subselect_tbl VALUES (1,2,3),(2,3,4)");
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) WITH x AS (SELECT * FROM (SELECT f1 FROM subselect_tbl FOR UPDATE) ss) SELECT * FROM x WHERE f1 = 1",
    );
    let expected = [
        "CTE Scan on x",
        "  Output: x.f1",
        "  Filter: (x.f1 = 1)",
        "  CTE x",
        "    ->  Subquery Scan on ss",
        "          Output: ss.f1",
        "          ->  LockRows",
        "                Output: subselect_tbl.f1, subselect_tbl.ctid",
        "                ->  Seq Scan on public.subselect_tbl",
        "                      Output: subselect_tbl.f1, subselect_tbl.ctid",
    ]
    .join("\n");
    assert_eq!(plan, expected);
}

#[test]
fn lateral_subquery_with_in_sublink_uses_hash_right_semi_join() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE tbl_rs (a int, b int)");
    execute(&mut s, "INSERT INTO tbl_rs SELECT i, i FROM generate_series(1, 10) i");
    execute(&mut s, "ANALYZE tbl_rs");
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM tbl_rs t1 JOIN LATERAL (SELECT * FROM tbl_rs t2 WHERE t2.a IN (SELECT t1.a+t3.a FROM tbl_rs t3) AND t2.a < 5) ON true",
    );
    let expected = [
        "Nested Loop",
        "  ->  Seq Scan on tbl_rs t1",
        "  ->  Hash Right Semi Join",
        "        Hash Cond: ((t1.a + t3.a) = t2.a)",
        "        ->  Seq Scan on tbl_rs t3",
        "        ->  Hash",
        "              ->  Seq Scan on tbl_rs t2",
        "                    Filter: (a < 5)",
    ]
    .join("\n");
    assert_eq!(plan, expected);
}

#[test]
fn hash_semi_join_beats_unique_inner_over_limit_subquery() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sp_tenk (two int4, stringu1 text)");
    execute(&mut s, "INSERT INTO sp_tenk SELECT i % 2, CASE WHEN i % 500 = 0 THEN 'MAAAA' ELSE 'BBBB' END FROM generate_series(1, 10000) i");
    execute(&mut s, "ANALYZE sp_tenk");
    execute(&mut s, "SET parallel_setup_cost = 0");
    execute(&mut s, "SET parallel_tuple_cost = 0");
    execute(&mut s, "SET min_parallel_table_scan_size = 0");
    execute(&mut s, "SET max_parallel_workers_per_gather = 4");
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sp_tenk a WHERE two IN (SELECT two FROM sp_tenk b WHERE stringu1 LIKE '%AAAA' LIMIT 3)",
    );
    assert!(plan.starts_with("Hash Semi Join\n"), "expected Hash Semi Join:\n{plan}");
    assert!(!plan.contains("HashAggregate"), "unexpected HashAggregate:\n{plan}");
}

#[test]
fn merge_left_join_materializes_subquery_scan_inner() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE mj_t (unique2 int4, hundred int4, thousand int4, twothousand int4, fivethous int4)");
    execute(&mut s, "INSERT INTO mj_t SELECT i, i % 100, i % 1000, i % 2000, i % 5000 FROM generate_series(0, 999) i");
    execute(&mut s, "CREATE UNIQUE INDEX mj_t_unique2 ON mj_t (unique2)");
    execute(&mut s, "ANALYZE mj_t");
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_nestloop = off");
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM (SELECT * FROM mj_t x ORDER BY x.thousand, x.twothousand, x.fivethous) x LEFT JOIN (SELECT * FROM mj_t y ORDER BY y.unique2) y ON x.thousand = y.unique2 AND x.twothousand = y.hundred AND x.fivethous = y.unique2",
    );
    assert!(plan.contains("->  Materialize\n"), "expected Materialize above subquery Index Scan:\n{plan}");
}

#[test]
fn non_merged_lateral_subquery_scan_is_retained() {
    let db = Database::in_memory().expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE lat_t1 (unique1 int4, two int4)");
    execute(&mut s, "CREATE TABLE lat_t2 (unique1 int4, two int4)");
    execute(&mut s, "INSERT INTO lat_t1 SELECT i, i % 2 FROM generate_series(1, 100) i");
    execute(&mut s, "INSERT INTO lat_t2 SELECT i, i % 2 FROM generate_series(1, 100) i");
    execute(&mut s, "ANALYZE lat_t1");
    execute(&mut s, "ANALYZE lat_t2");
    execute(&mut s, "ALTER TABLE lat_t2 SET (parallel_workers = 0)");
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM lat_t1 t1 LEFT JOIN LATERAL (SELECT t1.unique1 AS x, * FROM lat_t2 t2 ORDER BY 1) t2 ON true WHERE t1.two > t2.two",
    );
    assert!(plan.contains("->  Subquery Scan on t2\n"), "expected Subquery Scan on t2:\n{plan}");
    assert!(plan.contains("Filter: (t1.two > t2.two)\n"), "expected lateral filter on Subquery Scan:\n{plan}");
    assert!(plan.contains("->  Seq Scan on lat_t2 t2_1"), "expected inner alias t2_1:\n{plan}");
}
