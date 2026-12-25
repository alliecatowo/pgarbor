//! Wave 13 lane 13F regression tests covering `partition_join:1288`, `join:6587`,
//! `join:7872`, `join:10712`, and `join:10753` optimizer parity fixes.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn plan_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn partition_join_hashagg_keeps_single_group_key_and_exact_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("pj1288.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET enable_partitionwise_join = true");
    execute(&mut s, "CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE(a)");
    execute(&mut s, "CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250)");
    execute(&mut s, "CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500)");
    execute(&mut s, "CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600)");
    execute(&mut s, "INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0");
    execute(&mut s, "CREATE INDEX iprt1_p1_a on prt1_p1(a)");
    execute(&mut s, "CREATE INDEX iprt1_p2_a on prt1_p2(a)");
    execute(&mut s, "CREATE INDEX iprt1_p3_a on prt1_p3(a)");
    execute(&mut s, "ANALYZE prt1");

    execute(&mut s, "CREATE TABLE prt2 (a int, b int, c varchar) PARTITION BY RANGE(b)");
    execute(&mut s, "CREATE TABLE prt2_p1 PARTITION OF prt2 FOR VALUES FROM (0) TO (250)");
    execute(&mut s, "CREATE TABLE prt2_p2 PARTITION OF prt2 FOR VALUES FROM (250) TO (500)");
    execute(&mut s, "CREATE TABLE prt2_p3 PARTITION OF prt2 FOR VALUES FROM (500) TO (600)");
    execute(&mut s, "INSERT INTO prt2 SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 3 = 0");
    execute(&mut s, "CREATE INDEX iprt2_p1_b on prt2_p1(b)");
    execute(&mut s, "CREATE INDEX iprt2_p2_b on prt2_p2(b)");
    execute(&mut s, "CREATE INDEX iprt2_p3_b on prt2_p3(b)");
    execute(&mut s, "ANALYZE prt2");

    execute(&mut s, "CREATE TABLE prt1_e (a int, b int, c int) PARTITION BY RANGE(((a + b)/2))");
    execute(&mut s, "CREATE TABLE prt1_e_p1 PARTITION OF prt1_e FOR VALUES FROM (0) TO (250)");
    execute(&mut s, "CREATE TABLE prt1_e_p2 PARTITION OF prt1_e FOR VALUES FROM (250) TO (500)");
    execute(&mut s, "CREATE TABLE prt1_e_p3 PARTITION OF prt1_e FOR VALUES FROM (500) TO (600)");
    execute(&mut s, "INSERT INTO prt1_e SELECT i, i, i % 25 FROM generate_series(0, 599, 2) i");
    execute(&mut s, "CREATE INDEX iprt1_e_p1_ab2 on prt1_e_p1(((a+b)/2))");
    execute(&mut s, "CREATE INDEX iprt1_e_p2_ab2 on prt1_e_p2(((a+b)/2))");
    execute(&mut s, "CREATE INDEX iprt1_e_p3_ab2 on prt1_e_p3(((a+b)/2))");
    execute(&mut s, "ANALYZE prt1_e");

    let q = "SELECT t1.* FROM prt1 t1 WHERE t1.a IN (SELECT t1.b FROM prt2 t1, prt1_e t2 WHERE t1.a = 0 AND t1.b = (t2.a + t2.b)/2) AND t1.b = 0 ORDER BY t1.a";
    let expected = vec![
        vec![Datum::Int4(0), Datum::Int4(0), Datum::Text("0000".to_string())],
        vec![Datum::Int4(150), Datum::Int4(0), Datum::Text("0150".to_string())],
        vec![Datum::Int4(300), Datum::Int4(0), Datum::Text("0300".to_string())],
        vec![Datum::Int4(450), Datum::Int4(0), Datum::Text("0450".to_string())],
    ];
    assert_eq!(rows(&mut s, q), expected);

    // With `iprt1_e_p*_ab2` present (and Lane 13E expression-index EC matching), `Nested Loop Semi Join`
    // uses `iprt1_e_p1_ab2` matching live PG 18.7 on `p1`.
    execute(&mut s, "SET enable_seqscan = off");
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = off");
    let lines_idx = plan_lines(&mut s, q);
    assert!(lines_idx.iter().any(|l| l.contains("Index Scan using iprt1_e_p1_ab2")), "expected iprt1_e_p1_ab2 scan: {lines_idx:?}");
    assert_eq!(rows(&mut s, q), expected);

    // Dropping `iprt1_e_p*_ab2` forces `HashAggregate` unique-ification with `by.same` containing
    // compound EC expression `((t2_i.a + t2_i.b) / 2)`.
    execute(&mut s, "DROP INDEX iprt1_e_p1_ab2, iprt1_e_p2_ab2, iprt1_e_p3_ab2");
    let lines = plan_lines(&mut s, q);
    let group_keys: Vec<&str> = lines.iter().filter_map(|l| l.strip_prefix("Group Key: ")).collect();
    assert_eq!(group_keys, vec!["t1_5.b", "t1_6.b", "t1_7.b"], "unexpected Group Key lines: {lines:?}");
    assert_eq!(rows(&mut s, q), expected);

    drop(s);
    db.close().unwrap();
    drop(db);
}

#[test]
fn mergejoin_materializes_sort_keys_without_leaking_prejoin_values_to_outer_filter() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mj_resjunk.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int4_tbl(f1 int4)");
    execute(&mut s, "INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647)");
    execute(&mut s, "CREATE TABLE int8_tbl(q1 int8, q2 int8)");
    execute(&mut s, "INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789)");
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_nestloop = off");

    let q6587 = "select a.q2, b.q1 from int8_tbl a left join int8_tbl b on a.q2 = coalesce(b.q1, 1) where coalesce(b.q1, 1) > 0";
    let lines = plan_lines(&mut s, q6587);
    assert!(lines.iter().any(|l| l == "Output: b.q1, (COALESCE(b.q1, '1'::bigint))"), "{lines:?}");
    assert!(lines.iter().any(|l| l == "Output: b.q1, COALESCE(b.q1, '1'::bigint)"), "{lines:?}");
    let out = rows(&mut s, q6587);
    assert_eq!(out.len(), 10);
    assert_eq!(out[0], vec![Datum::Int8(-4567890123456789), Datum::Null]);
    assert_eq!(out[3], vec![Datum::Int8(456), Datum::Null]);

    // Verify outer-join post-filter still sees null-extended `lb.q1`.
    execute(&mut s, "CREATE TABLE la(q2 int8)");
    execute(&mut s, "CREATE TABLE lb(q1 int8)");
    execute(&mut s, "INSERT INTO la VALUES (-1), (5), (10)");
    execute(&mut s, "INSERT INTO lb VALUES (NULL), (5)");
    assert_eq!(
        rows(&mut s, "select la.q2, lb.q1 from la left join lb on la.q2 = coalesce(lb.q1, -1) where coalesce(lb.q1, -1) > 0"),
        vec![vec![Datum::Int8(5), Datum::Int8(5)]]
    );

    let q10712 = "select * from int4_tbl t1 left join lateral (select t1.f1 from int4_tbl t3 where t3.f1 = 0) s(x) on true join int4_tbl t2 on -s.x = t2.f1 where t1.f1 = 123456";
    let lines10712 = plan_lines(&mut s, q10712);
    assert!(lines10712.iter().any(|l| l == "Output: t1.f1, (t1.f1), ((- (t1.f1)))"), "{lines10712:?}");
    assert!(lines10712.iter().any(|l| l == "Output: t1.f1, (t1.f1), (- (t1.f1))"), "{lines10712:?}");
    assert_eq!(rows(&mut s, q10712), vec![vec![Datum::Int4(123456), Datum::Int4(123456), Datum::Int4(-123456)]]);

    drop(s);
    db.close().unwrap();
    drop(db);
}

#[test]
fn hashagg_unique_drops_redundant_ec_member_from_group_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("join7872.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE t(a int unique, b int)");
    execute(&mut s, "INSERT INTO t SELECT i, i % 10 FROM generate_series(1, 100) i");
    execute(&mut s, "ANALYZE t");
    let q = "select t1.a from t t1 left join t t2 on t1.a = t2.a join t t3 on true where exists (select 1 from t t4 join t t5 on t4.b = t5.b join t t6 on t5.b = t6.b where t1.a = t4.a and t3.a = t5.a and t4.a = 1)";
    let lines = plan_lines(&mut s, q);
    let group_keys: Vec<&str> = lines.iter().filter_map(|l| l.strip_prefix("Group Key: ")).collect();
    assert_eq!(group_keys, vec!["t5.a"], "unexpected Group Key lines: {lines:?}");

    drop(s);
    db.close().unwrap();
    drop(db);
}
