//! Integration tests for Wave 13 Lane 13G (`pgarbor-plan` bitmap/index/cost parity):
//! - `join:5354,5380,5400`: grouped `BitmapOr` retains flattened `Filter:` on `Bitmap Heap Scan`
//!   while ungrouped nested `OR` flattens `Recheck Cond:` with no `Filter:`.
//! - `join:11483`: `rescan_bhs` selects whole-index `Bitmap Heap Scan` when `enable_seqscan = off`
//!   and `enable_indexscan = off`, keeps `Seq Scan` with default GUCs, and preserves
//!   `btree_index:529` (`pg_proc` `ilike 'ri%foo' order by 1`).
//! - `join:6633`: unpulled `ANY` / `EXISTS` / `ALL` `SubPlan` selectivity defaults to PG 18.7's `0.5`
//!   (`clause_selectivity_ext`).

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;

fn plan_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn bitmap_or_retains_flattened_filter_for_grouped_arms() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave13_13g_bitmap_or.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tenk1 (unique1 int, unique2 int, hundred int)");
    execute(&mut s, "CREATE INDEX tenk1_unique1 ON tenk1 (unique1)");
    execute(&mut s, "CREATE INDEX tenk1_unique2 ON tenk1 (unique2)");
    execute(&mut s, "CREATE INDEX tenk1_hundred ON tenk1 (hundred)");
    execute(
        &mut s,
        "INSERT INTO tenk1 SELECT i, (i * 7) % 10000, i % 100 FROM generate_series(0, 9999) i",
    );
    execute(&mut s, "ANALYZE tenk1");

    let p1 = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM tenk1 a JOIN tenk1 b ON (a.unique1 = 1 AND b.unique1 = 2) OR ((a.unique2 = 3 OR a.unique2 = 7) AND b.hundred = 4)",
    );
    assert!(
        p1.contains("Recheck Cond: ((unique1 = 1) OR ((unique2 = 3) OR (unique2 = 7)))"),
        "expected grouped Recheck Cond in:\n{p1}"
    );
    assert!(
        p1.contains("Filter: ((unique1 = 1) OR (unique2 = 3) OR (unique2 = 7))"),
        "expected flattened Filter on grouped BitmapOr in:\n{p1}"
    );
    assert!(
        p1.contains("Recheck Cond: ((unique1 = 2) OR (hundred = 4))"),
        "expected ungrouped Recheck Cond for b in:\n{p1}"
    );
    assert_eq!(
        p1.lines().filter(|l| l.trim_start().starts_with("Filter:")).count(),
        1,
        "only grouped BitmapOr on a should retain Filter:\n{p1}"
    );

    let p2 = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM tenk1 a JOIN tenk1 b ON (a.unique1 < 20 OR a.unique1 = 3 OR a.unique1 = 1 AND b.unique1 = 2) OR ((a.unique2 = 3 OR a.unique2 = 7) AND b.hundred = 4)",
    );
    assert!(
        p2.contains("Recheck Cond: ((unique1 < 20) OR ((unique1 = 3) OR (unique1 = 1)) OR ((unique2 = 3) OR (unique2 = 7)))"),
        "expected grouped 5-arm Recheck Cond in:\n{p2}"
    );
    assert!(
        p2.contains("Filter: ((unique1 < 20) OR (unique1 = 3) OR (unique1 = 1) OR (unique2 = 3) OR (unique2 = 7))"),
        "expected flattened 5-arm Filter in:\n{p2}"
    );

    let p3 = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM tenk1 WHERE (unique1 = 1 OR (unique2 = 3 OR hundred = 4))",
    );
    assert!(
        p3.contains("Recheck Cond: ((unique1 = 1) OR (unique2 = 3) OR (hundred = 4))"),
        "expected flattened ungrouped Recheck Cond in:\n{p3}"
    );
    assert!(
        !p3.contains("Filter:"),
        "ungrouped nested OR should not retain Filter:\n{p3}"
    );

    drop(s);
    db.close().expect("close");
    drop(db);
}

#[test]
fn rescan_bhs_uses_whole_index_bitmap_without_regressing_btree_index_529() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave13_13g_rescan_bhs.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE rescan_bhs (a int)");
    execute(&mut s, "INSERT INTO rescan_bhs VALUES (1), (2)");
    execute(&mut s, "CREATE INDEX ON rescan_bhs (a)");

    execute(&mut s, "SET enable_seqscan = off");
    execute(&mut s, "SET enable_indexscan = off");
    let p_off = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM rescan_bhs t1 LEFT JOIN rescan_bhs t2 ON t1.a IN (SELECT a FROM rescan_bhs t3 WHERE t2.a > 1)",
    );
    assert_eq!(
        p_off.matches("Bitmap Heap Scan on rescan_bhs").count(),
        3,
        "expected 3 Bitmap Heap Scans for rescan_bhs:\n{p_off}"
    );
    assert_eq!(
        p_off.matches("Bitmap Index Scan on rescan_bhs_a_idx").count(),
        3,
        "expected 3 Bitmap Index Scans for rescan_bhs:\n{p_off}"
    );
    assert!(!p_off.contains("Disabled: true"), "unexpected Disabled flag:\n{p_off}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT * FROM rescan_bhs t1 LEFT JOIN rescan_bhs t2 ON t1.a IN (SELECT a FROM rescan_bhs t3 WHERE t2.a > 1) ORDER BY 1, 2"
        ),
        vec![
            vec![Datum::Int4(1), Datum::Int4(2)],
            vec![Datum::Int4(2), Datum::Int4(2)],
        ]
    );

    let p_proc = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT proname FROM pg_proc WHERE proname ilike 'ri%foo' ORDER BY 1",
    );
    assert!(
        p_proc.contains("Seq Scan on pg_proc") && p_proc.contains("Disabled: true"),
        "expected Seq Scan Disabled on btree_index:529:\n{p_proc}"
    );

    execute(&mut s, "RESET enable_seqscan");
    execute(&mut s, "RESET enable_indexscan");
    let p_default = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM rescan_bhs t1 LEFT JOIN rescan_bhs t2 ON t1.a IN (SELECT a FROM rescan_bhs t3 WHERE t2.a > 1)",
    );
    assert_eq!(
        p_default.matches("Seq Scan on rescan_bhs").count(),
        3,
        "expected Seq Scans under default GUCs:\n{p_default}"
    );

    drop(s);
    db.close().expect("close");
    drop(db);
}

#[test]
fn unpulled_subplan_selectivity_defaults_to_half() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave13_13g_subplan_sel.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE onek (unique1 int, unique2 int)");
    execute(&mut s, "CREATE INDEX onek_unique1 ON onek (unique1)");
    execute(&mut s, "CREATE INDEX onek_unique2 ON onek (unique2)");
    execute(&mut s, "INSERT INTO onek SELECT i, (i * 7) % 1000 FROM generate_series(0, 999) i");
    execute(&mut s, "ANALYZE onek");
    execute(&mut s, "CREATE TABLE int8_tbl (q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789)",
    );
    execute(&mut s, "ANALYZE int8_tbl");

    let p_exists = plan_text(
        &mut s,
        "EXPLAIN SELECT * FROM onek b WHERE EXISTS (SELECT 1 FROM onek c WHERE c.unique1 = b.unique2 AND random() > 0)",
    );
    assert!(p_exists.contains("rows=500"), "expected EXISTS rows=500 in:\n{p_exists}");

    let p_all = plan_text(
        &mut s,
        "EXPLAIN SELECT * FROM onek b WHERE b.unique1 = ALL (SELECT c.unique2 FROM onek c WHERE c.unique1 < b.unique2 AND random() > 0)",
    );
    assert!(p_all.contains("rows=500"), "expected ALL rows=500 in:\n{p_all}");

    let p_join = plan_text(
        &mut s,
        "EXPLAIN SELECT a.unique1, b.unique2 FROM onek a LEFT JOIN onek b ON a.unique1 = b.unique2 WHERE (b.unique2, random() > 0) = ANY (SELECT q1, random() > 0 FROM int8_tbl c WHERE c.q1 < b.unique1)",
    );
    assert!(p_join.contains("rows=500"), "expected join:6633 rows=500 in:\n{p_join}");
    assert!(p_join.contains("Hash Join"), "expected Hash Join on join:6633 in:\n{p_join}");

    drop(s);
    db.close().expect("close");
    drop(db);
}
