//! Wave 10G integration tests covering inlined `ANY` subplan test expressions
//! (`subselect:1019, 1040, 1061`) and `WITH x AS (...) SELECT * FROM x FOR UPDATE`
//! row-mark handling without keeping a spurious `Subquery Scan` (`subselect:2985`).

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn explain_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn inlined_any_subplan_hashes_when_param_is_on_rhs() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES (123, 456), (123, 4567890123456789), (4567890123456789, 123);
         CREATE TABLE inner_text (c1 text);
         INSERT INTO inner_text VALUES ('123'), ('999');
         CREATE FUNCTION bogus_int8_text_eq(int8, text) RETURNS boolean
           LANGUAGE sql AS 'select $1::text = $2';
         CREATE OPERATOR = (procedure = bogus_int8_text_eq, leftarg = int8, rightarg = text);",
    );

    let plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)",
    );
    assert_eq!(
        plan,
        vec![
            "Seq Scan on int8_tbl",
            "  Filter: (ANY ((q1)::text = (hashed SubPlan 1).col1))",
            "  SubPlan 1",
            "    ->  Seq Scan on inner_text",
        ],
        "unexpected plan: {plan:?}"
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text) ORDER BY q1, q2"),
        vec![
            vec![Datum::Int8(123), Datum::Int8(456)],
            vec![Datum::Int8(123), Datum::Int8(4567890123456789)],
        ]
    );

    execute(
        &mut s,
        "CREATE OR REPLACE FUNCTION bogus_int8_text_eq(int8, text) RETURNS boolean
           LANGUAGE sql AS 'select $1::text = $2 and $1::text = $2';",
    );
    let dup_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)",
    );
    assert!(
        dup_plan.iter().any(|l| l.contains("hashed SubPlan 1")),
        "expected hashed SubPlan 1 for duplicated AND: {dup_plan:?}"
    );
    assert!(
        !dup_plan.iter().any(|l| l.contains("Materialize")),
        "did not expect Materialize for duplicated AND: {dup_plan:?}"
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text) ORDER BY q1, q2"),
        vec![
            vec![Datum::Int8(123), Datum::Int8(456)],
            vec![Datum::Int8(123), Datum::Int8(4567890123456789)],
        ]
    );

    execute(
        &mut s,
        "CREATE OR REPLACE FUNCTION bogus_int8_text_eq(int8, text) RETURNS boolean
           LANGUAGE sql AS 'select $2 = $1::text';",
    );
    let flipped_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text)",
    );
    assert!(
        !flipped_plan.iter().any(|l| l.contains("hashed SubPlan")),
        "flipped operator must not hash: {flipped_plan:?}"
    );
    assert!(
        flipped_plan.iter().any(|l| l.contains("Materialize")),
        "flipped operator should materialize: {flipped_plan:?}"
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM int8_tbl WHERE q1 IN (SELECT c1 FROM inner_text) ORDER BY q1, q2"),
        vec![
            vec![Datum::Int8(123), Datum::Int8(456)],
            vec![Datum::Int8(123), Datum::Int8(4567890123456789)],
        ]
    );
}

#[test]
fn cte_for_update_elides_subquery_scan_without_pushing_row_marks() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE subselect_tbl (f1 int, f2 int, f3 float8);
         INSERT INTO subselect_tbl VALUES (1, 2, 3.0);
         CREATE TABLE other_tbl (a int);
         INSERT INTO other_tbl VALUES (1), (2);",
    );

    let plan = explain_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         WITH x AS (SELECT * FROM subselect_tbl)
         SELECT * FROM x FOR UPDATE",
    );
    assert_eq!(
        plan,
        vec![
            "Seq Scan on public.subselect_tbl",
            "  Output: subselect_tbl.f1, subselect_tbl.f2, subselect_tbl.f3",
        ],
        "unexpected plan: {plan:?}"
    );

    let oj_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF)
         WITH x AS (SELECT * FROM subselect_tbl)
         SELECT * FROM other_tbl LEFT JOIN x ON other_tbl.a = x.f1 FOR UPDATE",
    );
    assert!(
        oj_plan.iter().any(|l| l.contains("LockRows")),
        "expected LockRows on non-nullable side: {oj_plan:?}"
    );
}
