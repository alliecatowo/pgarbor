//! Wave 13D integration tests: `subselect:1883` stable-vs-volatile notice counts,
//! `subselect:1565` Materialize/Subquery Scan output retention, `subselect:2276` & `2478`
//! join Output ordering, and `subselect:2601` & `2680` PHV wrapping rules.
use crate::support::{execute, rows, session};
use pgarbor::Database;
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

/// `subselect:1883` (and `1855`): a STABLE function in GROUP BY + outer `WHERE ss.v`
/// runs in both the scan Filter and the output projection (2 NOTICEs per qualifying row),
/// whereas a VOLATILE function stays above the aggregate (1 NOTICE per row).
#[test]
fn subselect_1883_stable_vs_volatile_tattle_notices() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (unique1 int, ten int);
         CREATE INDEX tenk1_unique1 ON tenk1 (unique1);
         INSERT INTO tenk1 SELECT i, i % 10 FROM generate_series(0, 9) i;
         ANALYZE tenk1;
         CREATE FUNCTION tattle(x int, y int) RETURNS bool LANGUAGE plpgsql STABLE AS $$
         BEGIN
           RAISE NOTICE 'x = %, y = %', x, y;
           RETURN x > y;
         END $$;",
    );
    let q = "SELECT * FROM (SELECT tattle(3, ten) AS v, count(*) FROM tenk1 WHERE unique1 < 3 GROUP BY 1) ss WHERE ss.v";
    let out = s.simple_query(q).expect("stable tattle query");
    let notices: Vec<String> = out.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect();
    assert_eq!(notices.len(), 6, "stable tattle should fire twice per qualifying row: {notices:?}");
    for y in [0, 1, 2] {
        let msg = format!("x = 3, y = {y}");
        assert_eq!(notices.iter().filter(|m| **m == msg).count(), 2, "notices: {notices:?}");
    }

    let q_partial = "SELECT * FROM (SELECT tattle(1, ten) AS v, count(*) FROM tenk1 WHERE unique1 < 3 GROUP BY 1) ss WHERE ss.v";
    let out_partial = s.simple_query(q_partial).expect("partial stable tattle query");
    let partial_notices: Vec<String> = out_partial.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect();
    assert_eq!(partial_notices.iter().filter(|m| *m == "x = 1, y = 0").count(), 2, "{partial_notices:?}");
    assert_eq!(partial_notices.iter().filter(|m| *m == "x = 1, y = 1").count(), 1, "{partial_notices:?}");
    assert_eq!(partial_notices.iter().filter(|m| *m == "x = 1, y = 2").count(), 1, "{partial_notices:?}");

    execute(&mut s, "ALTER FUNCTION tattle(int, int) VOLATILE;");
    let out_vol = s.simple_query(q).expect("volatile tattle query");
    let vol_notices: Vec<String> = out_vol.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect();
    assert_eq!(vol_notices.len(), 3, "volatile tattle should stay above aggregate and fire once per row: {vol_notices:?}");
}

/// `subselect:1565`: Materialize over Filter -> Subquery Scan preserves both output columns.
#[test]
fn subselect_1565_materialize_keeps_subquery_scan_columns() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int4_tbl (f1 int);
         INSERT INTO int4_tbl VALUES (0),(123456),(-123456),(2147483647),(-2147483647);
         ANALYZE int4_tbl;
         SET enable_hashjoin = off;
         SET enable_mergejoin = off;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT * FROM int4_tbl o WHERE (f1, f1) IN
           (SELECT f1, generate_series(1, 50) / 10 g FROM int4_tbl i GROUP BY f1)",
    );
    assert!(plan.contains("Materialize\n         Output: \"ANY_subquery\".f1, \"ANY_subquery\".g"), "{plan}");
    assert!(plan.contains("Subquery Scan on \"ANY_subquery\"\n               Output: \"ANY_subquery\".f1, \"ANY_subquery\".g"), "{plan}");
}

/// `subselect:2276` and `subselect:2478`: join Output ordering follows parent need order.
#[test]
fn subselect_2276_and_2478_join_output_order() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tenk1 (unique1 int, ten int, fivethous int);
         INSERT INTO tenk1 SELECT i, i % 10, i % 5000 FROM generate_series(0, 9) i;
         ANALYZE tenk1;
         CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789);
         ANALYZE int8_tbl;",
    );
    let p2276 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT t1.ten, sum(x) FROM
           tenk1 t1 LEFT JOIN LATERAL (
             SELECT t1.ten + t2.ten AS x, t2.fivethous FROM tenk1 t2
           ) ss ON t1.unique1 = ss.fivethous
         GROUP BY t1.ten
         ORDER BY t1.ten",
    );
    assert!(p2276.contains("Output: t1.ten, t2.ten"), "{p2276}");

    let p2478 = explain_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT t1.q1, x FROM
           int8_tbl t1 LEFT JOIN
           (int8_tbl t2 INNER JOIN
            LATERAL (SELECT t2.q2 AS x, * FROM int8_tbl t3) ss ON t2.q2 = ss.q1)
           ON t1.q1 = t2.q1
         ORDER BY 1, 2",
    );
    assert!(p2478.contains("Hash Join\n               Output: t2.q2, t2.q1"), "{p2478}");
}

/// `subselect:2601` and `subselect:2680`: lateral PHV under same lowest nulling outer join
/// is not double-wrapped, while a PHV across an additional outer join still wraps.
#[test]
fn subselect_2601_and_2680_phv_wrapping_and_rows() {
    let db = Database::in_memory().expect("in_memory");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE int8_tbl (q1 int8, q2 int8);
         INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789);
         ANALYZE int8_tbl;",
    );
    let q2601 = "SELECT ss2.* FROM
      int8_tbl t1 LEFT JOIN
      (int8_tbl t2 LEFT JOIN
       (SELECT coalesce(q1) AS x, * FROM int8_tbl t3) ss1 ON t2.q1 = ss1.q2 INNER JOIN
       LATERAL (SELECT ss1.x AS y, * FROM int8_tbl t4) ss2 ON t2.q2 = ss2.q1)
      ON t1.q2 = ss2.q1
    ORDER BY 1, 2, 3";
    let p2601 = explain_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q2601}"));
    assert!(p2601.contains("Output: (COALESCE(t3.q1)), t4.q1, t4.q2"), "{p2601}");
    assert!(!p2601.contains("((COALESCE(t3.q1)))"), "{p2601}");
    assert_eq!(rows(&mut s, q2601).len(), 24);

    let q_null = "SELECT t1.q1, ss2.y, ss2.q1 FROM
      int8_tbl t1 LEFT JOIN
      (int8_tbl t2 LEFT JOIN
       (SELECT coalesce(q1, 999) AS x, * FROM int8_tbl t3) ss1 ON t2.q1 = ss1.q2 INNER JOIN
       LATERAL (SELECT ss1.x AS y, * FROM int8_tbl t4) ss2 ON t2.q2 = ss2.q1)
      ON t1.q2 = ss2.q1
    ORDER BY 1, 2, 3";
    let null_rows = rows(&mut s, q_null);
    assert_eq!(null_rows.len(), 24);
    assert_eq!(null_rows.iter().filter(|r| r[1] == Datum::Null && r[2] == Datum::Null).count(), 2, "{null_rows:?}");

    let q2680 = "SELECT ss2.* FROM
      int8_tbl t1 LEFT JOIN
      (int8_tbl t2 LEFT JOIN
       (SELECT coalesce(q1) AS x, * FROM int8_tbl t3) ss1 ON t2.q1 = ss1.q2 LEFT JOIN
       LATERAL (SELECT ss1.x AS y, * FROM int8_tbl t4) ss2 ON t2.q2 = ss2.q1)
      ON t1.q2 = ss2.q1
    ORDER BY 1, 2, 3";
    let p2680 = explain_text(&mut s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {q2680}"));
    assert!(p2680.contains("Output: ((COALESCE(t3.q1))), t4.q1, t4.q2"), "{p2680}");
    assert_eq!(rows(&mut s, q2680).len(), 24);
}
