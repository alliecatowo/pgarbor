//! Integration tests for Wave 13 Lane 13C:
//! - `groupingsets:2343`: keep both `InitPlan 1` and `InitPlan 3` on `MixedAggregate`.
//! - `inherit:1770,1793`: child alias `matest0_3` on `Sort -> Bitmap Heap Scan` and
//!   `Result -> Merge Append` over `UNION ALL` with computed `ORDER BY`.
//! - `returning:710,722,787`: `ROW_MARK_REFERENCE` `ctid`/`tableoid` propagation through
//!   DML triggered-view joins and `dml_join_output` / `dml_child_cols` column ordering.
//! - `merge:2484,2500`: inner-only `MERGE` join flattening matches PG 18.7 `s2 JOIN (t JOIN s1)`.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn text_col(r: &[Vec<Datum>]) -> Vec<String> {
    r.iter()
        .map(|row| match &row[0] {
            Datum::Text(s) => s.clone(),
            other => panic!("expected text explain line, got {other:?}"),
        })
        .collect()
}

#[test]
fn groupingsets_2343_mixed_aggregate_keeps_initplan_1_and_3() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let plan = text_col(&rows(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT (SELECT grouping(v1)) FROM (VALUES ((SELECT 1))) v(v1) GROUP BY CUBE(v1)",
    ));
    let expected = vec![
        "MixedAggregate",
        "  Hash Key: (InitPlan 3).col1",
        "  Group Key: ()",
        "  InitPlan 1",
        "    ->  Result",
        "  InitPlan 3",
        "    ->  Result",
        "  ->  Result",
        "  SubPlan 2",
        "    ->  Result",
    ];
    assert_eq!(plan, expected);
    let out = rows(
        &mut s,
        "SELECT (SELECT grouping(v1)) FROM (VALUES ((SELECT 1))) v(v1) GROUP BY CUBE(v1)",
    );
    assert_eq!(out, vec![vec![Datum::Int4(1)], vec![Datum::Int4(0)]]);
}

#[test]
fn inherit_1770_and_1793_merge_append_plans_match_pg187() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE matest0 (id int PRIMARY KEY, name text)");
    execute(&mut s, "CREATE TABLE matest1 (id int PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE TABLE matest2 (id int PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE TABLE matest3 (id int PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE INDEX matest0i ON matest0 ((1 - id))");
    execute(&mut s, "CREATE INDEX matest1i ON matest1 ((1 - id))");
    execute(&mut s, "CREATE INDEX matest3i ON matest3 ((1 - id))");
    execute(&mut s, "INSERT INTO matest1 VALUES (1, 'a'), (2, 'b')");
    execute(&mut s, "INSERT INTO matest2 VALUES (3, 'c'), (4, 'd')");
    execute(&mut s, "INSERT INTO matest3 VALUES (5, 'e'), (6, 'f')");

    execute(&mut s, "SET enable_seqscan = off");
    execute(&mut s, "SET enable_parallel_append = off");
    let p1770 = text_col(&rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT min(1 - id) FROM matest0")).join("\n");
    execute(&mut s, "RESET enable_seqscan");
    execute(&mut s, "RESET enable_parallel_append");
    assert!(p1770.contains("Output: matest0_3.id, ((1 - matest0_3.id))"), "p1770:\n{p1770}");
    assert!(p1770.contains("Sort Key: ((1 - matest0_3.id))"), "p1770:\n{p1770}");
    assert!(p1770.contains("Output: matest0_3.id, (1 - matest0_3.id)"), "p1770:\n{p1770}");

    let p1793 = text_col(&rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT 1 - id AS c FROM (SELECT id FROM matest3 t1 UNION ALL SELECT id * 2 FROM matest3 t2) ss ORDER BY c",
    ));
    let expected_1793 = vec![
        "Result",
        "  Output: ((1 - t1.id))",
        "  ->  Merge Append",
        "        Sort Key: ((1 - t1.id))",
        "        ->  Index Scan using matest3i on public.matest3 t1",
        "              Output: t1.id, (1 - t1.id)",
        "        ->  Sort",
        "              Output: ((t2.id * 2)), ((1 - (t2.id * 2)))",
        "              Sort Key: ((1 - (t2.id * 2)))",
        "              ->  Seq Scan on public.matest3 t2",
        "                    Output: (t2.id * 2), (1 - (t2.id * 2))",
    ];
    assert_eq!(p1793, expected_1793);
    let out_1793 = rows(
        &mut s,
        "SELECT 1 - id AS c FROM (SELECT id FROM matest3 t1 UNION ALL SELECT id * 2 FROM matest3 t2) ss ORDER BY c",
    );
    assert_eq!(
        out_1793,
        vec![
            vec![Datum::Int4(-11)],
            vec![Datum::Int4(-9)],
            vec![Datum::Int4(-5)],
            vec![Datum::Int4(-4)],
        ]
    );
}

#[test]
fn returning_787_triggered_view_propagates_base_rowmarks() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE foo (f1 serial, f2 text, f3 int DEFAULT 42)");
    execute(&mut s, "ALTER TABLE foo ADD COLUMN f4 int8 DEFAULT 99");
    execute(&mut s, "CREATE TEMP TABLE foo_child () INHERITS (foo)");
    execute(&mut s, "DROP TABLE foo_child");
    execute(&mut s, "INSERT INTO foo VALUES (3, 'zoo2', 58, 99)");
    execute(&mut s, "CREATE TEMP TABLE joinme (f2j text, other int)");
    execute(&mut s, "INSERT INTO joinme VALUES ('zoo2', 54321)");
    execute(&mut s, "CREATE TEMP VIEW joinview AS SELECT foo.*, other FROM foo JOIN joinme ON (f2 = f2j)");
    execute(
        &mut s,
        "CREATE OR REPLACE FUNCTION joinview_upd_trig_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE foo SET f1 = new.f1, f3 = new.f3, f4 = new.f4 * 10 FROM joinme WHERE f2 = f2j AND f2 = old.f2 RETURNING WITH (new AS n) new.f1, n.f4 INTO new.f1, new.f4; RETURN NEW; END; $$",
    );
    execute(
        &mut s,
        "CREATE TRIGGER joinview_upd_trig INSTEAD OF UPDATE ON joinview FOR EACH ROW EXECUTE FUNCTION joinview_upd_trig_fn()",
    );

    let plan = text_col(&rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) UPDATE joinview SET f3 = f3 + 1, f4 = 7 WHERE f3 = 58 RETURNING old.*, new.*, *, new.f3 - old.f3 AS delta_f3",
    ));
    let expected = vec![
        "Update on pg_temp.joinview",
        "  Output: old.f1, old.f2, old.f3, old.f4, old.other, new.f1, new.f2, new.f3, new.f4, new.other, joinview.f1, joinview.f2, joinview.f3, joinview.f4, joinview.other, (new.f3 - old.f3)",
        "  ->  Hash Join",
        "        Output: (foo.f3 + 1), '7'::bigint, ROW(foo.f1, foo.f2, foo.f3, foo.f4, joinme.other), foo.ctid, joinme.ctid, foo.tableoid",
        "        Hash Cond: (joinme.f2j = foo.f2)",
        "        ->  Seq Scan on pg_temp.joinme",
        "              Output: joinme.other, joinme.ctid, joinme.f2j",
        "        ->  Hash",
        "              Output: foo.f3, foo.f1, foo.f2, foo.f4, foo.ctid, foo.tableoid",
        "              ->  Seq Scan on pg_temp.foo",
        "                    Output: foo.f3, foo.f1, foo.f2, foo.f4, foo.ctid, foo.tableoid",
        "                    Filter: (foo.f3 = 58)",
    ];
    assert_eq!(plan, expected);
    let ret = rows(
        &mut s,
        "UPDATE joinview SET f3 = f3 + 1, f4 = 7 WHERE f3 = 58 RETURNING old.f3, new.f3, new.f4, new.f3 - old.f3",
    );
    assert_eq!(ret, vec![vec![Datum::Int4(58), Datum::Int4(59), Datum::Int8(70), Datum::Int4(1)]]);
}

#[test]
fn merge_2484_2500_cj_target_order_matches_pg187() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE cj_target (tid integer, balance float, val text)");
    execute(&mut s, "CREATE TABLE cj_source1 (sid1 integer, scat integer, delta integer)");
    execute(&mut s, "CREATE TABLE cj_source2 (sid2 integer, sval text)");
    execute(&mut s, "INSERT INTO cj_source1 VALUES (1, 10, 100), (1, 20, 200), (2, 20, 300), (3, 10, 400)");
    execute(&mut s, "INSERT INTO cj_source2 VALUES (1, 'initial source2'), (2, 'initial source2'), (3, 'initial source2')");
    execute(
        &mut s,
        "MERGE INTO cj_target t USING cj_source1 s1 INNER JOIN cj_source2 s2 ON sid1 = sid2 ON t.tid = sid1 WHEN NOT MATCHED THEN INSERT VALUES (sid1, delta, sval)",
    );
    execute(
        &mut s,
        "MERGE INTO cj_target t USING cj_source2 s2 INNER JOIN cj_source1 s1 ON sid1 = sid2 AND scat = 20 ON t.tid = sid1 WHEN NOT MATCHED THEN INSERT VALUES (sid2, delta, sval) WHEN MATCHED THEN DELETE",
    );
    execute(
        &mut s,
        "MERGE INTO cj_target t USING cj_source2 s2 INNER JOIN cj_source1 s1 ON sid1 = sid2 ON t.tid = sid1 WHEN NOT MATCHED THEN INSERT VALUES (sid2, delta + scat, sval) WHEN MATCHED THEN UPDATE SET val = val || ' updated by merge'",
    );
    execute(
        &mut s,
        "MERGE INTO cj_target t USING cj_source2 s2 INNER JOIN cj_source1 s1 ON sid1 = sid2 AND scat = 20 ON t.tid = sid1 WHEN MATCHED THEN UPDATE SET val = val || ' ' || delta::text",
    );
    let got = rows(&mut s, "SELECT tid, balance, val FROM cj_target");
    assert_eq!(
        got,
        vec![
            vec![Datum::Int4(3), Datum::Float8(400.0), Datum::Text("initial source2 updated by merge".into())],
            vec![Datum::Int4(1), Datum::Float8(220.0), Datum::Text("initial source2 200".into())],
            vec![Datum::Int4(1), Datum::Float8(110.0), Datum::Text("initial source2 200".into())],
            vec![Datum::Int4(2), Datum::Float8(320.0), Datum::Text("initial source2 300".into())],
        ]
    );
    execute(
        &mut s,
        "MERGE INTO cj_target t USING (SELECT *, 'join input'::text AS phv FROM cj_source1) fj FULL JOIN cj_source2 fj2 ON fj.scat = fj2.sid2 * 10 ON t.tid = fj.scat WHEN NOT MATCHED THEN INSERT (tid, balance, val) VALUES (fj.scat, fj.delta, fj.phv)",
    );
    let got2 = rows(&mut s, "SELECT tid, balance, val FROM cj_target");
    assert_eq!(got2.len(), 9);
    assert_eq!(got2[1], vec![Datum::Int4(1), Datum::Float8(220.0), Datum::Text("initial source2 200".into())]);
    assert_eq!(got2[2], vec![Datum::Int4(1), Datum::Float8(110.0), Datum::Text("initial source2 200".into())]);
}
