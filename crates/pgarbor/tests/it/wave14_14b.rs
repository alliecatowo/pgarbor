//! Integration tests for Wave 14 lane 14B: merge:1844, returning:682/722, and partition_join:777.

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
fn wave14_14b_merge_1844_subplan_id_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave14_14b_merge.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE src (a int, b int, c int, d int);
         CREATE TABLE tgt (a int, b int, c int, d int);
         CREATE TABLE ref (ab int, cd int);",
    );
    let plan = explain_text(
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
    let sp4 = plan.find("SubPlan 4").expect("SubPlan 4");
    let ip2 = plan.find("InitPlan 2").expect("InitPlan 2");
    assert!(plan[sp4..ip2].contains("Seq Scan on public.ref r_2"), "merge:1844 SubPlan 4:\n{plan}");
    assert!(plan[ip2..].contains("Seq Scan on public.ref r_1"), "merge:1844 InitPlan 2:\n{plan}");
    drop(s);
    db.close().unwrap();
    drop(db);
}

#[test]
fn wave14_14b_returning_682_and_722_parity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave14_14b_returning.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TEMP TABLE foo (f1 serial, f2 text, f3 int default 42);
         CREATE TEMP TABLE foochild (fc int) INHERITS (foo);
         ALTER TABLE foo ADD COLUMN f4 int8 DEFAULT 99;
         DROP TABLE foochild;
         INSERT INTO foo (f1, f2, f3, f4) VALUES (3, 'zoo2', 57, 99), (4, 'conflicted', -1, 99);
         CREATE TEMP TABLE joinme (f2j text, other int);
         INSERT INTO joinme VALUES ('zoo2', 54321);
         CREATE TEMP VIEW joinview AS SELECT foo.*, other FROM foo JOIN joinme ON (f2 = f2j);
         CREATE RULE foo_del_rule AS ON DELETE TO foo DO INSTEAD
           UPDATE foo SET f2 = f2||' (deleted)', f3 = -1, f4 = -1 WHERE f1 = OLD.f1
           RETURNING *;
         CREATE RULE joinview_upd_rule AS ON UPDATE TO joinview DO INSTEAD
           UPDATE foo SET f1 = NEW.f1, f3 = NEW.f3, f4 = NEW.f4
             FROM joinme WHERE f2 = f2j AND f2 = OLD.f2
           RETURNING foo.*, joinme.other;
         SET enable_material = off;",
    );
    let p682 = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) DELETE FROM foo WHERE f1 = 4 RETURNING old.*, new.*, *;",
    );
    assert!(p682.contains("Output: old.f1, old.f2, old.f3, old.f4, new.f1, new.f2, new.f3, new.f4, foo_2.f1, foo_2.f2, foo_2.f3, foo_2.f4"), "p682:\n{p682}");
    assert!(p682.contains("Update on pg_temp.foo foo_2"), "p682:\n{p682}");
    assert!(p682.contains("Output: (foo_2.f2 || ' (deleted)'::text), '-1'::integer, '-1'::bigint, foo_1.ctid, foo_1.tableoid, foo_2.tableoid, foo_2.ctid"), "p682:\n{p682}");
    assert!(p682.contains("Output: foo_2.f2, foo_2.f1, foo_2.tableoid, foo_2.ctid"), "p682:\n{p682}");
    assert!(p682.contains("Output: foo_1.ctid, foo_1.f1, foo_1.tableoid"), "p682:\n{p682}");

    let p722 = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) UPDATE joinview SET f3 = f3 + 1 WHERE f3 = 57 RETURNING old.*, new.*, *, new.f3 - old.f3 AS delta_f3;",
    );
    assert!(p722.contains("foo_2.ctid, foo_2.f2, foo_2.tableoid"), "p722:\n{p722}");

    let non_ec = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) UPDATE foo SET f2 = foo.f2 FROM foo f2 WHERE foo.f1 = 4 AND f2.f1 = 4;",
    );
    assert!(non_ec.contains("Output: foo_1.f2, foo_1.tableoid, foo_1.ctid"), "non_ec:\n{non_ec}");
    assert!(non_ec.contains("Output: f2.ctid, f2.tableoid"), "non_ec:\n{non_ec}");

    drop(s);
    db.close().unwrap();
    drop(db);
}

#[test]
fn wave14_14b_partition_join_777_index_cond_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave14_14b_pj.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE prt1 (a int, b int, c varchar) PARTITION BY RANGE(a);
         CREATE TABLE prt1_p1 PARTITION OF prt1 FOR VALUES FROM (0) TO (250);
         CREATE TABLE prt1_p2 PARTITION OF prt1 FOR VALUES FROM (250) TO (500);
         CREATE TABLE prt1_p3 PARTITION OF prt1 FOR VALUES FROM (500) TO (600);
         INSERT INTO prt1 SELECT i, i % 25, to_char(i, 'FM0000') FROM generate_series(0, 599) i WHERE i % 2 = 0;
         CREATE INDEX iprt1_p1_a on prt1_p1(a);
         CREATE INDEX iprt1_p2_a on prt1_p2(a);
         CREATE INDEX iprt1_p3_a on prt1_p3(a);
         ANALYZE prt1;
         CREATE TABLE prt3 (a int, b int, c varchar) PARTITION BY RANGE(a);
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
         SET enable_partitionwise_join = on;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (COSTS OFF)
         SELECT t1.a, t1.c, t2.a, t2.c FROM prt4 t1 LEFT JOIN
           (SELECT t3.a, COALESCE(t3.c, t4.c) AS c FROM prt3 t3 JOIN prt1 t4 ON t3.a = t4.a
            WHERE t4.b = 0) t2 ON t1.a = t2.a
           WHERE t1.c = t2.c AND t2.a IS NOT NULL ORDER BY t1.a, t1.c;",
    );
    assert!(
        plan.contains("Index Cond: ((a = t1_1.a) AND (a IS NOT NULL))")
            || plan.contains("Index Cond: ((a = t4_1.a) AND (a IS NOT NULL))"),
        "partition_join:777:\n{plan}"
    );
    assert!(!plan.contains("(a IS NOT NULL) AND (a ="), "partition_join:777:\n{plan}");
    drop(s);
    db.close().unwrap();
    drop(db);
}
