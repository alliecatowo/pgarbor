//! Integration tests for Wave 13 lane 13E: PG 18.7 optimizer EC, indxpath, joinrels, and allpaths parity.

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text line in EXPLAIN output, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn wave13_13e_inherit_partition_join_and_join_ec_parity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave13_13e.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    for stmt in [
        "CREATE TABLE int4_tbl (f1 int)",
        "INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647)",
        "CREATE TABLE int8_tbl (q1 int8, q2 int8)",
        "INSERT INTO int8_tbl VALUES (123, 456)",
        "CREATE TABLE text_tbl (f1 text)",
        "INSERT INTO text_tbl VALUES ('doh!')",
        // inherit:1630
        "CREATE TABLE patest0 (id int, x int)",
        "INSERT INTO patest0 SELECT x, x FROM generate_series(0, 1000) x",
        "CREATE TABLE patest1 () INHERITS (patest0)",
        "INSERT INTO patest1 SELECT x, x FROM generate_series(0, 1000) x",
        "CREATE TABLE patest2 () INHERITS (patest0)",
        "INSERT INTO patest2 SELECT x, x FROM generate_series(0, 1000) x",
        "CREATE INDEX patest0i ON patest0 (id)",
        "CREATE INDEX patest1i ON patest1 (id)",
        // partition_join:835,963
        "CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE (a)",
        "CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250)",
        "CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500)",
        "CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600)",
        "CREATE INDEX iprt1_p1_a ON prt1_p1 (a)",
        "CREATE INDEX iprt1_p2_a ON prt1_p2 (a)",
        "CREATE INDEX iprt1_p3_a ON prt1_p3 (a)",
        "INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0",
        "CREATE TABLE prt2 (a int, b int, c varchar) PARTITION BY RANGE (b)",
        "CREATE TABLE prt2_p1 PARTITION OF prt2 FOR VALUES FROM (0) TO (250)",
        "CREATE TABLE prt2_p2 PARTITION OF prt2 FOR VALUES FROM (250) TO (500)",
        "CREATE TABLE prt2_p3 PARTITION OF prt2 FOR VALUES FROM (500) TO (600)",
        "CREATE INDEX iprt2_p1_b ON prt2_p1 (b)",
        "CREATE INDEX iprt2_p2_b ON prt2_p2 (b)",
        "CREATE INDEX iprt2_p3_b ON prt2_p3 (b)",
        "INSERT INTO prt2 SELECT i % 25, i, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 3 = 0",
        "CREATE TABLE prt1_e (a int, b int, c int) PARTITION BY RANGE (((a + b) / 2))",
        "CREATE TABLE prt1_e_p1 PARTITION OF prt1_e FOR VALUES FROM (0) TO (250)",
        "CREATE TABLE prt1_e_p2 PARTITION OF prt1_e FOR VALUES FROM (250) TO (500)",
        "CREATE TABLE prt1_e_p3 PARTITION OF prt1_e FOR VALUES FROM (500) TO (600)",
        "CREATE INDEX iprt1_e_p1_ab2 ON prt1_e_p1 (((a + b) / 2))",
        "CREATE INDEX iprt1_e_p2_ab2 ON prt1_e_p2 (((a + b) / 2))",
        "CREATE INDEX iprt1_e_p3_ab2 ON prt1_e_p3 (((a + b) / 2))",
        "INSERT INTO prt1_e SELECT i, i, i % 25 FROM generate_series(0, 599) i WHERE i % 2 = 0",
        // join:8412,8429,8450
        "CREATE TABLE sj (a int UNIQUE, b int, c int UNIQUE)",
        "INSERT INTO sj VALUES (1, NULL, 2), (NULL, 2, NULL), (2, 1, 1)",
        // join:11287,11314,11336,11359
        "CREATE TABLE j1 (id1 int, id2 int, PRIMARY KEY (id1, id2))",
        "CREATE TABLE j2 (id1 int, id2 int, PRIMARY KEY (id1, id2))",
        "INSERT INTO j1 VALUES (1, 1), (1, 2)",
        "INSERT INTO j2 VALUES (1, 1), (1, 2)",
        "ANALYZE",
    ] {
        execute(&mut s, stmt);
    }
    drop(s);
    db.close().unwrap();
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).expect("reopen db");
    let mut s = session(&db, "main");

    // inherit:1630
    let inh = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM patest0 JOIN (SELECT f1 FROM int4_tbl LIMIT 1) ss ON id = f1",
    );
    assert!(inh.contains("Filter: (int4_tbl.f1 = id)"), "inherit:1630:\n{inh}");

    // partition_join:963
    execute(&mut s, "SET enable_partitionwise_join = on");
    let pj963 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT t1.a, t1.c, t2.b, t2.c, t3.a + t3.b, t3.c FROM prt1 t1, prt2 t2, prt1_e t3 WHERE t1.a = t2.b AND t1.a = (t3.a + t3.b) / 2 AND t1.b = 0 ORDER BY t1.a, t2.b",
    );
    assert!(pj963.contains("Hash Cond: (t2_1.b = t1_1.a)"), "partition_join:963:\n{pj963}");
    assert!(pj963.contains("Index Scan using iprt1_e_p1_ab2 on prt1_e_p1 t3_1"), "partition_join:963:\n{pj963}");
    assert!(pj963.contains("Index Cond: (((a + b) / 2) = t2_1.b)"), "partition_join:963:\n{pj963}");
    assert!(pj963.contains("Index Scan using iprt1_e_p2_ab2 on prt1_e_p2 t3_2"), "partition_join:963:\n{pj963}");
    assert!(pj963.contains("Index Scan using iprt1_e_p3_ab2 on prt1_e_p3 t3_3"), "partition_join:963:\n{pj963}");

    // partition_join:835 (Join Filter operand order and no extra Filter on prt1_p3; Sort Key tracked in createplan.rs)
    execute(&mut s, "SET enable_seqscan = off");
    let pj835 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT s.x + 0 FROM prt1 t0 LEFT JOIN (SELECT t1.a, COALESCE(t2.a, t1.b) AS x FROM prt1 t1 JOIN prt2 t2 ON t1.a = t2.b) s ON true WHERE s.a = s.x + 0 AND t0.a = 0 ORDER BY 1",
    );
    assert!(pj835.contains("Join Filter: (t1_1.a = (COALESCE(t2_1.a, t1_1.b) + 0))"), "partition_join:835:\n{pj835}");
    assert!(pj835.contains("Join Filter: (t1_2.a = (COALESCE(t2_2.a, t1_2.b) + 0))"), "partition_join:835:\n{pj835}");
    assert!(pj835.contains("Join Filter: (t1_3.a = (COALESCE(t2_3.a, t1_3.b) + 0))"), "partition_join:835:\n{pj835}");
    assert!(!pj835.contains("Filter: ((COALESCE(t2_3.a, b) + 0) = t2_3.b)"), "partition_join:835 extra filter:\n{pj835}");
    execute(&mut s, "SET enable_seqscan = on");

    // join:2568
    let j2568 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int4_tbl t1 LEFT JOIN (int4_tbl t2 LEFT JOIN int4_tbl t3 ON t2.f1 > 0) ON t2.f1 > 1 LEFT JOIN int4_tbl t4 ON t2.f1 > 2 AND t3.f1 > 3 WHERE t1.f1 = COALESCE(t2.f1, 1)",
    );
    assert!(j2568.contains("Filter: (t1.f1 = COALESCE(t2.f1, 1))"), "join:2568:\n{j2568}");

    // join:4170
    let j4170 = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int4_tbl AS i41, LATERAL (SELECT 1 AS x FROM (SELECT i41.f1 AS lat, i42.f1 AS loc FROM int8_tbl AS i81, int4_tbl AS i42) AS ss1 RIGHT JOIN int4_tbl AS i43 ON (i43.f1 > 1) WHERE ss1.loc = ss1.lat) AS ss2 WHERE i41.f1 > 0",
    );
    assert!(j4170.contains("Join Filter: (i42.f1 = i41.f1)"), "join:4170:\n{j4170}");

    // join:6303
    let j6303 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT ss2.* FROM int4_tbl i41 LEFT JOIN int8_tbl i8 JOIN (SELECT i42.f1 AS c1, i43.f1 AS c2, 42 AS c3 FROM int4_tbl i42, int4_tbl i43) ss1 ON i8.q1 = ss1.c2 ON i41.f1 = ss1.c1, LATERAL (SELECT i41.*, i8.*, ss1.* FROM text_tbl LIMIT 1) ss2 WHERE ss1.c2 = 0",
    );
    assert!(j6303.contains("Hash Cond: (i41.f1 = i42.f1)"), "join:6303:\n{j6303}");
    assert!(j6303.contains("Output: i8.q1, i8.q2, i43.f1, i41.f1"), "join:6303:\n{j6303}");

    // join:8412,8429,8450 (join.sql disables hashjoin and mergejoin for the SJE block)
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = off");
    let j8412 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT a2.a FROM sj b1 JOIN sj a1 ON b1.b = a1.a JOIN sj a2 ON a2.a = a1.a AND a2.b = a1.b",
    );
    assert!(j8412.contains("Join Filter: (b1.b = a2.a)"), "join:8412:\n{j8412}");
    let j8429 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT a1.a FROM sj b1 JOIN sj a1 ON a1.a = b1.b WHERE EXISTS (SELECT 1 FROM sj s WHERE s.a = a1.a)",
    );
    assert!(j8429.contains("Join Filter: (b1.b = s.a)"), "join:8429:\n{j8429}");
    let j8450 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT a2.a FROM ((sj b1 JOIN sj a1 ON true) JOIN sj c1 ON c1.b = a1.a) JOIN sj a2 ON a2.a = a1.a AND a2.b = a1.b",
    );
    assert!(j8450.contains("Join Filter: (c1.b = a2.a)"), "join:8450:\n{j8450}");
    execute(&mut s, "RESET enable_hashjoin");
    execute(&mut s, "RESET enable_mergejoin");

    // join:11287
    execute(&mut s, "CREATE UNIQUE INDEX j1_id2_idx ON j1 (id2) WHERE id2 IS NOT NULL");
    let j11287 = explain_text(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM j1 INNER JOIN j2 ON j1.id2 = j2.id2");
    assert!(j11287.contains("Join Filter: (j2.id2 = j1.id2)"), "join:11287:\n{j11287}");
    execute(&mut s, "DROP INDEX j1_id2_idx");

    // join:11314,11336,11359
    execute(&mut s, "SET enable_nestloop = 0");
    execute(&mut s, "SET enable_hashjoin = 0");
    execute(&mut s, "SET enable_sort = 0");
    execute(&mut s, "CREATE INDEX j1_id1_idx ON j1 (id1) WHERE id1 % 1000 = 1");
    execute(&mut s, "CREATE INDEX j2_id1_idx ON j2 (id1) WHERE id1 % 1000 = 1");
    execute(&mut s, "ANALYZE j2");
    for (tag, extra) in [
        ("join:11314", ""),
        ("join:11336", " AND j2.id1 = ANY (ARRAY[1])"),
        ("join:11359", " AND j2.id1 >= ANY (ARRAY[1, 5])"),
    ] {
        let q = format!(
            "EXPLAIN (COSTS OFF) SELECT * FROM j1 INNER JOIN j2 ON j1.id1 = j2.id1 AND j1.id2 = j2.id2 WHERE j1.id1 % 1000 = 1 AND j2.id1 % 1000 = 1{extra}"
        );
        let plan = explain_text(&mut s, &q);
        assert!(plan.contains("Join Filter: (j2.id2 = j1.id2)"), "{tag}:\n{plan}");
    }

    drop(s);
    db.close().unwrap();
}

/// `memoize:184`: `Seq Scan` keeps `baserestrictinfo` (`t1.twenty = unique1`) ahead of
/// `ppi_clauses` (`t1.two = two`) matching PG 18.7 `createplan.c:2924`.
#[test]
fn memoize_184_keeps_baserestrictinfo_before_ppi_clauses() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE m10k (unique1 int, two int, twenty int);
         INSERT INTO m10k SELECT i, i % 2, i % 20 FROM generate_series(0, 99) i;
         ANALYZE m10k;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT COUNT(*), AVG(t1.twenty) FROM m10k t1 LEFT JOIN
         LATERAL (SELECT t1.twenty AS c1, t2.unique1 AS c2, t2.two FROM m10k t2) s
         ON t1.two = s.two
         WHERE s.c1 = s.c2 AND t1.unique1 < 1000;",
    );
    assert!(
        plan.contains("Filter: ((t1.twenty = unique1) AND (t1.two = two))"),
        "expected baserestrictinfo before ppi_clauses in:\n{plan}"
    );
}
