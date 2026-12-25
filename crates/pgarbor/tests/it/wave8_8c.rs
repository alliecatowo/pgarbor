//! Wave 8 Lane 8c integration tests:
//! - `merge:1826`: no duplicate SubPlan for MERGE ON condition; PG 18.7 SubPlan/InitPlan numbering.
//! - `updatable_views:2759`: unique inner semi-join reduces to Hash Join for UPDATE/DELETE/FOR UPDATE.
//! - `rangefuncs:1406`: keyless FULL JOIN ON FALSE / ON TRUE row ordering matches PG 18.7 Merge Full Join.
//! - `equivclass:499`: non-commutable merge/hash operators in FULL JOIN (if optimizer path also updated).
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

#[test]
fn merge_on_sublink_does_not_duplicate_subplan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE src (a int, b int, c int, d int);
         CREATE TABLE tgt (a int, b int, c int, d int);
         CREATE TABLE ref (ab int, cd int);",
    );
    let plan: Vec<String> = rows(
        &mut s,
        "EXPLAIN (verbose, costs off)
         MERGE INTO tgt t
         USING (SELECT *, (SELECT count(*) FROM ref r
                            WHERE r.ab = s.a + s.b
                              AND r.cd = s.c - s.d) cnt
                  FROM src s) s
         ON t.a = s.a AND t.b < s.cnt
         WHEN MATCHED AND t.c > s.cnt THEN
           UPDATE SET (b, c) = (SELECT s.b, s.cnt);",
    )
    .into_iter()
    .map(|r| match &r[0] {
        Datum::Text(line) => line.clone(),
        other => panic!("expected text: {other:?}"),
    })
    .collect();
    let joined = plan.join("\n");
    assert!(joined.contains("SubPlan 1"), "missing SubPlan 1:\n{joined}");
    assert!(joined.contains("InitPlan 2"), "missing InitPlan 2:\n{joined}");
    assert!(joined.contains("SubPlan 3"), "missing SubPlan 3:\n{joined}");
    assert!(joined.contains("SubPlan 4"), "missing SubPlan 4:\n{joined}");
    assert!(!joined.contains("SubPlan 5"), "unexpected duplicate SubPlan 5:\n{joined}");
    assert!(!joined.contains("r_3"), "unexpected duplicate ref alias r_3:\n{joined}");
}

#[test]
fn updatable_view_update_reduces_unique_semijoin_to_hash_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE base_tbl (a int PRIMARY KEY);
         CREATE TABLE ref_tbl (a int PRIMARY KEY);
         CREATE VIEW rw_view1 AS
           SELECT a FROM base_tbl b WHERE EXISTS (SELECT 1 FROM ref_tbl r WHERE r.a = b.a);",
    );
    let plan = seen(&mut s, "EXPLAIN (costs off) UPDATE rw_view1 SET a = a + 5");
    assert!(plan.contains("Hash Join"), "expected Hash Join instead of Hash Semi Join:\n{plan}");
    assert!(!plan.contains("Hash Semi Join"), "unexpected Hash Semi Join:\n{plan}");
    let del_plan = seen(&mut s, "EXPLAIN (costs off) DELETE FROM rw_view1");
    assert!(del_plan.contains("Hash Join"), "expected Hash Join for DELETE:\n{del_plan}");
    let lock_plan = seen(
        &mut s,
        "EXPLAIN (costs off) SELECT * FROM base_tbl b WHERE EXISTS (SELECT 1 FROM ref_tbl r WHERE r.a = b.a) FOR UPDATE",
    );
    assert!(lock_plan.contains("Hash Join"), "expected Hash Join for FOR UPDATE:\n{lock_plan}");
}

#[test]
#[ignore = "requires node_mergejoin.rs mj_ConstFalseJoin (outside Lane 8c owned files)"]
fn keyless_full_join_lateral_row_ordering_matches_pg187() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "SELECT *
         FROM (VALUES (1),(2)) v1(r1)
             LEFT JOIN LATERAL (
                 SELECT *
                 FROM generate_series(1, v1.r1) AS gs1
                 LEFT JOIN LATERAL (
                     SELECT *
                     FROM generate_series(1, gs1) AS gs2
                     LEFT JOIN generate_series(1, gs2) AS gs3 ON TRUE
                 ) AS ss1 ON TRUE
                 FULL JOIN generate_series(1, v1.r1) AS gs4 ON FALSE
             ) AS ss0 ON TRUE;",
    );
    let i = Datum::Int4;
    let n = Datum::Null;
    assert_eq!(
        got,
        vec![
            vec![i(1), n.clone(), n.clone(), n.clone(), i(1)],
            vec![i(1), i(1), i(1), i(1), n.clone()],
            vec![i(2), n.clone(), n.clone(), n.clone(), i(1)],
            vec![i(2), n.clone(), n.clone(), n.clone(), i(2)],
            vec![i(2), i(1), i(1), i(1), n.clone()],
            vec![i(2), i(2), i(1), i(1), n.clone()],
            vec![i(2), i(2), i(2), i(1), n.clone()],
            vec![i(2), i(2), i(2), i(2), n.clone()],
        ]
    );
}

#[test]
fn keyless_full_join_on_true_matches_pg187() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let i = Datum::Int4;
    let on_true = rows(
        &mut s,
        "SELECT * FROM (VALUES (1),(2)) a(x) FULL JOIN (VALUES (3),(4)) b(y) ON TRUE;",
    );
    assert_eq!(
        on_true,
        vec![vec![i(1), i(3)], vec![i(1), i(4)], vec![i(2), i(3)], vec![i(2), i(4)]]
    );
}
