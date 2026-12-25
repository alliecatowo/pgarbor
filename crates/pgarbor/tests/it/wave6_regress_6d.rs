//! Wave 6D regression tests targeting PG 18.7 suites:
//! `memoize`, `union`, `rangefuncs`, and `updatable_views`.
//!
//! Register in `crates/pgarbor/tests/it/main.rs`:
//! `mod wave6_regress_6d;`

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

fn setup_tenk1(s: &mut pgarbor::Session) {
    execute(
        s,
        "CREATE TABLE tenk1 (
             unique1 int4,
             unique2 int4,
             two int4,
             four int4,
             ten int4,
             twenty int4,
             hundred int4,
             thousand int4,
             twothousand int4,
             fivethous int4,
             tenthous int4,
             odd int4,
             even int4,
             stringu1 name,
             stringu2 name,
             string4 name
         );
         INSERT INTO tenk1
         SELECT ((i * 7919) % 10000), i, i % 2, i % 4, i % 10, i % 20, i % 100, i % 1000,
                i % 2000, i % 5000, i, (i % 100) * 2 + 1, (i % 100) * 2,
                'S' || lpad(i::text, 5, '0'),
                'T' || lpad(((i * 31) % 10000)::text, 5, '0'),
                'U' || (i % 4)::text
         FROM generate_series(0, 9999) g(i);
         CREATE UNIQUE INDEX tenk1_unique1 ON tenk1 (unique1);
         CREATE INDEX tenk1_hundred ON tenk1 (hundred);",
    );
    execute(s, "VACUUM ANALYZE tenk1");
}

#[test]
fn memoize_excludes_non_hashable_buried_outer_param() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);
    execute(&mut s, "SET enable_seqscan = off; SET enable_hashjoin = off; SET enable_mergejoin = off;");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT SUM(c) FROM (
           SELECT (SELECT COUNT(*) FROM tenk1 t1 INNER JOIN tenk1 t2
                   ON t1.unique1 = t2.hundred + (t0.p <-> point '(0,0)')::int
                   WHERE t1.twenty = (t0.p <-> point '(0,0)')::int) AS c
           FROM (VALUES (point '(0,0)'), (point '(1,0)')) t0(p)
         ) s",
    );
    assert!(
        plan.contains("Cache Key: (t2.hundred + ((\"*VALUES*\".column1 <-> '(0,0)'::point))::integer)\n"),
        "{plan}"
    );
    assert!(plan.contains("Cache Mode: logical"), "{plan}");
    assert!(!plan.contains("Cache Mode: binary"), "{plan}");
}

#[test]
fn memoize_coalesce_with_initplan_does_not_execute_initplan() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);
    execute(&mut s, "SET enable_seqscan = off; SET enable_hashjoin = off; SET enable_mergejoin = off;");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
           ON t1.unique1 = COALESCE(t2.twenty, (SELECT 1 / unique1 FROM tenk1 WHERE unique1 = 0))",
    );
    assert!(plan.contains("InitPlan 1"), "{plan}");
    assert!(plan.contains("Memoize\n"), "{plan}");
    assert!(plan.contains("Cache Key: COALESCE(t2.twenty, (InitPlan 1).col1)"), "{plan}");
    assert!(plan.contains("Index Only Scan using tenk1_unique1 on tenk1 t1"), "{plan}");
    let out = rows(
        &mut s,
        "SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
           ON t1.unique1 = COALESCE(t2.twenty, (SELECT 1 / unique1 FROM tenk1 WHERE unique1 = 0))",
    );
    assert_eq!(out, vec![vec![Datum::Int8(10000)]]);
}

#[test]
fn memoize_case_with_uncorrelated_all_subplan() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);
    execute(&mut s, "SET enable_seqscan = off; SET enable_hashjoin = off; SET enable_mergejoin = off;");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
           ON t1.unique1 = CASE WHEN t2.twenty < ALL (SELECT 10000) THEN t2.twenty END",
    );
    assert!(plan.contains("Memoize\n"), "{plan}");
    assert!(plan.contains("Index Only Scan using tenk1_unique1 on tenk1 t1"), "{plan}");
    // SubPlan 1 must attach to the Index Only Scan below Memoize, not to Memoize itself.
    let idx_pos = plan.find("Index Only Scan using tenk1_unique1 on tenk1 t1").expect("idx");
    let sub_pos = plan.find("SubPlan 1\n").expect("subplan");
    assert!(sub_pos > idx_pos, "{plan}");
    let out = rows(
        &mut s,
        "SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
           ON t1.unique1 = CASE WHEN t2.twenty < ALL (SELECT 10000) THEN t2.twenty END",
    );
    assert_eq!(out, vec![vec![Datum::Int8(10000)]]);
}

#[test]
fn memoize_parallel_bitmap_heap_scan_nested_loop() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    setup_tenk1(&mut s);
    execute(
        &mut s,
        "SET min_parallel_table_scan_size = 0;
         SET parallel_setup_cost = 0;
         SET parallel_tuple_cost = 0;
         SET max_parallel_workers_per_gather = 2;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;
         SET enable_seqscan = off;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT COUNT(*), AVG(t2.unique1) FROM tenk1 t1,
         LATERAL (SELECT t2.unique1 FROM tenk1 t2 WHERE t1.twenty = t2.unique1) t2
         WHERE t1.unique1 < 1000",
    );
    assert!(plan.contains("Finalize Aggregate"), "{plan}");
    assert!(plan.contains("Gather"), "{plan}");
    assert!(plan.contains("Workers Planned: 2"), "{plan}");
    assert!(plan.contains("Partial Aggregate"), "{plan}");
    assert!(plan.contains("Parallel Bitmap Heap Scan on tenk1 t1"), "{plan}");
    assert!(plan.contains("Memoize\n"), "{plan}");
    assert!(plan.contains("Index Only Scan using tenk1_unique1 on tenk1 t2"), "{plan}");
    let out = rows(
        &mut s,
        "SELECT COUNT(*), AVG(t2.unique1)::float8 FROM tenk1 t1,
         LATERAL (SELECT t2.unique1 FROM tenk1 t2 WHERE t1.twenty = t2.unique1) t2
         WHERE t1.unique1 < 1000",
    );
    assert_eq!(out, vec![vec![Datum::Int8(1000), Datum::Float8(9.5)]]);
}

#[test]
fn union_sort_keys_and_result_output_parenthesized() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let plan = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         SELECT 1, 2 UNION SELECT 1, 2 ORDER BY 2",
    );
    assert!(plan.contains("Sort Key: (2)"), "{plan}");
    assert!(plan.contains("Sort Key: (1), (2)"), "{plan}");

    let plan2 = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         SELECT * FROM (
           SELECT 1 AS t, (random() * 3)::int AS x
           UNION
           SELECT 2 AS t, 4 AS x
         ) ss
         WHERE x > 3
         ORDER BY x",
    );
    assert!(plan2.contains("Sort Key: (1), (((random() * '3'::double precision))::integer)"), "{plan2}");

    let plan3 = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off)
         SELECT NULL::int[] UNION ALL SELECT NULL::int[] UNION ALL SELECT NULL::bigint[]",
    );
    assert!(plan3.contains("Output: (NULL::integer[])"), "{plan3}");

    // Ensure Merge Append constant sort keys remain unparenthesized.
    execute(
        &mut s,
        "CREATE TABLE u_t10 (thousand int, tenthous int, hundred int);
         CREATE INDEX u_t10_thous_tenthous ON u_t10 (thousand, tenthous);
         CREATE INDEX u_t10_hundred ON u_t10 (hundred);
         SET enable_seqscan = off;
         SET enable_bitmapscan = off;",
    );
    let plan4 = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         SELECT thousand, tenthous, thousand + tenthous AS x FROM u_t10
         UNION ALL
         SELECT 42, 42, hundred FROM u_t10
         ORDER BY thousand, tenthous",
    );
    assert!(plan4.contains("Merge Append"), "{plan4}");
    assert!(plan4.contains("Sort Key: 42, 42"), "{plan4}");
}

#[test]
fn rangefuncs_inlining_errors_folding_and_extractq2() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION array_to_set(anyarray) RETURNS SETOF record AS $$
           SELECT i AS \"index\", $1[i] AS \"value\"
           FROM generate_subscripts($1, 1) AS i;
         $$ LANGUAGE SQL IMMUTABLE;",
    );
    let err = s
        .simple_query("SELECT * FROM array_to_set(array['one', 'two']) AS t(f1 point, f2 text)")
        .expect_err("type mismatch must fail");
    assert_eq!(err.sqlstate.code(), "42P13");
    assert_eq!(err.context.as_deref(), Some("SQL function \"array_to_set\" during inlining"));

    execute(
        &mut s,
        "CREATE TYPE rngfunc_type AS (f1 numeric(25,6), f2 numeric(25,2));
         CREATE FUNCTION testrngfunc() RETURNS rngfunc_type AS $$
           SELECT 7.1361783::numeric(25,6), 7.1361783::numeric(25,2);
         $$ LANGUAGE sql IMMUTABLE;",
    );
    let scalar_plan = explain_text(&mut s, "EXPLAIN (verbose, costs off) SELECT testrngfunc()");
    assert!(scalar_plan.contains("Output: '(7.136178,7.14)'::rngfunc_type"), "{scalar_plan}");
    let from_plan = explain_text(&mut s, "EXPLAIN (verbose, costs off) SELECT * FROM testrngfunc()");
    assert!(from_plan.contains("Function Call: '(7.136178,7.14)'::rngfunc_type"), "{from_plan}");

    execute(
        &mut s,
        "DROP FUNCTION testrngfunc();
         CREATE FUNCTION testrngfunc() RETURNS SETOF rngfunc_type AS $$
           SELECT 1, 2 UNION SELECT 3, 4 ORDER BY 1;
         $$ LANGUAGE sql IMMUTABLE;",
    );
    let setop_plan = explain_text(&mut s, "EXPLAIN (verbose, costs off) SELECT * FROM testrngfunc()");
    assert!(setop_plan.contains("Subquery Scan on \"*SELECT*\""), "{setop_plan}");
    assert!(setop_plan.contains("Output: \"*SELECT*\".\"?column?\", \"*SELECT*\".\"?column?_1\""), "{setop_plan}");
    assert!(!setop_plan.contains("Group Key:"), "{setop_plan}");
    assert!(setop_plan.contains("Output: (1), (2)"), "{setop_plan}");

    execute(
        &mut s,
        "CREATE FUNCTION rngfuncbar() RETURNS SETOF text AS $$
           SELECT 'foo'::varchar UNION ALL SELECT 'bar'::varchar;
         $$ LANGUAGE sql STABLE;",
    );
    let bar_plan = explain_text(&mut s, "EXPLAIN (verbose, costs off) SELECT * FROM rngfuncbar()");
    assert!(bar_plan.contains("Output: ('foo'::character varying)"), "{bar_plan}");

    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         CREATE FUNCTION extractq2(t int8_tbl) RETURNS int8 AS $$
           SELECT t.q2;
         $$ LANGUAGE sql IMMUTABLE;",
    );
    let ext_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) SELECT x FROM int8_tbl, extractq2(int8_tbl) f(x)",
    );
    assert!(ext_plan.contains("Output: int8_tbl.q1, int8_tbl.q2"), "{ext_plan}");
    assert!(!ext_plan.contains("::oid"), "{ext_plan}");
    assert!(ext_plan.contains("Function Call: int8_tbl.q2"), "{ext_plan}");
}

#[test]
fn updatable_views_aliases_filter_order_returning_and_permissions() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE base_tbl (a int PRIMARY KEY, b text DEFAULT 'Unspecified');
         INSERT INTO base_tbl SELECT i, 'Row ' || i FROM generate_series(-2, 2) g(i);
         CREATE VIEW rw_view1 AS SELECT *, 'Const1' AS c1 FROM base_tbl WHERE a > 0 OFFSET 0;
         CREATE VIEW rw_view2 AS SELECT *, 'Const2' AS c2 FROM rw_view1 WHERE a < 10;
         CREATE FUNCTION rw_view1_trig_fn() RETURNS trigger AS $$
         BEGIN
           IF TG_OP = 'INSERT' THEN INSERT INTO base_tbl VALUES (NEW.a, NEW.b); RETURN NEW;
           ELSIF TG_OP = 'UPDATE' THEN UPDATE base_tbl SET a = NEW.a, b = NEW.b WHERE a = OLD.a; RETURN NEW;
           ELSIF TG_OP = 'DELETE' THEN DELETE FROM base_tbl WHERE a = OLD.a; RETURN OLD;
           END IF;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER rw_view1_trig
           INSTEAD OF INSERT OR UPDATE OR DELETE ON rw_view1
           FOR EACH ROW EXECUTE PROCEDURE rw_view1_trig_fn();",
    );
    let upd_plan = explain_text(&mut s, "EXPLAIN (costs off) UPDATE rw_view2 SET a = 3 WHERE a = 2");
    assert!(upd_plan.contains("Update on rw_view1 rw_view1_1"), "{upd_plan}");
    assert!(upd_plan.contains("Filter: ((rw_view1.a < 10) AND (rw_view1.a = 2))"), "{upd_plan}");
    let del_plan = explain_text(&mut s, "EXPLAIN (costs off) DELETE FROM rw_view2 WHERE a = 2");
    assert!(del_plan.contains("Delete on rw_view1 rw_view1_1"), "{del_plan}");
    assert!(del_plan.contains("Filter: ((rw_view1.a < 10) AND (rw_view1.a = 2))"), "{del_plan}");
    let merge_plan = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         MERGE INTO rw_view2 t USING (VALUES (2, 'x')) AS x(x, b) ON t.a = x.x
           WHEN NOT MATCHED AND x.x > 0 THEN INSERT VALUES (x.x, x.b)",
    );
    assert!(merge_plan.contains("Merge on rw_view1 rw_view1_1"), "{merge_plan}");

    execute(
        &mut s,
        "DROP TABLE base_tbl CASCADE;
         CREATE TABLE base_tbl (a int PRIMARY KEY, b int);
         INSERT INTO base_tbl VALUES (1, 10), (2, 20);
         CREATE VIEW rw_view1 AS SELECT * FROM base_tbl;",
    );
    let ret_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) UPDATE rw_view1 SET b = b + 1 RETURNING *",
    );
    assert!(ret_plan.contains("Output: base_tbl.a, base_tbl.b"), "{ret_plan}");
    assert!(ret_plan.contains("Output: (base_tbl.b + 1), base_tbl.ctid"), "{ret_plan}");

    execute(
        &mut s,
        "DROP TABLE base_tbl CASCADE;
         CREATE TABLE base_tbl (a int PRIMARY KEY, b text);
         INSERT INTO base_tbl VALUES (1, 'Row 1'), (2, 'Row 2');
         CREATE VIEW rw_view1 AS SELECT b AS bb, a AS aa FROM base_tbl;
         CREATE FUNCTION rw_view1_aa(x rw_view1) RETURNS int AS $$ SELECT x.aa $$ LANGUAGE sql IMMUTABLE;",
    );
    let fn_plan = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         UPDATE rw_view1 v SET bb = 'Updated row 2' WHERE rw_view1_aa(v) = 2 RETURNING rw_view1_aa(v), v.bb",
    );
    assert!(fn_plan.contains("Index Scan using base_tbl_pkey on base_tbl"), "{fn_plan}");
    assert!(fn_plan.contains("Index Cond: (a = 2)"), "{fn_plan}");
}

#[test]
fn updatable_views_permissions_barrier_and_initplan_gate() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE ROLE u1;
         CREATE ROLE u2;
         CREATE ROLE u3;
         GRANT CREATE ON SCHEMA public TO u1, u2;
         CREATE TABLE base_tbl (a int, b text, c float);
         INSERT INTO base_tbl VALUES (1, 'Row 1', 1.0);
         SET SESSION AUTHORIZATION u1;
         CREATE VIEW rw_view1 AS SELECT b AS bb, c AS cc, a AS aa FROM base_tbl;
         ALTER VIEW rw_view1 SET (security_invoker = true);
         SET SESSION AUTHORIZATION u2;
         CREATE VIEW rw_view2 AS SELECT cc AS ccc, aa AS aaa, bb AS bbb FROM rw_view1;
         GRANT SELECT, UPDATE ON rw_view2 TO u3;",
    );
    let err = s.simple_query("SELECT * FROM rw_view2").expect_err("must fail on rw_view1");
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "permission denied for view rw_view1");

    execute(
        &mut s,
        "RESET SESSION AUTHORIZATION;
         DROP TABLE base_tbl CASCADE;
         CREATE TABLE base_tbl (person text, visibility text);
         INSERT INTO base_tbl VALUES ('Tom', 'public'), ('Dick', 'private'), ('Harry', 'public');
         CREATE FUNCTION snoop(anyelement) RETURNS boolean AS $$
         BEGIN RAISE NOTICE 'snooped value: %', $1; RETURN true; END;
         $$ LANGUAGE plpgsql COST 0.000001;
         CREATE VIEW rw_view1 WITH (security_barrier = true) AS
           SELECT person FROM base_tbl WHERE visibility = 'public';
         CREATE VIEW rw_view2 WITH (security_barrier = true) AS
           SELECT * FROM rw_view1 WHERE snoop(person);",
    );
    let snoop_plan = explain_text(
        &mut s,
        "EXPLAIN (costs off) UPDATE rw_view2 SET person = person WHERE snoop(person)",
    );
    assert!(
        snoop_plan.contains("Filter: ((visibility = 'public'::text) AND snoop(person) AND snoop(person))"),
        "{snoop_plan}"
    );

    execute(
        &mut s,
        "DROP TABLE base_tbl CASCADE;
         CREATE TABLE base_tbl (id int PRIMARY KEY, data text, deleted boolean);
         INSERT INTO base_tbl VALUES (1, 'Row 1', false), (2, 'Row 2', true);
         CREATE RULE base_tbl_ins_rule AS ON INSERT TO base_tbl
           WHERE EXISTS (SELECT 1 FROM base_tbl t WHERE t.id = new.id)
           DO INSTEAD
             UPDATE base_tbl SET data = new.data, deleted = false WHERE id = new.id;
         CREATE RULE base_tbl_del_rule AS ON DELETE TO base_tbl
           DO INSTEAD
             UPDATE base_tbl SET deleted = true WHERE id = old.id;
         CREATE VIEW rw_view1 WITH (security_barrier = true) AS
           SELECT id, data FROM base_tbl WHERE NOT deleted;",
    );
    let gate_plan = explain_text(&mut s, "EXPLAIN (costs off) INSERT INTO rw_view1 VALUES (2, 'New row 2')");
    assert!(gate_plan.contains("One-Time Filter: (InitPlan 1).col1"), "{gate_plan}");
    execute(&mut s, "INSERT INTO rw_view1 VALUES (2, 'New row 2')");
    assert_eq!(
        rows(&mut s, "SELECT id, data, deleted FROM base_tbl ORDER BY id"),
        vec![
            vec![Datum::Int4(1), Datum::Text("Row 1".into()), Datum::Bool(false)],
            vec![Datum::Int4(2), Datum::Text("New row 2".into()), Datum::Bool(false)],
        ]
    );
}
