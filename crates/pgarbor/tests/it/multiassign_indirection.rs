//! `SET (a[1], b, c.y) = ..`: subscripted and field entries of a multiple-column item, from a row or a
//! sub-SELECT, in UPDATE, ON CONFLICT and MERGE.
use crate::support;
use pgarbor::Database;
use support::*;

#[test]
fn entries_of_a_multiple_column_item_may_be_indirected() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TYPE c AS (x int, y int)",
        "CREATE TABLE t (k int PRIMARY KEY, a int[], b int, c c)",
        "INSERT INTO t VALUES (1, '{1,2}', 0, '(0,0)')",
        "UPDATE t SET (a[1], b, a[2], c.y) = (10, 11, 12, 13)",
        "UPDATE t SET (a[1], b, c.x) = (SELECT 20, b, 30)",
        "INSERT INTO t VALUES (1) ON CONFLICT (k) DO UPDATE SET (a[3], b) = (SELECT 40, 41)",
        "MERGE INTO t USING (VALUES (1, 50)) v (k, n) ON t.k = v.k WHEN MATCHED THEN UPDATE SET (a[4], c.y) = (v.n, 51)",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = format!("{:?}", rows(&mut s, "SELECT '{20,12,40,50}'::int[], 41, ROW(30, 51)::c"));
    assert_eq!(format!("{:?}", rows(&mut s, "SELECT a, b, c FROM t")), expected);
}

#[test]
fn merge_insert_takes_parts_of_a_column() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (k int, a int[])",
        "MERGE INTO t USING (VALUES (1, 2)) v (k, n) ON t.k = v.k WHEN NOT MATCHED THEN INSERT (a[2], k, a[1]) VALUES (v.n, v.k, 3)",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let expected = format!("{:?}", rows(&mut s, "SELECT 1, '{3,2}'::int[]"));
    assert_eq!(format!("{:?}", rows(&mut s, "SELECT k, a FROM t")), expected);
}
