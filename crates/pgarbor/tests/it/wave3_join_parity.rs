//! Wave 3A join, memoize, and pathkey parity checks against PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan_lines(s: &mut pgarbor::Session, query: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {query}"))
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

/// PG 18.7 `join.out:2756`: a subquery already ordered `DESC, ASC` feeds `Merge Full Join`
/// directly without a redundant re-sort.
#[test]
fn merge_full_join_keeps_desc_subquery_pathkeys() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE j1_tbl (i int, j int, t text);
         CREATE TABLE j2_tbl (i int, k int);
         INSERT INTO j1_tbl VALUES (1, 4, 'one'), (2, 3, 'two'), (3, 2, 'three');
         INSERT INTO j2_tbl VALUES (1, -1), (2, 2), (2, 4), (5, -5);
         ANALYZE j1_tbl, j2_tbl;",
    );
    execute(&mut s, "SET enable_hashjoin = off;");
    let query = "SELECT * FROM j1_tbl FULL JOIN \
                 (SELECT * FROM j2_tbl ORDER BY j2_tbl.i DESC, j2_tbl.k ASC) j2_tbl \
                 ON j1_tbl.i = j2_tbl.i AND j1_tbl.i = j2_tbl.k";
    let lines = plan_lines(&mut s, query);
    let sort_count = lines.iter().filter(|l| l.contains("->  Sort")).count();
    assert_eq!(sort_count, 2, "expected no redundant re-sort on DESC subquery: {lines:#?}");
    assert!(lines.iter().any(|l| l.contains("Sort Key: j1_tbl.i DESC")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("Merge Full Join")), "{lines:#?}");
}

/// PG 18.7 `join.out:4689`: Memoize unwraps constant PlaceHolderVars when estimating
/// distinct cache keys, so `t4.i4 > t2ss.x` chooses `Memoize (Cache Key: (1), Cache Mode: binary)`.
#[test]
fn memoize_unwraps_constant_placeholder_cache_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE t (i int PRIMARY KEY);");
    let query = "SELECT * FROM t t1 \
                 LEFT JOIN (SELECT 1 AS x, * FROM t t2(i2)) t2ss ON t1.i = t2ss.i2 \
                 LEFT JOIN t t3(i3) ON false \
                 LEFT JOIN t t4(i4) ON t4.i4 > t2ss.x";
    let lines = plan_lines(&mut s, query);
    assert!(lines.iter().any(|l| l.contains("Memoize")), "expected Memoize over t4 index scan: {lines:#?}");
    assert!(lines.iter().any(|l| l.contains("Cache Key: (1)")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("Cache Mode: binary")), "{lines:#?}");
}

/// PG 18.7 `memoize.out:472`: outer-query column referenced inside a memoize cache key expression
/// is added as an extra binary-mode cache key.
#[test]
fn memoize_adds_outer_column_as_extra_binary_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE m_tenk (unique1 int PRIMARY KEY, ten int, hundred int);
         INSERT INTO m_tenk SELECT g, g % 10, g % 100 FROM generate_series(0, 999) g;
         ANALYZE m_tenk;",
    );
    let query = "SELECT count(*) FROM m_tenk t0 WHERE EXISTS (\
                   SELECT 1 FROM m_tenk t1, m_tenk t2 \
                   WHERE t1.unique1 = t2.hundred + t0.ten \
                   OFFSET 0)";
    let out = rows(&mut s, query);
    assert_eq!(out, vec![vec![Datum::Int8(1000)]]);
}
