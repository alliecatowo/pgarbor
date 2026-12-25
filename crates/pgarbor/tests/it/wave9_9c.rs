//! Wave 9 Lane 9c integration tests:
//! - `rangefuncs:1406`: keyless `FULL JOIN ... ON FALSE` via `MergeJoinOp` `mj_ConstFalseJoin`.
//! - `merge:1835,1856`: `SubPlan 1` renders under `Hash Join` (not `Merge`) and `SubPlan 4`
//!   renders before `SubPlan 3` under `Merge`.
//! - `partition_prune:4878,4918`: `MERGE` source `INNER JOIN` drops the pulled-up one-row
//!   `Result`, and source scans of the same partition leaf OID do not keep pruned `Merge on`.
//! - `select_parallel:156`: `SubPlan 2` (targetlist) renders before `SubPlan 1` (aggregate arg).
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.clone(),
            other => panic!("expected text line, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn rangefuncs_1406_keyless_full_join_lateral_matches_pg187() {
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
fn merge_1835_subplan_under_hash_join_and_action_order() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE src (a int, b int, c int, d int);
         CREATE TABLE tgt (a int, b int, c int, d int);
         CREATE TABLE ref (ab int, cd int);",
    );
    let text = explain_lines(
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
    );
    let p_hj = text.find("->  Hash Join").expect("Hash Join");
    let p_s1 = text.find("        SubPlan 1").expect("SubPlan 1 under Hash Join");
    let p_s4 = text.find("  SubPlan 4").expect("SubPlan 4 under Merge");
    let p_s3 = text.find("  SubPlan 3").expect("SubPlan 3 under Merge");
    assert!(p_hj < p_s1 && p_s1 < p_s4 && p_s4 < p_s3, "unexpected plan:\n{text}");
    assert!(text.contains("InitPlan 2"), "missing InitPlan 2:\n{text}");
    assert!(!text.contains("SubPlan 5"), "unexpected duplicate SubPlan 5:\n{text}");
}

#[test]
fn partition_prune_4878_and_4918_merge_source_prunes_one_row_and_target_members() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION stable_one() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql STABLE;
         CREATE TABLE part_abc (a int, b text, c bool) PARTITION BY LIST (a);
         CREATE TABLE part_abc_1 PARTITION OF part_abc FOR VALUES IN (1);
         CREATE TABLE part_abc_2 PARTITION OF part_abc FOR VALUES IN (2);
         CREATE VIEW part_abc_view AS SELECT * FROM part_abc WHERE b <> 'a' WITH CHECK OPTION;
         CREATE TABLE part_abc_log (action text, a int, b text, c bool);
         INSERT INTO part_abc VALUES (2, 'c', true);",
    );
    let q1 = explain_lines(
        &mut s,
        "EXPLAIN (costs off)
         MERGE INTO part_abc_view pt
         USING (SELECT stable_one() + 1 AS pid) AS q JOIN part_abc_2 pt2 ON (q.pid = pt2.a)
         ON pt.a = stable_one() + 2
         WHEN NOT MATCHED THEN INSERT VALUES (1, 'd', false) RETURNING pt.a;",
    );
    assert!(!q1.contains("Merge on part_abc_2"), "unexpected Merge on part_abc_2:\n{q1}");
    assert!(!q1.contains("Result"), "expected OneRow Result dropped:\n{q1}");
    assert!(q1.contains("Subplans Removed: 2"), "expected Subplans Removed: 2:\n{q1}");

    let q2 = explain_lines(
        &mut s,
        "EXPLAIN (costs off)
         WITH t AS (
           MERGE INTO part_abc_view pt
           USING (SELECT stable_one() + 1 AS pid) AS q JOIN part_abc_2 pt2 ON (q.pid = pt2.a)
           ON pt.a = stable_one() + 2
           WHEN NOT MATCHED THEN INSERT VALUES (1, 'd', false) RETURNING merge_action(), pt.*
         )
         INSERT INTO part_abc_log SELECT * FROM t RETURNING *;",
    );
    assert!(!q2.contains("Merge on part_abc_2"), "unexpected Merge on part_abc_2:\n{q2}");
    assert!(!q2.contains("Result"), "expected OneRow Result dropped:\n{q2}");
    assert!(q2.contains("Subplans Removed: 2"), "expected Subplans Removed: 2:\n{q2}");
}

#[test]
fn select_parallel_156_subplan_2_before_subplan_1() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE part_pa_test(a int, b int) PARTITION BY RANGE(a);
         CREATE TABLE part_pa_test_p1 PARTITION OF part_pa_test FOR VALUES FROM (minvalue) TO (0);
         CREATE TABLE part_pa_test_p2 PARTITION OF part_pa_test FOR VALUES FROM (0) TO (maxvalue);",
    );
    let text = explain_lines(
        &mut s,
        "EXPLAIN (costs off)
         SELECT (SELECT max((SELECT pa1.b FROM part_pa_test pa1 WHERE pa1.a = pa2.a)))
         FROM part_pa_test pa2;",
    );
    let p_s2 = text.find("  SubPlan 2").expect("SubPlan 2");
    let p_s1 = text.find("  SubPlan 1").expect("SubPlan 1");
    assert!(p_s2 < p_s1, "expected SubPlan 2 before SubPlan 1:\n{text}");
}
