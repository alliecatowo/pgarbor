//! Wave 7H integration tests covering partition pruning, partitionwise joins,
//! fractional append/merge-append paths, disjoint merge-join scansel, and
//! lateral parallel safety.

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
fn partition_join_disjoint_range_mergejoin_scansel_picks_hash_join() {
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
         CREATE INDEX iprt1_p1_a ON prt1_p1(a);
         CREATE INDEX iprt1_p2_a ON prt1_p2(a);
         CREATE INDEX iprt1_p3_a ON prt1_p3(a);
         ANALYZE prt1;
         CREATE TABLE prt2 (a int, b int, c varchar) PARTITION BY RANGE(b);
         CREATE TABLE prt2_p1 PARTITION OF prt2 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt2_p2 PARTITION OF prt2 FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt2_p3 PARTITION OF prt2 FOR VALUES FROM (500) TO (600);
         INSERT INTO prt2 SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 3 = 0;
         CREATE INDEX iprt2_p1_b ON prt2_p1(b);
         CREATE INDEX iprt2_p2_b ON prt2_p2(b);
         CREATE INDEX iprt2_p3_b ON prt2_p3(b);
         ANALYZE prt2;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.b, t2.c FROM prt1 t1, prt2 t2
         WHERE t1.a = t2.a AND t1.a = t2.b ORDER BY t1.a, t2.b",
    );
    assert!(plan.iter().any(|l| l.trim() == "->  Append"), "expected Append under Sort, got {plan:?}");
    assert!(!plan.iter().any(|l| l.contains("Merge Append")), "unexpected Merge Append: {plan:?}");
    let hash_joins = plan.iter().filter(|l| l.contains("Hash Join")).count();
    assert_eq!(hash_joins, 2, "expected Hash Join on prt1_p2 and prt1_p3, got {plan:?}");
    let out = rows(
        &mut s,
        "SELECT t1.a, t1.c, t2.b, t2.c FROM prt1 t1, prt2 t2
         WHERE t1.a = t2.a AND t1.a = t2.b ORDER BY t1.a, t2.b",
    );
    assert_eq!(out.len(), 5);
}

#[test]
fn partition_join_null_partition_not_paired_on_inner_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         CREATE TABLE plt1_adv (a int, b int, c text) PARTITION BY LIST (c);
         CREATE TABLE plt1_adv_p1 PARTITION OF plt1_adv FOR VALUES IN ('0000', '0001');
         CREATE TABLE plt1_adv_p2 PARTITION OF plt1_adv FOR VALUES IN ('0002');
         CREATE TABLE plt1_adv_extra PARTITION OF plt1_adv FOR VALUES IN (NULL);
         CREATE TABLE plt2_adv (a int, b int, c text) PARTITION BY LIST (c);
         CREATE TABLE plt2_adv_p1 PARTITION OF plt2_adv FOR VALUES IN ('0000');
         CREATE TABLE plt2_adv_p2 PARTITION OF plt2_adv FOR VALUES IN ('0002', '0003');
         CREATE TABLE plt2_adv_extra PARTITION OF plt2_adv FOR VALUES IN (NULL);
         ANALYZE plt1_adv;
         ANALYZE plt2_adv;",
    );
    let inner = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.a, t2.c
         FROM plt1_adv t1 INNER JOIN plt2_adv t2 ON (t1.a = t2.a AND t1.c = t2.c)
         WHERE t1.b < 10 ORDER BY t1.a",
    );
    assert!(
        !inner.iter().any(|l| l.contains("plt1_adv_extra") || l.contains("plt2_adv_extra")),
        "INNER JOIN must not pair NULL partitions, got {inner:?}"
    );
    let left = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.a, t2.c
         FROM plt1_adv t1 LEFT JOIN plt2_adv t2 ON (t1.a = t2.a AND t1.c = t2.c)
         WHERE t1.b < 10 ORDER BY t1.a",
    );
    assert!(
        left.iter().any(|l| l.contains("plt1_adv_extra")) && left.iter().any(|l| l.contains("plt2_adv_extra")),
        "LEFT JOIN should still pair NULL partitions, got {left:?}"
    );
}

#[test]
fn partition_join_default_partition_trails_non_default() {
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
         ANALYZE prt2_adv;
         CREATE TABLE prt3_adv (a int, b int, c varchar) PARTITION BY RANGE (a);
         CREATE TABLE prt3_adv_p1 PARTITION OF prt3_adv FOR VALUES FROM (200) TO (300);
         CREATE TABLE prt3_adv_p2 PARTITION OF prt3_adv FOR VALUES FROM (300) TO (400);
         INSERT INTO prt3_adv SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(200, 399) i;
         ANALYZE prt3_adv;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.b, t2.c, t3.a, t3.c
         FROM prt1_adv t1 LEFT JOIN prt2_adv t2 ON (t1.a = t2.b)
         LEFT JOIN prt3_adv t3 ON (t1.a = t3.a) WHERE t1.b = 0 ORDER BY t1.a, t2.b, t3.a",
    );
    let p2_pos = plan.iter().position(|l| l.contains("prt1_adv_p2")).expect("p2 in plan");
    let p1_pos = plan.iter().position(|l| l.contains("prt1_adv_p1")).expect("p1 in plan");
    assert!(p2_pos < p1_pos, "non-default prt1_adv_p2 must appear before default prt1_adv_p1, got {plan:?}");
}

#[test]
fn partition_join_fractional_merge_append_and_append() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         SET max_parallel_workers_per_gather = 0;
         CREATE TABLE fract_t (id int, x text, y text) PARTITION BY RANGE (id);
         CREATE TABLE fract_t0 PARTITION OF fract_t FOR VALUES FROM (0) TO (1000);
         CREATE TABLE fract_t1 PARTITION OF fract_t FOR VALUES FROM (1000) TO (2000);
         INSERT INTO fract_t (id) SELECT generate_series(0, 1999);
         CREATE INDEX fract_t0_pkey ON fract_t0 (id);
         CREATE INDEX fract_t1_pkey ON fract_t1 (id);
         ANALYZE fract_t;
         CREATE TABLE pht1 (a int, b int, c int) PARTITION BY HASH (a);
         CREATE TABLE pht1_p1 PARTITION OF pht1 FOR VALUES WITH (MODULUS 3, REMAINDER 0);
         CREATE TABLE pht1_p2 PARTITION OF pht1 FOR VALUES WITH (MODULUS 3, REMAINDER 1);
         CREATE TABLE pht1_p3 PARTITION OF pht1 FOR VALUES WITH (MODULUS 3, REMAINDER 2);
         INSERT INTO pht1 SELECT i, i, i % 100 FROM generate_series(1, 1000) i;
         CREATE INDEX pht1_p1_c_idx ON pht1_p1 (c);
         CREATE INDEX pht1_p2_c_idx ON pht1_p2 (c);
         CREATE INDEX pht1_p3_c_idx ON pht1_p3 (c);
         ANALYZE pht1;",
    );
    let fract = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT x.id, y.id FROM fract_t x LEFT JOIN fract_t y USING (id)
         ORDER BY x.id DESC LIMIT 10",
    );
    assert!(fract.iter().any(|l| l.contains("Merge Append")), "expected Merge Append, got {fract:?}");
    assert!(fract.iter().any(|l| l.contains("Nested Loop Left Join")), "expected Nested Loop Left Join, got {fract:?}");
    assert!(fract.iter().any(|l| l.contains("Index Only Scan Backward")), "expected Index Only Scan Backward, got {fract:?}");

    let pht_1 = explain_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM pht1 p1 JOIN pht1 p2 USING (c) LIMIT 1");
    assert!(pht_1.iter().any(|l| l.contains("Nested Loop")), "LIMIT 1 should use Nested Loop, got {pht_1:?}");
    assert!(!pht_1.iter().any(|l| l.contains("Memoize")), "LIMIT 1 should use Materialize, got {pht_1:?}");

    let pht_100 = explain_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM pht1 p1 JOIN pht1 p2 USING (c) LIMIT 100");
    assert!(pht_100.iter().any(|l| l.contains("Memoize")), "LIMIT 100 should use Memoize+Index Scan, got {pht_100:?}");

    let pht_1000 = explain_lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM pht1 p1 JOIN pht1 p2 USING (c) LIMIT 1000");
    assert!(pht_1000.iter().any(|l| l.contains("Hash Join")), "LIMIT 1000 should use Hash Join, got {pht_1000:?}");
}

#[test]
fn partition_prune_lateral_planned_node_not_parallel_safe() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET parallel_setup_cost = 0;
         SET min_parallel_table_scan_size = 0;
         SET max_parallel_workers_per_gather = 2;
         CREATE TABLE mc2p (a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE mc2p1 PARTITION OF mc2p FOR VALUES FROM (1, 1) TO (1, 2);
         CREATE TABLE mc2p2 PARTITION OF mc2p FOR VALUES FROM (1, 2) TO (2, 1);
         CREATE TABLE mc2p_default PARTITION OF mc2p DEFAULT;
         CREATE TABLE mc3p (a int, b int, c int) PARTITION BY RANGE (a, b, c);
         CREATE TABLE mc3p0 PARTITION OF mc3p FOR VALUES FROM (1, 1, 1) TO (1, 2, 2);
         CREATE TABLE mc3p1 PARTITION OF mc3p FOR VALUES FROM (1, 2, 2) TO (2, 1, 1);
         CREATE TABLE mc3p_default PARTITION OF mc3p DEFAULT;
         ANALYZE mc2p;
         ANALYZE mc3p;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM mc2p t1,
         LATERAL (SELECT count(*) FROM mc3p t2 WHERE t2.a = t1.b AND abs(t2.b) = 1 AND t2.c = 1) s
         WHERE t1.a = 1",
    );
    let gather_pos = plan.iter().position(|l| l.contains("Gather"));
    let nl_pos = plan.iter().position(|l| l.contains("Nested Loop")).expect("Nested Loop in plan");
    if let Some(g) = gather_pos {
        assert!(g > nl_pos, "Gather must not sit above lateral Nested Loop, got {plan:?}");
    }
}

#[test]
fn join_semi_single_rel_qual_prunes_partition() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "SET enable_partitionwise_join = on;
         CREATE TABLE p (a int) PARTITION BY RANGE (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20);
         INSERT INTO p SELECT i FROM generate_series(0, 19) i;
         ANALYZE p;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM p t1 WHERE EXISTS (SELECT 1 FROM p t2 WHERE t1.a = t2.a AND t1.a = 1)",
    );
    assert!(plan.iter().any(|l| l.contains("p1")), "expected p1 in plan, got {plan:?}");
    assert!(!plan.iter().any(|l| l.contains("p2")), "p2 should be pruned in SEMI join, got {plan:?}");
    assert_eq!(
        rows(&mut s, "SELECT * FROM p t1 WHERE EXISTS (SELECT 1 FROM p t2 WHERE t1.a = t2.a AND t1.a = 1)"),
        vec![vec![Datum::Int4(1)]]
    );
}
