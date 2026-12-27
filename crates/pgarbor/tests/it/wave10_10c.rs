use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup_prt1_prt2(s: &mut pgarbor::Session) {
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
        ANALYZE prt2;",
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

/// `partition_join:190`: parent outer-rel row counts drive parameterized index scan on `prt1_p3`.
#[test]
fn partition_join_190_uses_parent_loop_count_index_scan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_prt1_prt2(&mut s);
    let query = "SELECT t1.a, t1.c, t2.b, t2.c FROM prt1 t1 RIGHT JOIN prt2 t2 ON t1.a = t2.b WHERE t2.a = 0 ORDER BY t1.a, t2.b";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS ON) {query}"));
    assert!(lines.iter().any(|l| l.contains("Nested Loop Left Join")), "plan={lines:#?}");
    assert!(
        lines.iter().any(|l| l.contains("Index Scan using iprt1_p3_a") && l.contains("cost=0.14..1.66")),
        "expected parent-loop-count cost=0.14..1.66 on iprt1_p3_a, plan={lines:#?}"
    );
    let got = rows(&mut s, query);
    assert_eq!(got.len(), 8);
    assert_eq!(got[0], vec![Datum::Int4(0), Datum::text("0000"), Datum::Int4(0), Datum::text("0000")]);
}

/// `partition_join:441`: lateral join propagates parent loop counts across all 3 partitions.
#[test]
fn partition_join_441_lateral_uses_parameterized_index_scans() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_prt1_prt2(&mut s);
    let query = "SELECT * FROM prt1 t1 LEFT JOIN LATERAL \
        (SELECT t2.a AS t2a, t3.a AS t3a, least(t1.a,t2.a,t3.b) FROM prt1 t2 JOIN prt2 t3 ON (t2.a = t3.b)) ss \
        ON t1.a = ss.t2a WHERE t1.b = 0 ORDER BY t1.a";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS ON) {query}"));
    for p in ["iprt1_p1_a", "iprt1_p2_a", "iprt1_p3_a"] {
        assert!(lines.iter().any(|l| l.contains(p) && l.contains("cost=0.14..1.16")), "missing {p} 0.14..1.16 in {lines:#?}");
    }
    for p in ["iprt2_p1_b", "iprt2_p2_b", "iprt2_p3_b"] {
        assert!(lines.iter().any(|l| l.contains(p) && l.contains("cost=0.14..1.16")), "missing {p} 0.14..1.16 in {lines:#?}");
    }
    let got = rows(&mut s, query);
    assert_eq!(got.len(), 12);
}

/// `partition_join:720`: PlaceHolderVar COALESCE join uses parameterized index scans on all 3 partitions.
#[test]
fn partition_join_720_coalesce_uses_parameterized_index_scans() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_prt1_prt2(&mut s);
    execute(&mut s, "SET enable_hashjoin TO false; SET enable_mergejoin TO false;");
    let query = "SELECT t1.a, t1.c, t2.b, t2.c FROM prt1 t1 LEFT JOIN \
        (SELECT b, COALESCE(c, 'x') AS c FROM prt2 WHERE a = 0) t2 ON t1.a = t2.b \
        WHERE t1.c = t2.c ORDER BY t1.a, t2.b";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS ON) {query}"));
    for p in ["iprt1_p1_a", "iprt1_p2_a", "iprt1_p3_a"] {
        assert!(lines.iter().any(|l| l.contains(p) && l.contains("cost=0.14..1.66")), "missing {p} 0.14..1.66 in {lines:#?}");
    }
    let got = rows(&mut s, query);
    assert_eq!(got.len(), 4);
}

/// `partition_join:777`: nested PlaceHolderVar child join uses `prt3` index scans on all 3 partitions.
#[test]
fn partition_join_777_uses_prt3_index_scans() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_prt1_prt2(&mut s);
    execute(
        &mut s,
        "CREATE TABLE prt3 (a int, b int, c varchar) PARTITION BY RANGE(a);
        CREATE TABLE prt3_p1 PARTITION OF prt3 FOR VALUES FROM (0) TO (250);
        CREATE TABLE prt3_p2 PARTITION OF prt3 FOR VALUES FROM (250) TO (500);
        CREATE TABLE prt3_p3 PARTITION OF prt3 FOR VALUES FROM (500) TO (600);
        INSERT INTO prt3 SELECT lb + i / 2, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 99) i, (VALUES (0), (250), (500)) v(lb);
        CREATE INDEX iprt3_a ON prt3(a);
        ANALYZE prt3;

        CREATE TABLE prt4 (a int, b int, c varchar) PARTITION BY RANGE(a);
        CREATE TABLE prt4_p1 PARTITION OF prt4 FOR VALUES FROM (0) TO (250);
        CREATE TABLE prt4_p2 PARTITION OF prt4 FOR VALUES FROM (250) TO (500);
        CREATE TABLE prt4_p3 PARTITION OF prt4 FOR VALUES FROM (500) TO (600);
        INSERT INTO prt4 SELECT lb + i / 5, i % 25, to_char(i % 5, 'FM0000') FROM generate_series(0, 249) i, (VALUES (0), (250), (500)) v(lb);
        CREATE INDEX iprt4_c_a ON prt4(c, a);
        ANALYZE prt4;
        SET enable_hashjoin TO false;
        SET enable_mergejoin TO false;",
    );
    let query = "SELECT t1.a, t1.c, t2.a, t2.c FROM prt4 t1 LEFT JOIN \
        (SELECT t3.a, COALESCE(t3.c, t4.c) AS c FROM prt3 t3 JOIN prt1 t4 ON t3.a = t4.a \
         WHERE t4.b = 0) t2 ON t1.a = t2.a \
        WHERE t1.c = t2.c AND t2.a IS NOT NULL ORDER BY t1.a, t1.c";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    for p in ["prt3_p1_a_idx", "prt3_p2_a_idx", "prt3_p3_a_idx"] {
        assert!(lines.iter().any(|l| l.contains(p)), "missing {p} in {lines:#?}");
    }
    let got = rows(&mut s, query);
    assert_eq!(got.len(), 6);
}

/// `partition_join:1288`: semi-join against `prt1_e` must not fail in `setrefs` and returns exact rows.
#[test]
fn partition_join_1288_semijoin_prt1_e_succeeds_with_exact_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_prt1_prt2(&mut s);
    execute(
        &mut s,
        "CREATE TABLE prt1_e (a int, b int, c int) PARTITION BY RANGE(((a + b)/2));
        CREATE TABLE prt1_e_p1 PARTITION OF prt1_e FOR VALUES FROM (0) TO (250);
        CREATE TABLE prt1_e_p2 PARTITION OF prt1_e FOR VALUES FROM (250) TO (500);
        CREATE TABLE prt1_e_p3 PARTITION OF prt1_e FOR VALUES FROM (500) TO (600);
        INSERT INTO prt1_e SELECT i, i, i % 25 FROM generate_series(0, 599, 2) i;
        CREATE INDEX iprt1_e_p1_ab2 on prt1_e_p1(((a+b)/2));
        CREATE INDEX iprt1_e_p2_ab2 on prt1_e_p2(((a+b)/2));
        CREATE INDEX iprt1_e_p3_ab2 on prt1_e_p3(((a+b)/2));
        ANALYZE prt1_e;",
    );
    let query = "SELECT t1.* FROM prt1 t1 WHERE t1.a IN (SELECT t1.b FROM prt2 t1, prt1_e t2 WHERE t1.a = 0 AND t1.b = (t2.a + t2.b)/2) AND t1.b = 0 ORDER BY t1.a";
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
}

/// `partition_join:2680`: `prtx2_2` `BitmapAnd` orders join index `b_idx` before const index `c_idx`.
#[test]
fn partition_join_2680_prtx2_2_bitmap_and_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "set enable_partitionwise_join = on;
        create temp table prtx1 (a integer, b integer, c integer) partition by range (a);
        create temp table prtx1_1 partition of prtx1 for values from (1) to (11);
        create temp table prtx1_2 partition of prtx1 for values from (11) to (21);
        create temp table prtx1_3 partition of prtx1 for values from (21) to (31);
        create temp table prtx2 (a integer, b integer, c integer) partition by range (a);
        create temp table prtx2_1 partition of prtx2 for values from (1) to (11);
        create temp table prtx2_2 partition of prtx2 for values from (11) to (21);
        create temp table prtx2_3 partition of prtx2 for values from (21) to (31);
        insert into prtx1 select 1 + i%30, i, i from generate_series(1,1000) i;
        insert into prtx2 select 1 + i%30, i, i from generate_series(1,500) i, generate_series(1,10) j;
        create index on prtx2 (b);
        create index on prtx2 (c);
        analyze prtx1;
        analyze prtx2;",
    );
    let query = "select * from prtx1 where not exists (select 1 from prtx2 where prtx2.a=prtx1.a and prtx2.b=prtx1.b and prtx2.c=123) and a<20 and c=120";
    let lines = explain_lines(&mut s, &format!("EXPLAIN (COSTS ON) {query}"));
    let b_pos = lines.iter().position(|l| l.contains("prtx2_2_b_idx")).expect("prtx2_2_b_idx");
    let c_pos = lines.iter().position(|l| l.contains("prtx2_2_c_idx")).expect("prtx2_2_c_idx");
    assert!(b_pos < c_pos, "expected b_idx before c_idx, plan={lines:#?}");
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Int4(1), Datum::Int4(120), Datum::Int4(120)]]);
}

/// `join:3660, 3709`: zero-column outer join results match PG 18.7 semantics.
#[test]
fn join_3660_3709_zero_column_outer_join_results() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TEMP TABLE i4 (f1 int);
        INSERT INTO i4 VALUES (0),(123);
        CREATE TEMP TABLE i8 (q1 bigint, q2 bigint);
        INSERT INTO i8 VALUES (123, 456), (789, 101);",
    );
    let q1 = "select t1.q1, t1.q2, (select t23::text) \
        from i8 t1 left join ((select from i4 where f1 = 0) t2 cross join (select from i4 where f1 = 0) t3) t23 on (t1.q1 = 123) \
        order by 1, 2";
    assert_eq!(
        rows(&mut s, q1),
        vec![
            vec![Datum::Int8(123), Datum::Int8(456), Datum::text("()")],
            vec![Datum::Int8(789), Datum::Int8(101), Datum::Null],
        ]
    );
    let q2 = "select t1.q1, t1.q2, f \
        from i8 t1 left join ((select from i4 where f1 = 0) t2 left join (select from i4 where f1 = 0) t3 on true) t23 on (t1.q1 = 123), length(t23::text) f \
        order by 1, 2";
    assert_eq!(
        rows(&mut s, q2),
        vec![
            vec![Datum::Int8(123), Datum::Int8(456), Datum::Int4(2)],
            vec![Datum::Int8(789), Datum::Int8(101), Datum::Null],
        ]
    );
}
