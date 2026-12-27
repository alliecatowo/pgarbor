use crate::support;
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup_partition_join_tables(s: &mut pgarbor::Session) {
    execute(
        s,
        "SET enable_partitionwise_join to true;
        CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE(a);
        CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250);
        CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600);
        CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500);
        INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0;
        CREATE INDEX iprt1_p1_a on prt1_p1(a);
        CREATE INDEX iprt1_p2_a on prt1_p2(a);
        CREATE INDEX iprt1_p3_a on prt1_p3(a);
        ANALYZE prt1;

        CREATE TABLE prt2 (a int, b int, c varchar) PARTITION BY RANGE(b);
        CREATE TABLE prt2_p1 PARTITION OF prt2 FOR VALUES FROM (0) TO (250);
        CREATE TABLE prt2_p2 PARTITION OF prt2 FOR VALUES FROM (250) TO (500);
        CREATE TABLE prt2_p3 PARTITION OF prt2 FOR VALUES FROM (500) TO (600);
        INSERT INTO prt2 SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 3 = 0;
        CREATE INDEX iprt2_p1_b on prt2_p1(b);
        CREATE INDEX iprt2_p2_b on prt2_p2(b);
        CREATE INDEX iprt2_p3_b on prt2_p3(b);
        ANALYZE prt2;

        CREATE TABLE prt1_e (a int, b int, c int) PARTITION BY RANGE(((a + b)/2));
        CREATE TABLE prt1_e_p1 PARTITION OF prt1_e FOR VALUES FROM (0) TO (250);
        CREATE TABLE prt1_e_p2 PARTITION OF prt1_e FOR VALUES FROM (250) TO (500);
        CREATE TABLE prt1_e_p3 PARTITION OF prt1_e FOR VALUES FROM (500) TO (600);
        INSERT INTO prt1_e SELECT i, i, i % 25 FROM generate_series(0, 599) i WHERE i % 2 = 0;
        CREATE INDEX iprt1_e_p1_ab2 on prt1_e_p1(((a+b)/2));
        CREATE INDEX iprt1_e_p2_ab2 on prt1_e_p2(((a+b)/2));
        CREATE INDEX iprt1_e_p3_ab2 on prt1_e_p3(((a+b)/2));
        ANALYZE prt1_e;",
    );
}

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text line in EXPLAIN output, got {other:?}"),
        })
        .collect()
}

/// `partition_join:1374`: expression-index statistics lookup in `Problem::values` yields
/// `rows=3,3,1` and selects `HashAggregate` on all three partitions (including `p3`).
#[test]
fn partition_join_1374_uses_hash_aggregate_on_all_partitions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pj1374.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    setup_partition_join_tables(&mut s);

    let query = "SELECT t1.* FROM prt1 t1 \
        WHERE t1.a IN (SELECT t1.b FROM prt2 t1 WHERE t1.b IN (SELECT (t1.a + t1.b)/2 FROM prt1_e t1 WHERE t1.c = 0)) \
        AND t1.b = 0 ORDER BY t1.a";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (VERBOSE) {query}"));
    let hash_aggs: Vec<&String> = lines.iter().filter(|l| l.contains("HashAggregate")).collect();
    assert_eq!(hash_aggs.len(), 3, "expected 3 HashAggregates, plan={lines:#?}");
    assert!(hash_aggs[0].contains("rows=3"), "p1 HashAggregate should estimate rows=3: {}", hash_aggs[0]);
    assert!(hash_aggs[1].contains("rows=3"), "p2 HashAggregate should estimate rows=3: {}", hash_aggs[1]);
    assert!(hash_aggs[2].contains("rows=1"), "p3 HashAggregate should estimate rows=1: {}", hash_aggs[2]);
    assert!(!lines.iter().any(|l| l.contains("Unique")), "unexpected Unique node in plan={lines:#?}");

    let got = rows(&mut s, query);
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(0), Datum::Int4(0), Datum::text("0000")],
            vec![Datum::Int4(150), Datum::Int4(0), Datum::text("0150")],
            vec![Datum::Int4(300), Datum::Int4(0), Datum::text("0300")],
            vec![Datum::Int4(450), Datum::Int4(0), Datum::text("0450")],
        ]
    );
    drop(s);
    db.close().unwrap();
    drop(db);
}

/// `partition_join:835`: `Merge Append` selects the computable targetlist expression
/// `COALESCE(...) + 0` rather than `t1.a` for `Sort Key`.
#[test]
fn partition_join_835_merge_append_sort_key_uses_coalesce_expr() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pj835.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    setup_partition_join_tables(&mut s);
    execute(&mut s, "SET enable_seqscan TO false;");

    let query = "SELECT s.x + 0 FROM prt1 t0 LEFT JOIN \
        (SELECT t1.a, COALESCE(t2.a, t1.b) AS x FROM prt1 t1 JOIN prt2 t2 ON t1.a = t2.b) s \
        ON true WHERE s.a = s.x + 0 AND t0.a = 0 ORDER BY 1";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    let sort_key = lines.iter().find(|l| l.contains("Sort Key:")).expect("expected Sort Key line");
    assert!(
        sort_key.contains("COALESCE") && sort_key.contains("+ 0"),
        "expected COALESCE(...) + 0 Sort Key, got {sort_key:?}, plan={lines:#?}"
    );
    let got = rows(&mut s, query);
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(0)],
            vec![Datum::Int4(6)],
            vec![Datum::Int4(12)],
            vec![Datum::Int4(18)],
            vec![Datum::Int4(24)],
        ]
    );
    drop(s);
    db.close().unwrap();
    drop(db);
}

/// `partition_join:1288`: returns exact four rows `0, 150, 300, 450`.
#[test]
fn partition_join_1288_returns_exact_four_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pj1288.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    setup_partition_join_tables(&mut s);

    let query = "SELECT t1.* FROM prt1 t1 \
        WHERE t1.a IN (SELECT t1.b FROM prt2 t1, prt1_e t2 WHERE t1.a = 0 AND t1.b = (t2.a + t2.b)/2) \
        AND t1.b = 0 ORDER BY t1.a";
    let got = rows(&mut s, query);
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(0), Datum::Int4(0), Datum::text("0000")],
            vec![Datum::Int4(150), Datum::Int4(0), Datum::text("0150")],
            vec![Datum::Int4(300), Datum::Int4(0), Datum::text("0300")],
            vec![Datum::Int4(450), Datum::Int4(0), Datum::text("0450")],
        ]
    );
    drop(s);
    db.close().unwrap();
    drop(db);
}

/// `memoize:184` shape: PlaceHolderVar cache keys are preserved in `Memoize` and results match.
#[test]
fn memoize_184_lateral_phv_preserves_cache_key_and_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mem184.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tk (unique1 int, two int, twenty int);
        INSERT INTO tk SELECT i, i % 2, i % 20 FROM generate_series(0, 199) i;
        ANALYZE tk;
        SET enable_hashjoin TO off;
        SET enable_mergejoin TO off;",
    );
    let query = "SELECT COUNT(*) FROM tk t1 LEFT JOIN \
        LATERAL (SELECT t1.twenty AS c1, t2.unique1 AS c2, t2.two FROM tk t2) s \
        ON t1.two = s.two WHERE s.c1 = s.c2 AND t1.unique1 < 40";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    if let Some(cache_key) = lines.iter().find(|l| l.contains("Cache Key:")) {
        assert!(
            cache_key.contains("t1.two") && cache_key.contains("t1.twenty"),
            "missing PHV key in {cache_key:?}, plan={lines:#?}"
        );
    }
    let got = rows(&mut s, query);
    assert_eq!(got, vec![vec![Datum::Int8(40)]]);
    drop(s);
    db.close().unwrap();
    drop(db);
}
