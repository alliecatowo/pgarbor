//! Wave 9D integration tests covering parameterized `BitmapOr` join paths
//! (`partition_join:2717`) and correlated `EXISTS` subplan filter costing on
//! inheritance updates (`updatable_views:3272` / `3319`).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn partition_join_bitmap_or_join_path_and_result() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         CREATE TEMP TABLE prtx1 (a integer, b integer, c integer) PARTITION BY RANGE (a);
         CREATE TEMP TABLE prtx1_1 PARTITION OF prtx1 FOR VALUES FROM (1) TO (11);
         CREATE TEMP TABLE prtx1_2 PARTITION OF prtx1 FOR VALUES FROM (11) TO (21);
         CREATE TEMP TABLE prtx1_3 PARTITION OF prtx1 FOR VALUES FROM (21) TO (31);
         CREATE TEMP TABLE prtx2 (a integer, b integer, c integer) PARTITION BY RANGE (a);
         CREATE TEMP TABLE prtx2_1 PARTITION OF prtx2 FOR VALUES FROM (1) TO (11);
         CREATE TEMP TABLE prtx2_2 PARTITION OF prtx2 FOR VALUES FROM (11) TO (21);
         CREATE TEMP TABLE prtx2_3 PARTITION OF prtx2 FOR VALUES FROM (21) TO (31);
         INSERT INTO prtx1 SELECT 1 + i%30, i, i FROM generate_series(1,1000) i;
         INSERT INTO prtx2 SELECT 1 + i%30, i, i FROM generate_series(1,500) i, generate_series(1,10) j;
         CREATE INDEX ON prtx2 (b);
         CREATE INDEX ON prtx2 (c);
         ANALYZE prtx1;
         ANALYZE prtx2;",
    );

    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM prtx1
         WHERE NOT EXISTS (
           SELECT 1 FROM prtx2
           WHERE prtx2.a = prtx1.a AND (prtx2.b = prtx1.b + 1 OR prtx2.c = 99)
         ) AND a < 20 AND c = 91",
    );
    let nl_count = plan.iter().filter(|l| l.contains("Nested Loop Anti Join")).count();
    let or_count = plan.iter().filter(|l| l.contains("BitmapOr")).count();
    assert_eq!(nl_count, 2, "expected 2 Nested Loop Anti Joins, got {plan:?}");
    assert_eq!(or_count, 2, "expected 2 BitmapOr nodes, got {plan:?}");
    assert!(
        plan.iter().any(|l| l.contains("prtx2_1_b_idx"))
            && plan.iter().any(|l| l.contains("prtx2_1_c_idx"))
            && plan.iter().any(|l| l.contains("prtx2_2_b_idx"))
            && plan.iter().any(|l| l.contains("prtx2_2_c_idx")),
        "expected b and c bitmap index scans on partitions 1 and 2, got {plan:?}"
    );

    let out = rows(
        &mut s,
        "SELECT * FROM prtx1
         WHERE NOT EXISTS (
           SELECT 1 FROM prtx2
           WHERE prtx2.a = prtx1.a AND (prtx2.b = prtx1.b + 1 OR prtx2.c = 99)
         ) AND a < 20 AND c = 91",
    );
    assert_eq!(out, vec![vec![Datum::Int4(2), Datum::Int4(91), Datum::Int4(91)]]);
}

#[test]
fn updatable_views_subplan_filter_cost_chooses_index_scans() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION snoop(anyelement) RETURNS boolean AS $$
         BEGIN RAISE NOTICE 'snooped value: %', $1; RETURN true; END;
         $$ LANGUAGE plpgsql COST 0.000001;
         CREATE FUNCTION leakproof(anyelement) RETURNS boolean AS $$
         BEGIN RETURN true; END;
         $$ LANGUAGE plpgsql IMMUTABLE LEAKPROOF COST 0.000001;
         CREATE TABLE t1 (a int, b float, c text);
         CREATE INDEX t1_a_idx ON t1(a);
         INSERT INTO t1 SELECT i, i, 't1' FROM generate_series(1,10) g(i);
         ANALYZE t1;
         CREATE TABLE t11 (d text) INHERITS (t1);
         CREATE INDEX t11_a_idx ON t11(a);
         INSERT INTO t11 SELECT i, i, 't11', 't11d' FROM generate_series(1,10) g(i);
         ANALYZE t11;
         CREATE TABLE t12 (e int[]) INHERITS (t1);
         CREATE INDEX t12_a_idx ON t12(a);
         INSERT INTO t12 SELECT i, i, 't12', '{1,2}'::int[] FROM generate_series(1,10) g(i);
         ANALYZE t12;
         CREATE TABLE t111 () INHERITS (t11, t12);
         CREATE INDEX t111_a_idx ON t111(a);
         INSERT INTO t111 SELECT i, i, 't111', 't111d', '{1,1,1}'::int[] FROM generate_series(1,10) g(i);
         ANALYZE t111;
         CREATE VIEW v1 WITH (security_barrier=true) AS
         SELECT *, (SELECT d FROM t11 WHERE t11.a = t1.a LIMIT 1) AS d
         FROM t1
         WHERE a > 5 AND EXISTS(SELECT 1 FROM t12 WHERE t12.a = t1.a);",
    );

    let p1 = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) UPDATE v1 SET a=100 WHERE snoop(a) AND leakproof(a) AND a < 7 AND a != 6",
    );
    let idx_scans1 = p1.iter().filter(|l| l.contains("Index Scan using t1") && l.contains("_a_idx")).count();
    assert_eq!(idx_scans1, 4, "expected 4 index scans in UPDATE v1 range plan, got {p1:?}");

    let p2 = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) UPDATE v1 SET a=a+1 WHERE snoop(a) AND leakproof(a) AND a = 8",
    );
    let idx_scans2 = p2.iter().filter(|l| l.contains("Index Scan using t1") && l.contains("_a_idx")).count();
    assert_eq!(idx_scans2, 4, "expected 4 index scans in UPDATE v1 eq plan, got {p2:?}");
}
