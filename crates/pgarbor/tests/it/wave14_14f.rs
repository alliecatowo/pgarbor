//! Wave 14 Lane 14F integration tests:
//! - `subselect:3194`: `stringu1::name IN (VALUES('RFAAAA'), ('VJAAAA'))` uses `Bitmap Heap Scan`
//!   over `Bitmap Index Scan on onek_stringu1` with exact `Recheck Cond` / `Index Cond`.
//! - Overlong (>63-byte) `text[]` elements compared against a `name` btree index never truncate
//!   into false matches.
//! - `join:7355`, `join:7370`, `join:7391`: subquery `DISTINCT` / `GROUP BY` uniqueness and row
//!   estimation match PG 18.7 (`selfuncs.c:5880-5925`), selecting `Merge Right Join` for
//!   multi-column `GROUP BY` / `DISTINCT` and `Sort -> Hash Left Join` for single-column
//!   `DISTINCT ON` with SRF.

use crate::support::{execute, rows, seen, session};
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn subselect_name_any_text_array_uses_bitmap_index_scan_and_rejects_overlong() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w14f_subselect.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE onek (
            unique1 int4, unique2 int4, two int4, four int4, ten int4, twenty int4,
            hundred int4, thousand int4, twothousand int4, fivethous int4, tenthous int4,
            odd int4, even int4, stringu1 name, stringu2 name, string4 name
        )",
    );
    execute(
        &mut s,
        "INSERT INTO onek
         SELECT i, i, i%2, i%4, i%10, i%20, i%100, i%1000, i%2000, i%5000, i%10000,
                (i%20)*2+1, (i%20)*2, md5(i::text), 'T' || i, 'U' || i
         FROM generate_series(1, 1000) i",
    );
    execute(&mut s, "CREATE INDEX onek_stringu1 ON onek USING btree(stringu1 name_ops)");
    execute(&mut s, "ANALYZE onek");

    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT unique1, stringu1 FROM onek WHERE stringu1::name IN (VALUES('RFAAAA'), ('VJAAAA'))",
    );
    assert_eq!(
        plan,
        "Bitmap Heap Scan on onek\n  Recheck Cond: (stringu1 = ANY ('{RFAAAA,VJAAAA}'::text[]))\n  ->  Bitmap Index Scan on onek_stringu1\n        Index Cond: (stringu1 = ANY ('{RFAAAA,VJAAAA}'::text[]))"
    );

    execute(&mut s, "CREATE TABLE overlong (n name)");
    execute(&mut s, "INSERT INTO overlong VALUES (repeat('a', 63)), ('ok')");
    execute(&mut s, "CREATE INDEX overlong_n ON overlong USING btree(n name_ops)");
    execute(&mut s, "ANALYZE overlong");
    assert_eq!(
        seen(&mut s, "SELECT n FROM overlong WHERE n = ANY (ARRAY[repeat('a', 64), 'ok']::text[]) ORDER BY n"),
        "ok"
    );
    assert_eq!(
        seen(&mut s, "SELECT count(*) FROM overlong WHERE n = ANY (ARRAY[repeat('a', 64)]::text[])"),
        "0"
    );
    drop(s);
    db.close().expect("close");
    drop(db);
}

#[test]
fn join_subquery_distinct_and_group_by_match_pg187_plans() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w14f_join.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int PRIMARY KEY, c_id int)");
    execute(&mut s, "CREATE TABLE d (a int, b int)");
    execute(&mut s, "INSERT INTO b VALUES (0, 0), (1, NULL)");
    execute(&mut s, "INSERT INTO d VALUES (1, 3), (2, 2), (3, 1)");

    let p_7355 = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT d.* FROM d LEFT JOIN (SELECT * FROM b GROUP BY b.id, b.c_id) s ON d.a = s.id",
    );
    assert_eq!(
        p_7355,
        "Merge Right Join\n  Merge Cond: (b.id = d.a)\n  ->  Group\n        Group Key: b.id\n        ->  Index Scan using b_pkey on b\n  ->  Sort\n        Sort Key: d.a\n        ->  Seq Scan on d"
    );

    let p_7370 = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT d.* FROM d LEFT JOIN (SELECT DISTINCT * FROM b) s ON d.a = s.id",
    );
    assert_eq!(
        p_7370,
        "Merge Right Join\n  Merge Cond: (b.id = d.a)\n  ->  Unique\n        ->  Sort\n              Sort Key: b.id, b.c_id\n              ->  Seq Scan on b\n  ->  Sort\n        Sort Key: d.a\n        ->  Seq Scan on d"
    );

    let p_7391 = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT d.* FROM d LEFT JOIN (SELECT DISTINCT ON (id) id, generate_series(1, 2) AS g FROM b ORDER BY id) s ON d.a = s.id ORDER BY 1, 2",
    );
    assert_eq!(
        p_7391,
        "Sort\n  Sort Key: d.a, d.b\n  ->  Hash Left Join\n        Hash Cond: (d.a = s.id)\n        ->  Seq Scan on d\n        ->  Hash\n              ->  Subquery Scan on s\n                    ->  ProjectSet\n                          ->  Unique\n                                ->  Index Only Scan using b_pkey on b"
    );

    assert_eq!(
        seen(
            &mut s,
            "SELECT d.* FROM d LEFT JOIN (SELECT DISTINCT ON (id) id, generate_series(1, 2) AS g FROM b ORDER BY id) s ON d.a = s.id ORDER BY 1, 2"
        ),
        "1|3; 1|3; 2|2; 3|1"
    );
    drop(s);
    db.close().expect("close");
    drop(db);
}

/// `stats_ext:3563`: `logical_rows` uses `join_size::groups` for `LogicalNode::Aggregate` so a
/// single-column `GROUP BY` subquery reports its analyzed distinct count (1000, not the 200 cap).
#[test]
fn stats_ext_3563_grouped_subquery_unique_join_rows() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE grouping_unique (x integer);
         INSERT INTO grouping_unique (x) SELECT gs FROM generate_series(1, 1000) AS gs;
         ANALYZE grouping_unique;",
    );
    let plan = explain_lines(
        &mut s,
        "EXPLAIN
         SELECT * FROM generate_series(1, 1) t1 LEFT JOIN (
           SELECT x FROM grouping_unique t2 GROUP BY x) AS q1
         ON t1.t1 = q1.x",
    );
    let first = plan.lines().next().unwrap_or_default();
    assert!(first.contains("rows=1 "), "expected top join rows=1, got:\n{plan}");
    drop(s);
    db.close().expect("close");
    drop(db);
}
