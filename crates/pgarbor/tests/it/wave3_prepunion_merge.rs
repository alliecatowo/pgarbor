//! Wave 3 prepunion-merge-inherit integration tests targeting PG 18.7 suites:
//! `union`, `with`, `inherit`, `merge`, `returning`, and `updatable_views`.
//!
//! Register in `crates/pgarbor/tests/it/main.rs`:
//! `mod wave3_prepunion_merge;`

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => Some(line),
            _ => None,
        })
        .collect()
}

#[test]
fn merge_inner_single_row_values_pulls_up_into_target_scan() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE base_tbl (a int PRIMARY KEY, b text DEFAULT 'Unspecified'); \
         INSERT INTO base_tbl SELECT i, 'Row ' || i FROM generate_series(-2, 2) g(i); \
         CREATE VIEW rw_view1 AS SELECT * FROM base_tbl WHERE a > 0;",
    );

    let plan = explain_lines(
        &mut s,
        "EXPLAIN (costs off) \
         MERGE INTO rw_view1 t USING (VALUES (5, 'X')) AS v(a, b) ON t.a = v.a \
           WHEN MATCHED THEN DELETE",
    );
    let joined = plan.join("\n");
    assert!(joined.contains("Merge on base_tbl"), "{joined}");
    assert!(joined.contains("Index Scan using base_tbl_pkey on base_tbl"), "{joined}");
    assert!(!joined.contains("Values Scan"), "{joined}");
    assert!(!joined.contains("Nested Loop"), "{joined}");
}

#[test]
fn merge_not_matched_single_row_values_prunes_inheritance_tree() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE measurement (city_id int NOT NULL, logdate date NOT NULL, peaktemp int, unitsales int); \
         CREATE TABLE measurement_y2006m02 (CHECK (logdate >= DATE '2006-02-01' AND logdate < DATE '2006-03-01')) INHERITS (measurement); \
         CREATE TABLE measurement_y2007m01 (CHECK (logdate >= DATE '2007-01-01' AND logdate < DATE '2007-02-01')) INHERITS (measurement); \
         ALTER TABLE measurement ADD CONSTRAINT mcheck CHECK (city_id = 0) NO INHERIT;",
    );

    let plan = explain_lines(
        &mut s,
        "EXPLAIN (costs off) \
         MERGE INTO measurement m \
           USING (VALUES (1, '2007-01-17'::date)) nm(city_id, logdate) \
           ON (m.city_id = nm.city_id AND m.logdate = nm.logdate) \
         WHEN NOT MATCHED THEN INSERT (city_id, logdate, peaktemp, unitsales) \
           VALUES (city_id - 1, logdate, 25, 100)",
    );
    let joined = plan.join("\n");
    assert!(joined.contains("measurement_y2007m01"), "{joined}");
    assert!(!joined.contains("measurement_y2006m02"), "{joined}");
    assert!(!joined.contains("Values Scan"), "{joined}");
}

#[test]
fn merge_nullable_source_keeps_placeholder_null_when_unmatched() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE mt(id int, v int); INSERT INTO mt VALUES (1, 10), (2, 20)");

    let got = rows(
        &mut s,
        "MERGE INTO mt USING (VALUES (1, 99)) AS s(id, v) ON mt.id = s.id \
         WHEN MATCHED THEN UPDATE SET v = s.v \
         WHEN NOT MATCHED BY SOURCE THEN UPDATE SET v = -1 \
         RETURNING mt.id, mt.v, s.v",
    );
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(1), Datum::Int4(99), Datum::Int4(99)],
            vec![Datum::Int4(2), Datum::Int4(-1), Datum::Null],
        ]
    );
}

#[test]
fn merge_pulled_subquery_with_sublink_executes_cleanly() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE src (a int, b int, c int, d int); \
         CREATE TABLE tgt (a int, b int, c int, d int); \
         CREATE TABLE ref (ab int, cd int); \
         INSERT INTO src VALUES (1, 2, 5, 1); \
         INSERT INTO tgt VALUES (1, 0, 10, 0); \
         INSERT INTO ref VALUES (3, 4);",
    );

    execute(
        &mut s,
        "MERGE INTO tgt t \
         USING (SELECT *, (SELECT count(*) FROM ref r \
                           WHERE r.ab = s.a + s.b AND r.cd = s.c - s.d) cnt \
                FROM src s) s \
         ON t.a = s.a AND t.b < s.cnt \
         WHEN MATCHED AND t.c > s.cnt THEN \
           UPDATE SET (b, c) = (SELECT s.b, s.cnt)",
    );
    assert_eq!(
        rows(&mut s, "SELECT a, b, c FROM tgt"),
        vec![vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(1)]]
    );
}

#[test]
fn dummy_partitioned_update_reports_zero_rows() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE parted_tab (a int, b char) PARTITION BY LIST (a); \
         CREATE TABLE parted_tab_1 PARTITION OF parted_tab FOR VALUES IN (1);",
    );
    let plan = explain_lines(&mut s, "EXPLAIN UPDATE parted_tab SET a = 2 WHERE false");
    let joined = plan.join("\n");
    assert!(joined.contains("rows=0"), "{joined}");
}

#[test]
fn union_all_merge_append_keeps_constant_sort_key() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t10 (thousand int, tenthous int, hundred int); \
         CREATE INDEX t10_thous_tenthous ON t10 (thousand, tenthous); \
         CREATE INDEX t10_hundred ON t10 (hundred); \
         SET enable_seqscan = off; \
         SET enable_bitmapscan = off;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (costs off) \
         SELECT thousand, tenthous, thousand + tenthous AS x FROM t10 \
         UNION ALL \
         SELECT 42, 42, hundred FROM t10 \
         ORDER BY thousand, tenthous",
    );
    let joined = plan.join("\n");
    assert!(joined.contains("Merge Append"), "{joined}");
    assert!(joined.contains("Sort Key: 42, 42"), "{joined}");
}

#[test]
fn union_all_mixed_array_types_do_not_flatten() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (verbose, costs off) \
         SELECT NULL::int[] UNION ALL SELECT NULL::int[] UNION ALL SELECT NULL::bigint[]",
    );
    let joined = plan.join("\n");
    assert_eq!(joined.matches("Append").count(), 2, "{joined}");
}

#[test]
fn recursive_union_distinct_rejects_non_hashable_type() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let err = s
        .simple_query(
            "WITH RECURSIVE t(n) AS ( \
                VALUES ('01'::varbit) \
             UNION \
                SELECT n || '10'::varbit FROM t WHERE n < '100'::varbit \
             ) SELECT n FROM t",
        )
        .expect_err("non-hashable recursive UNION must fail");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.message.contains("could not implement recursive UNION"), "{}", err.message);
}
