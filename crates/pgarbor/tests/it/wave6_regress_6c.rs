//! Targeted regression tests for Wave 6C (`privileges`, `rowtypes`, `select_distinct`,
//! `merge`, `rowtypes_alter`, `returning`).
use crate::support::{execute, rows, seen, session};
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
fn privileges_checks_view_before_base_table() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE w6c_u3 LOGIN",
        "CREATE ROLE w6c_u4 LOGIN",
        "GRANT CREATE ON SCHEMA public TO w6c_u3",
        "CREATE TABLE atest2 (col1 varchar(10), col2 boolean)",
        "GRANT SELECT ON atest2 TO w6c_u3",
        "SET SESSION AUTHORIZATION w6c_u3",
        "CREATE VIEW atestv2 AS SELECT * FROM atest2",
        "RESET SESSION AUTHORIZATION",
        "REVOKE SELECT ON atest2 FROM w6c_u3",
        "SET SESSION AUTHORIZATION w6c_u4",
    ] {
        execute(&mut s, sql);
    }
    let err = s.simple_query("SELECT * FROM atestv2").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "permission denied for view atestv2");
}

#[test]
fn rowtypes_array_type_subplan_numbering_and_dummy_project_set() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl i8 WHERE i8 IN (ROW(123,456)::int8_tbl, '(4567890123456789,123)')",
    );
    assert!(plan.contains("::int8_tbl[]"), "unexpected plan:\n{plan}");

    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH cte(c) AS MATERIALIZED (SELECT ROW(1, 2)),
              cte2(c) AS (SELECT * FROM cte)
         SELECT * FROM cte2 AS t
         WHERE (SELECT * FROM (SELECT c AS c1) s WHERE (SELECT (c1).f1 > 0)) IS NOT NULL",
    );
    assert!(plan.contains("Filter: ((SubPlan 3) IS NOT NULL)"), "unexpected plan:\n{plan}");
    assert!(plan.contains("One-Time Filter: (InitPlan 2).col1"), "unexpected plan:\n{plan}");

    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT (ss.a).x, (ss.a).n FROM
           (SELECT information_schema._pg_expandarray(ARRAY[1,2]) AS a) ss
         WHERE false",
    );
    assert!(plan.contains("Result\n"), "unexpected plan:\n{plan}");
    assert!(plan.contains("Output: (a).f1, (a).f2"), "unexpected plan:\n{plan}");
    assert!(plan.contains("One-Time Filter: false"), "unexpected plan:\n{plan}");
}

#[test]
fn select_distinct_cost_and_parallel_plans() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE tenk1 (hundred int, thousand int, tenthous int, pad text)",
        "INSERT INTO tenk1 SELECT i % 100, i % 1000, i % 10000, repeat('x', 80) FROM generate_series(0, 9999) i",
        "CREATE INDEX tenk1_hundred ON tenk1 (hundred)",
        "CREATE INDEX tenk1_thous_tenthous ON tenk1 (thousand, tenthous)",
        "VACUUM ANALYZE tenk1",
        "CREATE OR REPLACE FUNCTION distinct_func(a INT) RETURNS INT AS $$ BEGIN RETURN a; END; $$ LANGUAGE plpgsql PARALLEL UNSAFE",
        "SET max_parallel_workers_per_gather = 2",
        "SET min_parallel_table_scan_size = 0",
        "SET parallel_setup_cost = 0",
        "SET parallel_tuple_cost = 0",
    ] {
        execute(&mut s, sql);
    }
    let unsafe_plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT distinct_func(1) FROM tenk1");
    assert!(unsafe_plan.contains("Unique"), "unexpected plan:\n{unsafe_plan}");
    assert!(unsafe_plan.contains("Index Only Scan using tenk1_hundred on tenk1"), "unexpected plan:\n{unsafe_plan}");

    execute(
        &mut s,
        "CREATE OR REPLACE FUNCTION distinct_func(a INT) RETURNS INT AS $$ BEGIN RETURN a; END; $$ LANGUAGE plpgsql PARALLEL SAFE",
    );
    let safe_plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT distinct_func(1) FROM tenk1");
    assert!(safe_plan.contains("Parallel Seq Scan on tenk1"), "unexpected plan:\n{safe_plan}");
    assert!(safe_plan.contains("Gather Merge"), "unexpected plan:\n{safe_plan}");

    for sql in [
        "RESET max_parallel_workers_per_gather",
        "RESET min_parallel_table_scan_size",
        "RESET parallel_setup_cost",
        "RESET parallel_tuple_cost",
        "CREATE TABLE distinct_tbl (x int, y int)",
        "INSERT INTO distinct_tbl SELECT i % 10, i % 10 FROM generate_series(1, 1000) i",
        "CREATE INDEX distinct_tbl_x_y_idx ON distinct_tbl (x, y)",
        "ANALYZE distinct_tbl",
        "SET min_parallel_index_scan_size = 0",
        "SET parallel_setup_cost = 0",
        "SET parallel_tuple_cost = 0",
        "SET max_parallel_workers_per_gather = 2",
    ] {
        execute(&mut s, sql);
    }
    let lim_plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT y, x FROM distinct_tbl LIMIT 10");
    assert!(lim_plan.contains("Workers Planned: 1"), "unexpected plan:\n{lim_plan}");
    assert!(
        lim_plan.contains("Parallel Index Only Scan using distinct_tbl_x_y_idx on distinct_tbl"),
        "unexpected plan:\n{lim_plan}"
    );
}

#[test]
fn merge_subplan_explain_and_partition_tableoid() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE src (a int, b int, c int, d int)",
        "CREATE TABLE tgt (a int, b int, c int, d int)",
        "CREATE TABLE ref (ab int, cd int)",
    ] {
        execute(&mut s, sql);
    }
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         MERGE INTO tgt t
         USING (SELECT *, (SELECT count(*) FROM ref r
                            WHERE r.ab = s.a + s.b
                              AND r.cd = s.c - s.d) cnt
                  FROM src s) s
         ON t.a = s.a AND t.b < s.cnt
         WHEN MATCHED AND t.c > s.cnt THEN
           UPDATE SET (b, c) = (SELECT s.b, s.cnt)",
    );
    assert!(plan.contains("SubPlan 3"), "unexpected plan:\n{plan}");
    assert!(plan.contains("InitPlan 2"), "unexpected plan:\n{plan}");
    assert!(plan.contains("SubPlan 4"), "unexpected plan:\n{plan}");
    assert!(!plan.contains("SubPlan 5"), "unexpected duplicate SubPlan 5:\n{plan}");
    assert!(
        plan.find("SubPlan 3") < plan.find("InitPlan 2"),
        "InitPlan 2 should nest inside SubPlan 3:\n{plan}"
    );

    for sql in [
        "CREATE TABLE pa_target (tid integer, balance float, val text) PARTITION BY LIST (tid)",
        "CREATE TABLE pa_targetp PARTITION OF pa_target FOR VALUES IN (1, 2, 3)",
        "CREATE TABLE pa_source (sid integer, delta float)",
        "INSERT INTO pa_target VALUES (1, 100, 'a'), (2, 200, 'b'), (3, 300, 'c')",
        "INSERT INTO pa_source VALUES (1, 10), (2, 20), (3, 30), (4, 40)",
        "ANALYZE pa_target, pa_source",
    ] {
        execute(&mut s, sql);
    }
    let pa_plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         MERGE INTO pa_target t USING pa_source s ON t.tid = s.sid
           WHEN NOT MATCHED THEN INSERT VALUES (s.sid)",
    );
    assert!(
        pa_plan.contains("Output: t_1.tid, t_1.tableoid, t_1.ctid"),
        "unexpected plan:\n{pa_plan}"
    );
}

#[test]
fn returning_subplan_numbering_and_view_rule_targetlist() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE returning_e1 (k int, c int)",
        "CREATE TABLE returning_e2 (k int, c int)",
    ] {
        execute(&mut s, sql);
    }
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH x AS (UPDATE returning_e2 SET c = c + 1 RETURNING WITH (OLD AS o) o.k)
         UPDATE returning_e1 SET c = c + 1
           RETURNING WITH (OLD AS p, NEW AS q) p.c,
             (SELECT count(*) FROM returning_e2 WHERE returning_e2.c = p.c) AS m,
             (SELECT count(*) FROM returning_e2 WHERE returning_e2.c = q.c) AS m2",
    );
    assert!(plan.contains("Output: p.c, (SubPlan 2), (SubPlan 3)"), "unexpected plan:\n{plan}");

    for sql in [
        "CREATE TEMP TABLE foo (f1 serial, f2 text, f3 int default 42, f4 int8 default 99)",
        "CREATE TEMP TABLE joinme (f2j text, other int)",
        "CREATE TEMP VIEW joinview AS SELECT foo.*, other FROM foo JOIN joinme ON (f2 = f2j)",
        "CREATE RULE joinview_u AS ON UPDATE TO joinview DO INSTEAD
           UPDATE foo SET f1 = new.f1, f3 = new.f3
             FROM joinme WHERE f2 = f2j AND f2 = old.f2
             RETURNING foo.*, other",
    ] {
        execute(&mut s, sql);
    }
    let jv_plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         UPDATE joinview SET f3 = f3 + 1 WHERE f3 = 57
           RETURNING old.*, new.*, *, new.f3 - old.f3 AS delta_f3",
    );
    assert!(!jv_plan.contains("CASE WHEN (old.tableoid IS NULL)"), "unexpected plan:\n{jv_plan}");
}

#[test]
fn rowtypes_alter_cached_plans_domains_and_index_bounds() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    const STALE: &str = "22P07 row type of datum tuple was altered after the datum's creation";

    // Hunk 1: SQL function cached plan constant.
    execute(&mut s, "CREATE TYPE rta_t1 AS (a int, b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_f1() RETURNS text LANGUAGE sql SET search_path = public AS $$SELECT '(1,\\\\x4649584d45)'::rta_t1::text$$",
    );
    assert_eq!(seen(&mut s, "SELECT rta_f1()"), r#"(1,"\\x4649584d45")"#);
    execute(&mut s, "ALTER TYPE rta_t1 ALTER ATTRIBUTE b TYPE text");
    let err = s.simple_query("SELECT rta_f1()").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(err.context.as_deref(), Some("SQL function \"rta_f1\" statement 1"));

    // Hunk 2: PL/pgSQL returning exact composite type omits "while casting return value".
    execute(&mut s, "CREATE TYPE rta_t2 AS (b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_f2() RETURNS rta_t2 LANGUAGE plpgsql AS $$
         DECLARE r rta_t2;
         BEGIN
           SELECT '\\x4649584d45'::bytea INTO r.b;
           ALTER TYPE rta_t2 ALTER ATTRIBUTE b TYPE text;
           RETURN r;
         END; $$",
    );
    let err = s.simple_query("SELECT r, record_send(r) FROM (SELECT rta_f2() AS r OFFSET 0) s").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert!(err.context.is_none(), "unexpected context: {:?}", err.context);

    // Hunk 3: PL/pgSQL trigger returning different composite type omits "during function exit".
    execute(&mut s, "CREATE TABLE rta_tab3 (a int, b bytea)");
    execute(&mut s, "CREATE TYPE rta_t3 AS (a int, b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_trig3() RETURNS trigger LANGUAGE plpgsql AS $$
         DECLARE v rta_t3;
         BEGIN
           v := ROW(1, '\\x4649584d45'::bytea)::rta_t3;
           ALTER TYPE rta_t3 ALTER ATTRIBUTE b TYPE text;
           RETURN v;
         END; $$",
    );
    execute(&mut s, "CREATE TRIGGER rta_trig3 BEFORE INSERT ON rta_tab3 FOR EACH ROW EXECUTE FUNCTION rta_trig3()");
    let err = s.simple_query("INSERT INTO rta_tab3 VALUES (0, NULL)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P07");
    assert!(err.context.is_none(), "unexpected context: {:?}", err.context);

    // Hunk 6: domain over composite retains v1 layout and fails copy_row_variable with 55000.
    execute(&mut s, "CREATE TYPE rta_t6 AS (b bytea)");
    execute(&mut s, "CREATE DOMAIN rta_d6 AS rta_t6");
    execute(&mut s, "CREATE TABLE rta_s6 (b bytea)");
    execute(&mut s, "INSERT INTO rta_s6 VALUES ('\\x4649584d45')");
    let err = s
        .simple_query(
            "DO $$
             DECLARE r1 rta_d6; r2 rta_t6;
             BEGIN
               SELECT * INTO r1 FROM rta_s6;
               ALTER TYPE rta_t6 ALTER ATTRIBUTE b TYPE text;
               r2 := r1;
             END; $$",
        )
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");

    // Hunk 7/8: nested ROW(ROW(...)) assignment preserves anonymous record typmod.
    execute(&mut s, "CREATE TYPE rta_t7 AS (a int)");
    execute(&mut s, "CREATE TABLE rta_tab7 (c rta_t7)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_f7() RETURNS TABLE (a int, c rta_tab7) LANGUAGE plpgsql AS $$
         BEGIN
           a := 1;
           BEGIN
             ALTER TYPE rta_t7 ADD ATTRIBUTE b bytea;
             c := ROW(ROW(1, '\\x4649584d45'::bytea));
             RETURN NEXT;
             RAISE raise_exception;
           EXCEPTION WHEN raise_exception THEN
             RETURN NEXT;
             ALTER TYPE rta_t7 ADD ATTRIBUTE b text;
             RETURN NEXT;
           END;
         END; $$",
    );
    assert_eq!(seen(&mut s, "SELECT a, c::text FROM rta_f7()"), STALE);

    // Hunk 10: json_populate_record caches composite layout across rows.
    execute(&mut s, "CREATE TYPE rta_t10 AS (b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_f10(n int) RETURNS json LANGUAGE plpgsql AS $$
         BEGIN
           IF n = 2 THEN ALTER TYPE rta_t10 ALTER ATTRIBUTE b TYPE text; END IF;
           RETURN '{\"b\": \"\\\\x4649584d45\"}'::json;
         END; $$",
    );
    assert_eq!(seen(&mut s, "SELECT n, json_populate_record(NULL::rta_t10, rta_f10(n))::text FROM generate_series(1, 2) g(n)"), STALE);

    // Hunk 11: text-to-composite cast with domain CHECK is not constant-folded.
    execute(&mut s, "CREATE FUNCTION rta_f11() RETURNS bool LANGUAGE plpgsql AS $$ BEGIN ALTER TYPE rta_t11 ALTER ATTRIBUTE b TYPE text; RETURN true; END; $$");
    execute(&mut s, "CREATE DOMAIN rta_d11 AS boolean CHECK (rta_f11())");
    execute(&mut s, "CREATE TYPE rta_t11 AS (b bytea, gate rta_d11)");
    assert_eq!(seen(&mut s, "SELECT ('(\\\\x4649584d45,true)'::text::rta_t11)::text"), STALE);

    // Hunk 12: polymorphic SQL function snapshots result type version before stmt 1 runs.
    execute(&mut s, "CREATE TYPE rta_t12 AS (b bytea)");
    execute(
        &mut s,
        "CREATE FUNCTION rta_f12(x anyelement) RETURNS anyelement LANGUAGE sql
         SET plan_cache_mode = force_generic_plan AS $$
           ALTER TYPE rta_t12 ALTER ATTRIBUTE b TYPE text;
           SELECT '\\x4649584d45'::bytea AS b;
         $$",
    );
    assert_eq!(seen(&mut s, "SELECT rta_f12(NULL::rta_t12)::text"), STALE);

    // Hunk 13: prepared statement Index Cond with cross-composite record_ops and ::cstring deparse.
    for sql in [
        "SET enable_seqscan = off",
        "SET enable_bitmapscan = off",
        "CREATE TYPE rta_key13 AS (b text)",
        "CREATE TYPE rta_t13 AS (b bytea)",
        "CREATE FUNCTION rta_f13(int) RETURNS bool LANGUAGE plpgsql AS $$ BEGIN ALTER TYPE rta_t13 ALTER ATTRIBUTE b TYPE text; RETURN true; END; $$",
        "CREATE DOMAIN rta_d13 AS integer CHECK (rta_f13(VALUE))",
        "CREATE TABLE rta_tab13 (k rta_key13, gate integer)",
        "CREATE INDEX ON rta_tab13 (k, gate)",
        "INSERT INTO rta_tab13 VALUES (ROW(convert_from('\\x4649584d45', 'UTF8')), 1)",
        "PREPARE rta_stmt13(text, integer) AS SELECT 1 FROM rta_tab13 WHERE k = $1::rta_t13 AND gate = $2::rta_d13",
    ] {
        execute(&mut s, sql);
    }
    let idx_plan = explain_text(&mut s, "EXPLAIN (COSTS OFF) EXECUTE rta_stmt13('(\\\\x4649584d45)', 1)");
    assert!(
        idx_plan.contains("Index Cond: ((k = ('(\\\\x4649584d45)'::cstring)::rta_t13) AND (gate = ((1)::rta_d13)::integer))"),
        "unexpected plan:\n{idx_plan}"
    );
    assert_eq!(seen(&mut s, "EXECUTE rta_stmt13('(\\\\x4649584d45)', 1)"), STALE);
}
