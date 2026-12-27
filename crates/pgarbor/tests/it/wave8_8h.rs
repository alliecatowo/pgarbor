//! Wave 8H integration tests covering partitionwise merge ordering for INNER vs
//! OUTER joins with defaults, partitionwise FULL JOIN COALESCE keys for
//! grouping, partitionwise TABLESAMPLE lateral scans, and filtered partitioned
//! hash join build-side estimation.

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
fn partition_join_inner_sorts_merged_default_by_matched_range() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         SET max_parallel_workers_per_gather = 0;
         CREATE TABLE prt1_adv (a int, b int, c varchar) PARTITION BY RANGE (a);
         CREATE TABLE prt1_adv_p1 PARTITION OF prt1_adv DEFAULT;
         CREATE TABLE prt1_adv_p2 PARTITION OF prt1_adv FOR VALUES FROM (200) TO (300);
         INSERT INTO prt1_adv SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(100, 399) i;
         ANALYZE prt1_adv;
         CREATE TABLE prt2_adv (a int, b int, c varchar) PARTITION BY RANGE (b);
         CREATE TABLE prt2_adv_p1 PARTITION OF prt2_adv FOR VALUES FROM (100) TO (150);
         CREATE TABLE prt2_adv_p2 PARTITION OF prt2_adv FOR VALUES FROM (200) TO (300);
         INSERT INTO prt2_adv SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(100, 149) i;
         INSERT INTO prt2_adv SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(200, 299) i;
         ANALYZE prt2_adv;",
    );
    let inner = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.b, t2.c
         FROM prt1_adv t1 INNER JOIN prt2_adv t2 ON (t1.a = t2.b)
         WHERE t1.b = 0 ORDER BY t1.a, t2.b",
    );
    let p1_pos = inner.iter().position(|l| l.contains("prt1_adv_p1")).expect("p1 in inner plan");
    let p2_pos = inner.iter().position(|l| l.contains("prt1_adv_p2")).expect("p2 in inner plan");
    assert!(p1_pos < p2_pos, "INNER JOIN matched range [100, 150) must precede [200, 300), got {inner:?}");

    let left = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.b, t2.c
         FROM prt1_adv t1 LEFT JOIN prt2_adv t2 ON (t1.a = t2.b)
         WHERE t1.b = 0 ORDER BY t1.a, t2.b",
    );
    let lp1 = left.iter().position(|l| l.contains("prt1_adv_p1")).expect("p1 in left plan");
    let lp2 = left.iter().position(|l| l.contains("prt1_adv_p2")).expect("p2 in left plan");
    assert!(lp2 < lp1, "LEFT JOIN must keep default prt1_adv_p1 trailing, got {left:?}");
}

#[test]
fn partition_join_full_join_group_by_uses_partitionwise_merge_append() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         SET enable_partitionwise_aggregate = on;
         SET enable_hashjoin = off;
         SET max_parallel_workers_per_gather = 0;
         CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE(a);
         CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600);
         INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0;
         ANALYZE prt1;
         CREATE TABLE prt2 (a int, b int, c varchar) PARTITION BY RANGE(b);
         CREATE TABLE prt2_p1 PARTITION OF prt2 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt2_p2 PARTITION OF prt2 FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt2_p3 PARTITION OF prt2 FOR VALUES FROM (500) TO (600);
         INSERT INTO prt2 SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 3 = 0;
         ANALYZE prt2;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, b FROM prt1 FULL JOIN prt2 p2(b,a,c) USING(a,b)
         WHERE a BETWEEN 490 AND 510 GROUP BY 1, 2 ORDER BY 1, 2",
    );
    assert!(plan.iter().any(|l| l.contains("Merge Append")), "expected Merge Append for partitionwise full join grouping, got {plan:?}");
    let groups = plan.iter().filter(|l| l.trim().ends_with("Group")).count();
    assert!(groups >= 3, "expected per-partition Group nodes under Merge Append, got {plan:?}");
    let out = rows(
        &mut s,
        "SELECT a, b FROM prt1 FULL JOIN prt2 p2(b,a,c) USING(a,b)
         WHERE a BETWEEN 490 AND 510 GROUP BY 1, 2 ORDER BY 1, 2",
    );
    assert_eq!(out.len(), 14);
    assert_eq!(out.first(), Some(&vec![Datum::Int4(490), Datum::Int4(15)]));
    assert_eq!(out.last(), Some(&vec![Datum::Int4(510), Datum::Int4(10)]));
}

#[test]
fn partition_join_lateral_tablesample_is_partitionwise() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         SET max_parallel_workers_per_gather = 0;
         CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE(a);
         CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600);
         INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0;
         ANALYZE prt1;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM prt1 t1 JOIN LATERAL
         (SELECT * FROM prt1 t2 TABLESAMPLE SYSTEM (t1.a) REPEATABLE(t1.b)) s
         ON t1.a = s.a",
    );
    assert!(plan.first().is_some_and(|l| l.trim() == "Append"), "expected Append root for partitionwise sample scan, got {plan:?}");
    assert_eq!(plan.iter().filter(|l| l.contains("Sample Scan")).count(), 3, "expected 3 Sample Scan children, got {plan:?}");
    assert_eq!(plan.iter().filter(|l| l.contains("Nested Loop")).count(), 3, "expected 3 Nested Loop children, got {plan:?}");
}

#[test]
fn filtered_partitioned_hash_join_hashes_smaller_side() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         SET max_parallel_workers_per_gather = 0;
         CREATE TABLE alpha (a double precision, b int, c text) PARTITION BY RANGE (a);
         CREATE TABLE alpha_neg PARTITION OF alpha FOR VALUES FROM ('-Infinity') TO (0) PARTITION BY RANGE (b);
         CREATE TABLE alpha_pos PARTITION OF alpha FOR VALUES FROM (0) TO (10.0) PARTITION BY LIST (c);
         CREATE TABLE alpha_neg_p1 PARTITION OF alpha_neg FOR VALUES FROM (100) TO (200);
         CREATE TABLE alpha_neg_p2 PARTITION OF alpha_neg FOR VALUES FROM (200) TO (300);
         CREATE TABLE alpha_neg_p3 PARTITION OF alpha_neg FOR VALUES FROM (300) TO (400);
         CREATE TABLE alpha_pos_p1 PARTITION OF alpha_pos FOR VALUES IN ('0001', '0003');
         CREATE TABLE alpha_pos_p2 PARTITION OF alpha_pos FOR VALUES IN ('0004', '0006');
         CREATE TABLE alpha_pos_p3 PARTITION OF alpha_pos FOR VALUES IN ('0008', '0009');
         INSERT INTO alpha_neg SELECT -1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(100, 399) i WHERE i % 10 IN (1, 3, 4, 6, 8, 9);
         INSERT INTO alpha_pos SELECT  1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(100, 399) i WHERE i % 10 IN (1, 3, 4, 6, 8, 9);
         ANALYZE alpha;
         CREATE TABLE beta (a double precision, b int, c text) PARTITION BY RANGE (a);
         CREATE TABLE beta_neg PARTITION OF beta FOR VALUES FROM (-10.0) TO (0) PARTITION BY RANGE (b);
         CREATE TABLE beta_pos PARTITION OF beta FOR VALUES FROM (0) TO ('Infinity') PARTITION BY LIST (c);
         CREATE TABLE beta_neg_p1 PARTITION OF beta_neg FOR VALUES FROM (100) TO (150);
         CREATE TABLE beta_neg_p2 PARTITION OF beta_neg FOR VALUES FROM (200) TO (300);
         CREATE TABLE beta_neg_p3 PARTITION OF beta_neg FOR VALUES FROM (350) TO (500);
         CREATE TABLE beta_pos_p1 PARTITION OF beta_pos FOR VALUES IN ('0002', '0003');
         CREATE TABLE beta_pos_p2 PARTITION OF beta_pos FOR VALUES IN ('0004', '0006');
         CREATE TABLE beta_pos_p3 PARTITION OF beta_pos FOR VALUES IN ('0007', '0009');
         INSERT INTO beta_neg SELECT -1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(100, 149) i WHERE i % 10 IN (2, 3, 4, 6, 7, 9);
         INSERT INTO beta_neg SELECT -1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(200, 299) i WHERE i % 10 IN (2, 3, 4, 6, 7, 9);
         INSERT INTO beta_neg SELECT -1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(350, 499) i WHERE i % 10 IN (2, 3, 4, 6, 7, 9);
         INSERT INTO beta_pos SELECT  1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(100, 149) i WHERE i % 10 IN (2, 3, 4, 6, 7, 9);
         INSERT INTO beta_pos SELECT  1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(200, 299) i WHERE i % 10 IN (2, 3, 4, 6, 7, 9);
         INSERT INTO beta_pos SELECT  1.0, i, to_char(i % 10, 'FM0000') FROM generate_series(350, 499) i WHERE i % 10 IN (2, 3, 4, 6, 7, 9);
         ANALYZE beta;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.*, t2.* FROM alpha t1 INNER JOIN beta t2 ON (t1.a = t2.a AND t1.b = t2.b)
         WHERE t1.b >= 125 AND t1.b < 225 ORDER BY t1.a, t1.b",
    );
    assert!(
        plan.iter().any(|l| l.contains("Hash Cond: ((t2_4.a = t1_4.a) AND (t2_4.b = t1_4.b))")
            || l.contains("Hash Cond: ((t2_")),
        "expected beta_pos probed against hashed alpha_pos, got {plan:?}"
    );
    let hash_pos = plan.iter().rposition(|l| l.trim() == "->  Hash").expect("last Hash node");
    let alpha_pos = plan.iter().position(|l| l.contains("alpha_pos_p1")).expect("alpha_pos_p1");
    assert!(alpha_pos > hash_pos, "smaller filtered alpha_pos must be under Hash, got {plan:?}");
}
