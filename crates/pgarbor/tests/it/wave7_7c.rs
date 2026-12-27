//! Targeted regression tests for Wave 7C (`rowtypes`, `select_distinct`, `rowtypes_alter`,
//! `collate.icu.utf8`, `join_hash`, and `aggregates` line 2312 `PARTIAL` leak).
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => Some(line),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn rowtypes_dummy_result_over_inlined_cte_prints_cte_qualifier() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH cte(c) AS MATERIALIZED (SELECT ROW(1, 2)),
              cte2(c) AS (SELECT * FROM cte)
         SELECT (c).f1 FROM cte2 AS t
         WHERE false",
    );
    assert!(plan.contains("Output: (cte.c).f1"), "expected (cte.c).f1:\n{plan}");
    assert!(!plan.contains("Output: (t.c).f1"), "unexpected (t.c).f1:\n{plan}");
}

#[test]
fn select_distinct_prefers_narrower_tenk1_hundred_index() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE tenk1 (unique1 int4, unique2 int4, hundred int4, thousand int4, tenthous int4, pad text)",
        "INSERT INTO tenk1 SELECT i, i, i % 100, i % 1000, i % 10000, repeat('x', 200) FROM generate_series(0, 9999) i",
        "VACUUM ANALYZE tenk1",
        "CREATE INDEX tenk1_unique1 ON tenk1 USING btree(unique1 int4_ops)",
        "CREATE INDEX tenk1_unique2 ON tenk1 USING btree(unique2 int4_ops)",
        "CREATE INDEX tenk1_hundred ON tenk1 USING btree(hundred int4_ops)",
        "CREATE INDEX tenk1_thous_tenthous ON tenk1 (thousand, tenthous)",
        "CREATE OR REPLACE FUNCTION distinct_func(a INT) RETURNS INT AS $$ BEGIN RETURN a; END; $$ LANGUAGE plpgsql PARALLEL UNSAFE",
    ] {
        execute(&mut s, sql);
    }
    let plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT distinct_func(1) FROM tenk1");
    assert!(
        plan.contains("Index Only Scan using tenk1_hundred on tenk1"),
        "expected tenk1_hundred:\n{plan}"
    );
}

#[test]
fn rowtypes_alter_plpgsql_context_lines_match_pg18() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");

    // RETURN NEXT of variable: fails at line 5 at assignment.
    execute(&mut s, "CREATE TYPE rta_type AS (a int, b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_func() RETURNS SETOF rta_type LANGUAGE plpgsql AS $$
DECLARE
  v rta_type;
BEGIN
  v := ROW(1, '\\x4649584d45'::bytea)::rta_type;
  RETURN NEXT v;
END;
$$",
    );
    execute(&mut s, "SELECT b FROM rta_func()");
    execute(&mut s, "ALTER TYPE rta_type ALTER ATTRIBUTE b TYPE text");
    let err = s.simple_query("SELECT b FROM rta_func()").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(
        err.context.as_deref(),
        Some("PL/pgSQL function rta_func() line 5 at assignment")
    );
    execute(&mut s, "DROP FUNCTION rta_func()");
    execute(&mut s, "DROP TYPE rta_type");

    // RETURN NEXT of expression: fails at line 3 at RETURN NEXT.
    execute(&mut s, "CREATE TYPE rta_type AS (a int, b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_func() RETURNS SETOF rta_type LANGUAGE plpgsql AS $$
BEGIN
  RETURN NEXT ROW(1, '\\x4649584d45'::bytea)::rta_type;
END;
$$",
    );
    execute(&mut s, "SELECT b FROM rta_func()");
    execute(&mut s, "ALTER TYPE rta_type ALTER ATTRIBUTE b TYPE text");
    let err = s.simple_query("SELECT b FROM rta_func()").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(
        err.context.as_deref(),
        Some("PL/pgSQL function rta_func() line 3 at RETURN NEXT")
    );
    execute(&mut s, "DROP FUNCTION rta_func()");
    execute(&mut s, "DROP TYPE rta_type");

    // Trigger returning record variable: fails at line 5 at assignment.
    execute(&mut s, "CREATE TABLE rta_tab (a int, b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_trig() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  v rta_tab;
BEGIN
  v := ROW(1, '\\x4649584d45'::bytea)::rta_tab;
  RETURN v;
END;
$$",
    );
    execute(
        &mut s,
        "CREATE TRIGGER rta_trig BEFORE INSERT ON rta_tab FOR EACH ROW EXECUTE FUNCTION rta_trig()",
    );
    execute(&mut s, "INSERT INTO rta_tab VALUES (0, NULL)");
    execute(&mut s, "ALTER TABLE rta_tab ALTER COLUMN b TYPE text");
    let err = s.simple_query("INSERT INTO rta_tab VALUES (0, NULL)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(
        err.context.as_deref(),
        Some("PL/pgSQL function rta_trig() line 5 at assignment")
    );
    execute(&mut s, "DROP TABLE rta_tab");
    execute(&mut s, "DROP FUNCTION rta_trig()");

    // FOR loop over SETOF record after COMMIT AND CHAIN + ALTER TABLE: fails at line 8 at RAISE.
    execute(&mut s, "CREATE TABLE rta_tab (a int, b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_rows() RETURNS SETOF record LANGUAGE sql AS $$
           SELECT '(1,\\\\x4649584d45)'::rta_tab FROM generate_series(1, 3);
         $$",
    );
    let err = s
        .simple_query(
            "DO $$
DECLARE
  v rta_tab;
  r record;
BEGIN
  FOR r IN SELECT rta_rows() AS c LOOP
    v := r.c;
    RAISE NOTICE 'v: %', v;
    COMMIT AND CHAIN;
    ALTER TABLE rta_tab ALTER COLUMN b TYPE text;
  END LOOP;
END;
$$",
        )
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(
        err.context.as_deref(),
        Some("PL/pgSQL function inline_code_block line 8 at RAISE")
    );
}

#[test]
fn collate_icu_preserves_text_cast_in_sort_key_and_index_cond() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE COLLATION case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
        "CREATE COLLATION case_sensitive (provider = icu, locale = 'und-u-ks-level3', deterministic = true)",
        "CREATE TABLE test3cs (x text COLLATE case_sensitive)",
        "CREATE TABLE test1ci (x text COLLATE case_insensitive)",
        "INSERT INTO test3cs VALUES ('abc'), ('ABC'), ('def'), ('ghi')",
        "INSERT INTO test1ci VALUES ('abc'), ('def'), ('ghi')",
        "CREATE INDEX test1ci_x_idx ON test1ci (x)",
        "CREATE INDEX test3cs_x_idx ON test3cs (x)",
        "BEGIN",
        "SET LOCAL enable_seqscan TO off",
        "SET LOCAL enable_material TO off",
        "SET LOCAL enable_hashjoin TO off",
        "SET LOCAL enable_mergejoin TO off",
        "SET LOCAL enable_hashagg TO off",
    ] {
        execute(&mut s, sql);
    }
    let sort_plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM test1ci WHERE x COLLATE case_insensitive IN (SELECT x FROM test3cs)",
    );
    assert!(
        sort_plan.contains("Sort Key: ((test3cs.x)::text) COLLATE case_insensitive"),
        "missing cast in Sort Key:\n{sort_plan}"
    );
    assert!(
        sort_plan.contains("Index Cond: (x = (test3cs.x)::text)"),
        "missing cast in Index Cond:\n{sort_plan}"
    );
    execute(&mut s, "SET LOCAL enable_hashagg TO on");
    execute(&mut s, "SET LOCAL enable_sort TO off");
    let hash_plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT count(*) FROM test1ci WHERE x COLLATE case_insensitive IN (SELECT x FROM test3cs)",
    );
    assert!(
        hash_plan.contains("Group Key: (test3cs.x)::text"),
        "missing cast in Group Key:\n{hash_plan}"
    );
    assert!(
        hash_plan.contains("Index Cond: (x = (test3cs.x)::text)"),
        "missing cast in Index Cond:\n{hash_plan}"
    );
    execute(&mut s, "ROLLBACK");
}

#[test]
fn join_hash_orders_scan_and_hash_output_with_tableoid() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE hjtest_1 (a text, b int, id int, c bool)",
        "CREATE TABLE hjtest_2 (a bool, id int, b text, c int)",
        "INSERT INTO hjtest_1(a, b, id, c) VALUES ('text', 2, 1, false)",
        "INSERT INTO hjtest_2(a, id, b, c) VALUES (true, 1, 'another', 2)",
        "BEGIN",
        "SET LOCAL enable_mergejoin = off",
        "SET LOCAL enable_nestloop = off",
    ] {
        execute(&mut s, sql);
    }
    let q1 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF, VERBOSE)
         SELECT hjtest_1.a a1, hjtest_2.a a2, hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2
         FROM hjtest_1, hjtest_2
         WHERE hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1)
           AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c * 5)
           AND (SELECT hjtest_1.b * 5) < 50
           AND (SELECT hjtest_2.c * 5) < 55
           AND hjtest_1.a <> hjtest_2.b",
    );
    assert!(
        q1.contains("Output: hjtest_1.a, hjtest_1.tableoid, hjtest_1.id, hjtest_1.b"),
        "wrong hjtest_1 Output order:\n{q1}"
    );
    assert_eq!(
        q1.matches("Output: hjtest_2.a, hjtest_2.tableoid, hjtest_2.id, hjtest_2.c, hjtest_2.b").count(),
        2,
        "wrong hjtest_2 Output order:\n{q1}"
    );
    let q2 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF, VERBOSE)
         SELECT hjtest_1.a a1, hjtest_2.a a2, hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2
         FROM hjtest_2, hjtest_1
         WHERE hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1)
           AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c * 5)
           AND (SELECT hjtest_1.b * 5) < 50
           AND (SELECT hjtest_2.c * 5) < 55
           AND hjtest_1.a <> hjtest_2.b",
    );
    assert!(
        q2.contains("Output: hjtest_2.a, hjtest_2.tableoid, hjtest_2.id, hjtest_2.c, hjtest_2.b"),
        "wrong hjtest_2 Output order:\n{q2}"
    );
    assert_eq!(
        q2.matches("Output: hjtest_1.a, hjtest_1.tableoid, hjtest_1.id, hjtest_1.b").count(),
        2,
        "wrong hjtest_1 Output order:\n{q2}"
    );
    execute(&mut s, "ROLLBACK");
}

#[test]
fn aggregates_project_set_over_finalize_hash_agg_omits_partial_in_sort_key() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE pagg_test (x int, y int)",
        "INSERT INTO pagg_test SELECT (CASE x % 4 WHEN 1 THEN NULL ELSE x END), x % 10 FROM generate_series(1, 5000) x",
        "SET parallel_setup_cost TO 0",
        "SET parallel_tuple_cost TO 0",
        "SET parallel_leader_participation TO 0",
        "SET min_parallel_table_scan_size = 0",
        "SET bytea_output = 'escape'",
        "SET max_parallel_workers_per_gather = 2",
        "CREATE VIEW v_pagg_test AS
         SELECT y,
                min(t) AS tmin, max(t) AS tmax, count(distinct t) AS tndistinct,
                min(b) AS bmin, max(b) AS bmax, count(distinct b) AS bndistinct,
                min(a) AS amin, max(a) AS amax, count(distinct a) AS andistinct,
                min(aa) AS aamin, max(aa) AS aamax, count(distinct aa) AS aandistinct
         FROM (
           SELECT y,
                  unnest(regexp_split_to_array(a1.t, ','))::int AS t,
                  unnest(regexp_split_to_array(a1.b::text, ',')) AS b,
                  unnest(a1.a) AS a,
                  unnest(a1.aa) AS aa
           FROM (
             SELECT y,
                    string_agg(x::text, ',') AS t,
                    string_agg(x::text::bytea, ',') AS b,
                    array_agg(x) AS a,
                    array_agg(ARRAY[x]) AS aa
             FROM pagg_test GROUP BY y
           ) a1
         ) a2
         GROUP BY y",
    ] {
        execute(&mut s, sql);
    }
    let plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM v_pagg_test ORDER BY y");
    assert!(plan.contains("Finalize HashAggregate"), "expected Finalize HashAggregate:\n{plan}");
    assert!(
        plan.contains("Sort Key: pagg_test.y, (((unnest(regexp_split_to_array((string_agg((pagg_test.x)::text, ','::text)), ','::text))))::integer)"),
        "expected clean Sort Key:\n{plan}"
    );
    assert!(!plan.contains("PARTIAL "), "PARTIAL leaked into plan:\n{plan}");
}
