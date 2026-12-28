//! Wave 7E regression tests targeting PG 18.7 suites:
//! `rangefuncs`, `merge`, `returning`, and `updatable_views`.
//!
//! Register in `crates/pgarbor/tests/it/main.rs`:
//! `mod wave7_7e;`

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn explain_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => Some(line),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn notices_of(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    s.simple_query(sql)
        .expect(sql)
        .into_iter()
        .flat_map(|o| o.notices)
        .map(|n| n.message.clone())
        .collect()
}

#[test]
fn rangefuncs_extractq2_2_opt_simplifies_to_seq_scan() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES
           (123, 456),
           (123, 4567890123456789),
           (4567890123456789, 123),
           (4567890123456789, 4567890123456789),
           (4567890123456789, -4567890123456789);
         CREATE FUNCTION extractq2(t int8_tbl) RETURNS int8 AS $$
           SELECT t.q2
         $$ LANGUAGE sql IMMUTABLE;
         CREATE FUNCTION extractq2_2(t int8_tbl) RETURNS TABLE(ret1 int8) AS $$
           SELECT extractq2(t) OFFSET 0
         $$ LANGUAGE sql IMMUTABLE;
         CREATE FUNCTION extractq2_2_opt(t int8_tbl) RETURNS TABLE(ret1 int8) AS $$
           SELECT extractq2(t)
         $$ LANGUAGE sql IMMUTABLE;",
    );
    let opt_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) SELECT x FROM int8_tbl, extractq2_2_opt(int8_tbl) f(x)",
    );
    assert!(opt_plan.contains("Seq Scan on public.int8_tbl"), "{opt_plan}");
    assert!(opt_plan.contains("Output: int8_tbl.q2"), "{opt_plan}");
    assert!(!opt_plan.contains("Nested Loop"), "{opt_plan}");
    assert!(!opt_plan.contains("Result"), "{opt_plan}");

    let got = rows(&mut s, "SELECT x FROM int8_tbl, extractq2_2_opt(int8_tbl) f(x)");
    assert_eq!(
        got,
        vec![
            vec![Datum::Int8(456)],
            vec![Datum::Int8(4567890123456789)],
            vec![Datum::Int8(123)],
            vec![Datum::Int8(4567890123456789)],
            vec![Datum::Int8(-4567890123456789)],
        ]
    );

    let offset_plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) SELECT x FROM int8_tbl, extractq2_2(int8_tbl) f(x)",
    );
    assert!(offset_plan.contains("Nested Loop"), "{offset_plan}");
    assert!(offset_plan.contains("Result"), "{offset_plan}");
}

#[test]
fn updatable_views_merge_values_alias_and_snoop_order() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE base_tbl (person text, visibility text);
         INSERT INTO base_tbl VALUES ('Tom', 'public'), ('Dick', 'private'), ('Harry', 'public');
         CREATE FUNCTION snoop(anyelement) RETURNS boolean AS $$
         BEGIN RAISE NOTICE 'snooped value: %', $1; RETURN true; END;
         $$ LANGUAGE plpgsql COST 0.000001;
         CREATE VIEW rw_view1 WITH (security_barrier = true) AS
           SELECT person FROM base_tbl WHERE visibility = 'public';
         CREATE VIEW rw_view2 WITH (security_barrier = true) AS
           SELECT * FROM rw_view1 WHERE snoop(person);",
    );

    let p1 = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         MERGE INTO rw_view1 t
           USING (VALUES ('Tom'), ('Dick'), ('Harry')) AS v(person) ON t.person = v.person
           WHEN MATCHED AND snoop(t.person) THEN UPDATE SET person = v.person",
    );
    assert!(p1.contains("Join Filter: (base_tbl.person = \"*VALUES*\".column1)"), "{p1}");
    assert!(p1.contains("Values Scan on \"*VALUES*\""), "{p1}");

    let p2 = explain_text(
        &mut s,
        "EXPLAIN (costs off)
         MERGE INTO rw_view2 t
           USING (VALUES ('Tom'), ('Dick'), ('Harry')) AS v(person) ON t.person = v.person
           WHEN MATCHED AND snoop(t.person) THEN UPDATE SET person = v.person",
    );
    assert!(p2.contains("Join Filter: (base_tbl.person = \"*VALUES*\".column1)"), "{p2}");
    assert!(p2.contains("Values Scan on \"*VALUES*\""), "{p2}");

    let notices = notices_of(
        &mut s,
        "MERGE INTO rw_view2 t
           USING (VALUES ('Tom'), ('Dick'), ('Harry')) AS v(person) ON t.person = v.person
           WHEN MATCHED AND snoop(t.person) THEN UPDATE SET person = v.person",
    );
    assert_eq!(
        notices,
        vec![
            "snooped value: Tom",
            "snooped value: Tom",
            "snooped value: Harry",
            "snooped value: Harry",
        ]
    );
}

#[test]
fn updatable_views_bug_17972_nested_security_barrier_with_rule() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t1 (a int);
         INSERT INTO t1 VALUES (1), (2), (3);
         CREATE VIEW v1 WITH (security_barrier = true) AS SELECT * FROM t1;
         CREATE RULE v1_upd_rule AS ON UPDATE TO v1 DO INSTEAD
           UPDATE t1 SET a = NEW.a WHERE a = OLD.a;
         CREATE VIEW v2 WITH (security_barrier = true) AS
           SELECT * FROM v1 WHERE EXISTS (SELECT 1);",
    );

    let plan = explain_text(&mut s, "EXPLAIN (costs off) UPDATE v2 SET a = 1");
    assert!(plan.contains("InitPlan 1"), "{plan}");
    assert!(plan.contains("One-Time Filter: (InitPlan 1).col1"), "{plan}");
    assert!(plan.contains("Seq Scan on t1 t1_1"), "{plan}");

    execute(
        &mut s,
        "CREATE VIEW v3 WITH (security_barrier = true) AS
           SELECT * FROM v1 WHERE a = 2;
         UPDATE v3 SET a = 20;",
    );
    assert_eq!(
        rows(&mut s, "SELECT a FROM t1 ORDER BY a"),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(3)], vec![Datum::Int4(20)]]
    );

    // Contrast: a plain (non-security_barrier) ruled view still loses an outer barrier qual in PG 18.7.
    execute(
        &mut s,
        "CREATE TABLE t2 (a int);
         INSERT INTO t2 VALUES (1), (2), (3);
         CREATE VIEW p1 AS SELECT * FROM t2;
         CREATE RULE p1_upd_rule AS ON UPDATE TO p1 DO INSTEAD
           UPDATE t2 SET a = NEW.a WHERE a = OLD.a;
         CREATE VIEW p2 WITH (security_barrier = true) AS
           SELECT * FROM p1 WHERE a = 2;
         UPDATE p2 SET a = 20;",
    );
    assert_eq!(
        rows(&mut s, "SELECT a FROM t2 ORDER BY a"),
        vec![vec![Datum::Int4(20)], vec![Datum::Int4(20)], vec![Datum::Int4(20)]]
    );
}
