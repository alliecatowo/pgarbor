use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .flatten()
        .filter_map(|d| match d {
            Datum::Text(t) => Some(t),
            _ => None,
        })
        .collect()
}

/// Redundant `IS NULL` quals above an antijoin reduced from a LEFT JOIN are dropped, allowing
/// removable inner unique left joins to be eliminated (PG `join.out` 3279, 3294).
#[test]
fn redundant_antijoin_null_quals_allow_left_join_removal() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tbl_anti_pk (a int primary key);
         INSERT INTO tbl_anti_pk VALUES (1), (2), (3);",
    );

    let q1 = "SELECT 1 FROM tbl_anti_pk t1 LEFT JOIN \
              (tbl_anti_pk t2 LEFT JOIN tbl_anti_pk t3 ON t3.a = t2.a) ON t2.a = t1.a \
              WHERE t2.a IS NULL AND t3.a IS NULL";
    let p1 = explain_lines(&mut s, q1);
    assert!(p1.iter().any(|l| l.contains("Anti Join")), "expected Anti Join in {p1:?}");
    let scans1 = p1.iter().filter(|l| l.contains("Seq Scan on tbl_anti_pk")).count();
    assert_eq!(scans1, 2, "expected t3 left join to be removed in {p1:?}");
    assert!(rows(&mut s, q1).is_empty());

    let q2 = "SELECT 1 FROM tbl_anti_pk t1 LEFT JOIN \
              (tbl_anti_pk t2 LEFT JOIN \
               (tbl_anti_pk t3 LEFT JOIN tbl_anti_pk t5 ON t5.a = t3.a) ON t3.a = t2.a) \
              ON t3.a IS NULL AND t5.a IS NULL";
    let p2 = explain_lines(&mut s, q2);
    assert!(p2.iter().any(|l| l.contains("Anti Join")), "expected Anti Join in {p2:?}");
    let scans2 = p2.iter().filter(|l| l.contains("Seq Scan on tbl_anti_pk")).count();
    assert_eq!(scans2, 3, "expected t5 left join to be removed in {p2:?}");
    assert_eq!(rows(&mut s, q2).len(), 3);
}

/// Self-join elimination over expression unique indexes when the removed table is not referenced
/// above the join (PG `join.out` 8860, 8875, 8890).
#[test]
fn self_join_elimination_expression_unique_index_count() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE emp1 (id int primary key);
         CREATE UNIQUE INDEX ON emp1 ((id * id));
         INSERT INTO emp1 VALUES (1), (2), (3), (4);",
    );

    for q in [
        "SELECT count(*) FROM emp1 c1, emp1 c2, emp1 c3 WHERE c1.id = c2.id AND c1.id * c2.id = c3.id * c3.id",
        "SELECT count(*) FROM emp1 c1, emp1 c2, emp1 c3 WHERE c1.id = c3.id AND c1.id * c3.id = c2.id * c2.id",
        "SELECT count(*) FROM emp1 c1, emp1 c2, emp1 c3 WHERE c3.id = c2.id AND c3.id * c2.id = c1.id * c1.id",
    ] {
        let plan = explain_lines(&mut s, q);
        let scans = plan.iter().filter(|l| l.contains("Seq Scan on emp1")).count();
        assert_eq!(scans, 1, "expected self-joins to collapse to 1 scan for `{q}`, got {plan:?}");
        assert!(
            plan.iter().any(|l| l.contains("IS NOT NULL")),
            "expected IS NOT NULL filter for `{q}`, got {plan:?}"
        );
        assert_eq!(rows(&mut s, q), vec![vec![Datum::Int8(4)]]);
    }
}

/// Constant lateral placeholder expressions must not introduce a `Memoize` cache node above
/// `generate_series` (PG `join.out` 4768).
#[test]
fn memoize_suppressed_for_const_lateral_generate_series() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE onerow (x int);
         INSERT INTO onerow VALUES (1);
         CREATE TABLE i4 (f1 int);
         INSERT INTO i4 VALUES (0), (2);",
    );
    let q = "SELECT v.k, g FROM (SELECT 1) d \
             LEFT JOIN (SELECT t1.f1, 1 FROM i4 t1, onerow t2 LEFT JOIN onerow t3 ON true) s(x, y) ON true \
             LEFT JOIN LATERAL (SELECT s.y FROM onerow t4) v(k) ON true, \
             LATERAL generate_series(v.k, 1) g \
             WHERE v.k > s.x";
    let plan = explain_lines(&mut s, q);
    assert!(
        !plan.iter().any(|l| l.contains("Memoize")),
        "expected no Memoize over const generate_series, got {plan:?}"
    );
    assert_eq!(rows(&mut s, q), vec![vec![Datum::Int4(1), Datum::Int4(1)]]);
}

/// Partitionwise join handles `TABLESAMPLE` scans on partitioned tables without falling back to
/// a non-partitionwise join (PG `partition_join.out` 549).
#[test]
fn partitionwise_join_lateral_tablesample() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = true;
         CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE (a);
         CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500);
         INSERT INTO prt1 SELECT i, i % 25, i::varchar FROM generate_series(0, 499) i WHERE i % 2 = 0;
         ANALYZE prt1;",
    );
    let q = "SELECT count(*) FROM prt1 t1 JOIN LATERAL \
             (SELECT * FROM prt1 t2 TABLESAMPLE SYSTEM (t1.b) REPEATABLE (t1.a)) s \
             ON t1.a = s.a";
    let plan = explain_lines(&mut s, q);
    assert!(
        plan.iter().any(|l| l.contains("Sample Scan on prt1_p1")),
        "expected partitionwise Sample Scan in {plan:?}"
    );
    let append_idx = plan.iter().position(|l| l.contains("Append"));
    let nl_idx = plan.iter().position(|l| l.contains("Nested Loop"));
    assert!(
        matches!((append_idx, nl_idx), (Some(a), Some(n)) if a < n),
        "expected Append above Nested Loop in {plan:?}"
    );
    let got = rows(&mut s, q);
    assert_eq!(got.len(), 1);
}

/// Out-of-range inequality predicates on analyzed tables use histogram clamping cleanly.
#[test]
fn analyzed_out_of_range_histogram_inequality() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE hist_t (x int);
         INSERT INTO hist_t SELECT g FROM generate_series(10, 20) g;
         ANALYZE hist_t;",
    );
    assert!(rows(&mut s, "SELECT * FROM hist_t WHERE x >= 100").is_empty());
    assert_eq!(rows(&mut s, "SELECT count(*) FROM hist_t WHERE x < 100"), vec![vec![Datum::Int8(11)]]);
    assert!(rows(&mut s, "SELECT * FROM hist_t WHERE x < 1").is_empty());
    assert_eq!(rows(&mut s, "SELECT count(*) FROM hist_t WHERE x >= 1"), vec![vec![Datum::Int8(11)]]);
}
