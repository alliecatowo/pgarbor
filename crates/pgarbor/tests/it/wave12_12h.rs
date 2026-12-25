//! Wave 12H integration tests covering optimizer fixes for:
//! - negated LIKE/regex default selectivity (`join.out` 7764),
//! - `Bitmap Heap Scan` eligibility when non-ordered index candidates carry ordering (`inherit.out` 1752),
//! - offering `Seq Scan` when `wanted.loops.is_some()` (`equivclass.out` 340),
//! - `TABLESAMPLE` cost model + `stadistinct` rounding under `UNIQUE` with NULLs (`join.out` 8173),
//! - `Memoize` allowing non-volatile `SubPlan`s and capping `Computed` PHV `ndistinct` (`join.out` 7055, 7251).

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
fn negated_regex_selectivity_plans_materialize() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE text_tbl (f1 text);
         INSERT INTO text_tbl VALUES ('doh!'), ('hi de ho neighbor');
         CREATE TABLE int4_tbl (f1 int4);
         INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647);
         CREATE TABLE tenk1 (
             unique1 int4, unique2 int4, two int4, four int4, ten int4, twenty int4,
             hundred int4, thousand int4, twothousand int4, fivethous int4, tenthous int4,
             odd int4, even int4, stringu1 name, stringu2 name, string4 name
         );
         CREATE INDEX tenk1_unique2 ON tenk1 (unique2);
         INSERT INTO tenk1
         SELECT i, i, i % 2, i % 4, i % 10, i % 20, i % 100, i % 1000, i % 2000, i % 5000, i % 10000,
                i % 2, i % 2, 'a', 'b', 'c'
         FROM generate_series(0, 999) i;
         CREATE TABLE uniquetbl (f1 text UNIQUE);
         ANALYZE text_tbl, int4_tbl, tenk1, uniquetbl;",
    );
    let q = "SELECT t0.*
             FROM text_tbl t0
             LEFT JOIN (
                 SELECT CASE t1.ten WHEN 0 THEN 'doh!'::text ELSE NULL::text END AS case1,
                        t1.stringu2
                 FROM tenk1 t1
                 JOIN int4_tbl i4 ON i4.f1 = t1.unique2
                 LEFT JOIN uniquetbl u1 ON u1.f1 = t1.string4
             ) ss ON t0.f1 = ss.case1
             WHERE ss.stringu2 !~* ss.case1";
    let plan = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {q}"));
    assert!(
        plan.iter().any(|l| l.contains("Materialize")),
        "expected Materialize over text_tbl t0 for !~* selectivity 0.995, got:\n{}",
        plan.join("\n")
    );
    assert!(
        plan.iter().any(|l| l.contains("Seq Scan on text_tbl t0")),
        "expected Seq Scan on text_tbl t0, got:\n{}",
        plan.join("\n")
    );
    assert_eq!(rows(&mut s, q), vec![vec![Datum::Text("doh!".to_string())]]);
}

#[test]
fn matest2_uses_bitmap_heap_scan_under_merge_append() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE matest0 (id serial primary key, name text);
         CREATE TABLE matest1 (id integer primary key) INHERITS (matest0);
         CREATE TABLE matest2 (id integer primary key) INHERITS (matest0);
         CREATE TABLE matest3 (id integer primary key) INHERITS (matest0);
         CREATE INDEX matest0i ON matest0 ((1 - id));
         CREATE INDEX matest1i ON matest1 ((1 - id));
         CREATE INDEX matest3i ON matest3 ((1 - id));
         INSERT INTO matest1 (name) VALUES ('Test 1'), ('Test 2');
         INSERT INTO matest2 (name) VALUES ('Test 3'), ('Test 4');
         INSERT INTO matest3 (name) VALUES ('Test 5'), ('Test 6');
         SET enable_seqscan = off;
         SET enable_parallel_append = off;",
    );
    let plan = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT min(1 - id) FROM matest0");
    assert!(
        plan.iter().any(|l| l.contains("Bitmap Heap Scan on public.matest2 matest0_3")),
        "expected Bitmap Heap Scan on matest2, got:\n{}",
        plan.join("\n")
    );
    assert!(
        plan.iter().any(|l| l.contains("Bitmap Index Scan on matest2_pkey")),
        "expected Bitmap Index Scan on matest2_pkey, got:\n{}",
        plan.join("\n")
    );
    assert_eq!(rows(&mut s, "SELECT min(1 - id) FROM matest0"), vec![vec![Datum::Int4(-5)]]);
}

#[test]
fn union_all_branch_prefers_seq_scan_under_loops() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TYPE int8alias1;
         CREATE FUNCTION int8alias1in(cstring) RETURNS int8alias1 STRICT IMMUTABLE LANGUAGE internal AS 'int8in';
         CREATE FUNCTION int8alias1out(int8alias1) RETURNS cstring STRICT IMMUTABLE LANGUAGE internal AS 'int8out';
         CREATE TYPE int8alias1 (input = int8alias1in, output = int8alias1out, like = int8);
         CREATE CAST (int8 AS int8alias1) WITHOUT FUNCTION;
         CREATE CAST (int8alias1 AS int8) WITHOUT FUNCTION;
         CREATE FUNCTION int8alias1eq(int8alias1, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8eq';
         CREATE OPERATOR = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias1, commutator = =, restrict = eqsel, join = eqjoinsel, merges);
         ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int8alias1, int8alias1);
         CREATE FUNCTION int8alias1eq(int8, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8eq';
         CREATE OPERATOR = (procedure = int8alias1eq, leftarg = int8, rightarg = int8alias1, restrict = eqsel, join = eqjoinsel, merges);
         ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int8, int8alias1);
         CREATE FUNCTION int8alias1cmp(int8, int8alias1) RETURNS int STRICT IMMUTABLE LANGUAGE internal AS 'btint8cmp';
         ALTER OPERATOR FAMILY integer_ops USING btree ADD FUNCTION 1 int8alias1cmp (int8, int8alias1);
         CREATE TABLE ec1 (ff int8 primary key, f1 int8alias1);
         CREATE UNIQUE INDEX ec1_expr1 ON ec1 ((ff + 1));
         CREATE UNIQUE INDEX ec1_expr2 ON ec1 ((ff + 2 + 1));
         CREATE UNIQUE INDEX ec1_expr3 ON ec1 ((ff + 3 + 1));
         CREATE UNIQUE INDEX ec1_expr4 ON ec1 ((ff + 4));
         DROP INDEX ec1_expr3;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT * FROM ec1,
           (SELECT ff + 1 AS x FROM
              (SELECT ff + 2 AS ff FROM ec1
               UNION ALL
               SELECT ff + 3 AS ff FROM ec1) ss0
            UNION ALL
            SELECT ff + 4 AS x FROM ec1) AS ss1
         WHERE ss1.x = ec1.f1 AND ec1.ff = 42::int8",
    );
    assert!(
        plan.iter().any(|l| l.contains("Seq Scan on ec1 ec1_2")),
        "expected Seq Scan on ec1 ec1_2, got:\n{}",
        plan.join("\n")
    );
    assert!(
        plan.iter().any(|l| l.contains("Filter: (((ff + 3) + 1) = ec1.f1)")),
        "expected filter (((ff + 3) + 1) = ec1.f1), got:\n{}",
        plan.join("\n")
    );
    assert!(
        !plan.iter().any(|l| l.contains("Index Only Scan using ec1_pkey")),
        "must not choose filter-only Index Only Scan on ec1_pkey, got:\n{}",
        plan.join("\n")
    );
}

#[test]
fn tablesample_system_costs_and_memoizes_nullable_unique_keys() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE sj (a int UNIQUE, b int, c int UNIQUE);
         INSERT INTO sj VALUES (1, NULL, 2), (NULL, 2, NULL), (2, 1, 1);
         ANALYZE sj;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;",
    );
    let q = "SELECT * FROM sj t1
             JOIN LATERAL (SELECT * FROM sj TABLESAMPLE SYSTEM (t1.b)) s
             ON t1.a = s.a";
    let plan = explain_lines(&mut s, &format!("EXPLAIN {q}"));
    assert!(
        plan.iter().any(|l| l.contains("Memoize")),
        "expected Memoize above Sample Scan, got:\n{}",
        plan.join("\n")
    );
    assert!(
        plan.iter().any(|l| l.contains("Cache Key: t1.a, t1.b")),
        "expected Cache Key: t1.a, t1.b, got:\n{}",
        plan.join("\n")
    );
    assert!(
        plan.iter().any(|l| l.contains("Sample Scan on sj") && l.contains("cost=0.00..4.01")),
        "expected Sample Scan cost=0.00..4.01, got:\n{}",
        plan.join("\n")
    );
}

#[test]
fn memoize_allows_nonvolatile_subplan_and_computed_phv_cap() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int4_tbl (f1 int4);
         INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647);
         CREATE TABLE a (id int PRIMARY KEY);
         ANALYZE int4_tbl, a;",
    );
    let q7055 = "SELECT c1, c2
                 FROM (SELECT CASE WHEN false THEN remov.id ELSE (SELECT i41.f1) END AS c1
                       FROM int4_tbl i41 LEFT JOIN a remov ON i41.f1 = remov.id) ss1
                      RIGHT JOIN int4_tbl i42 ON false,
                      LATERAL (SELECT ss1.c1 AS c2 FROM int4_tbl i43 JOIN int4_tbl i44 ON true OFFSET 0) ss2";
    let plan7055 = explain_lines(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q7055}"));
    assert!(
        plan7055.iter().any(|l| l.contains("Memoize")),
        "expected Memoize in join:7055, got:\n{}",
        plan7055.join("\n")
    );
    assert!(
        plan7055.iter().any(|l| l.contains("Cache Key: ((SubPlan 1))")),
        "expected Cache Key: ((SubPlan 1)), got:\n{}",
        plan7055.join("\n")
    );
    assert_eq!(rows(&mut s, q7055).len(), 125);

    let q7251 = "SELECT ss2.c2
                 FROM (SELECT CASE WHEN false THEN remov.id END AS c1
                       FROM int4_tbl i41 LEFT JOIN a remov ON i41.f1 = remov.id) ss1
                      RIGHT JOIN int4_tbl i42 ON true,
                      LATERAL ((SELECT (SELECT ss1.c1) AS c2) UNION ALL (SELECT (SELECT ss1.c1))) ss2";
    let plan7251 = explain_lines(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q7251}"));
    assert!(
        plan7251.iter().any(|l| l.contains("Memoize")),
        "expected Memoize in join:7251, got:\n{}",
        plan7251.join("\n")
    );
    assert!(
        plan7251.iter().any(|l| l.contains("Cache Key: (NULL::integer)")),
        "expected Cache Key: (NULL::integer), got:\n{}",
        plan7251.join("\n")
    );
    assert_eq!(rows(&mut s, q7251).len(), 50);
}
