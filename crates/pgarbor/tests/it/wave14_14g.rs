//! Integration tests for Wave 14 Lane 14G:
//! - `join:2677,2741`: elide trivial non-merged lateral `Subquery Scan` directly over a
//!   `Seq Scan` whose `Filter` references an outer column (PG `trivial_subqueryscan`).
//! - `join:4558,4652`: defer replacing unread outer-column outputs of simple table-less
//!   lateral subqueries until `prepjointree::settle_entries` records lateral ordering.
//! - `join:4800,4836`: replace unread constant outputs in `remove_unused_subquery_outputs`
//!   (`Output: NULL::integer`) while keeping lateral order for `i4, ss1` and preserving
//!   read constant outputs (`join:4710`).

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
fn join_2677_elides_trivial_lateral_subquery_scan_over_filtered_seq_scan() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int8_tbl(q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789)",
    );
    let plan = text_col(&rows(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM int8_tbl t1 LEFT JOIN int8_tbl t2 LEFT JOIN LATERAL (SELECT * FROM int8_tbl t3 WHERE t3.q1 = t2.q1 OFFSET 0) s ON t2.q1 = 1 ON true",
    ));
    assert_eq!(
        plan,
        vec![
            "Nested Loop Left Join",
            "  ->  Seq Scan on int8_tbl t1",
            "  ->  Materialize",
            "        ->  Nested Loop Left Join",
            "              Join Filter: (t2.q1 = 1)",
            "              ->  Seq Scan on int8_tbl t2",
            "              ->  Seq Scan on int8_tbl t3",
            "                    Filter: (q1 = t2.q1)",
        ]
    );
}

#[test]
fn join_4558_and_4652_preserve_lateral_order_for_nulled_outputs() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int4_tbl(f1 int4)");
    execute(&mut s, "INSERT INTO int4_tbl VALUES (0),(123456),(-123456),(2147483647),(-2147483647)");
    execute(&mut s, "CREATE TABLE int8_tbl(q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789)",
    );

    let p4558 = text_col(&rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT ss.z FROM (SELECT 1) s1 LEFT JOIN ((SELECT 1) s2 LEFT JOIN (SELECT 1 AS x) v ON true CROSS JOIN (LATERAL (SELECT coalesce(v.x, 0) AS z, f1 FROM int4_tbl) ss CROSS JOIN LATERAL (SELECT ss.f1 OFFSET 0) g)) ON true",
    ))
    .join("\n");
    let pos_int4 = p4558.find("Seq Scan on public.int4_tbl").expect("int4_tbl scan");
    let pos_null = p4558.find("Output: NULL::integer").expect("nulled lateral output");
    assert!(pos_int4 < pos_null, "expected int4_tbl before nulled lateral Result:\n{p4558}");
    let r4558 = rows(
        &mut s,
        "SELECT ss.z FROM (SELECT 1) s1 LEFT JOIN ((SELECT 1) s2 LEFT JOIN (SELECT 1 AS x) v ON true CROSS JOIN (LATERAL (SELECT coalesce(v.x, 0) AS z, f1 FROM int4_tbl) ss CROSS JOIN LATERAL (SELECT ss.f1 OFFSET 0) g)) ON true",
    );
    assert_eq!(r4558, vec![vec![Datum::Int4(1)]; 5]);

    execute(&mut s, "BEGIN");
    execute(&mut s, "SET LOCAL from_collapse_limit TO 2");
    let p4652 = text_col(&rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM int8_tbl t1 LEFT JOIN (SELECT coalesce(t2.q1 + x, 0) FROM int8_tbl t2, LATERAL (SELECT t3.q1 AS x FROM int8_tbl t3, LATERAL (SELECT t2.q1, t3.q1 OFFSET 0) s)) ON true",
    ))
    .join("\n");
    execute(&mut s, "ROLLBACK");
    let pos_t2 = p4652.find("Seq Scan on public.int8_tbl t2").expect("t2 scan");
    let pos_t3 = p4652.find("Seq Scan on public.int8_tbl t3").expect("t3 scan");
    let pos_null_pair = p4652.find("Output: NULL::bigint, NULL::bigint").expect("nulled pair");
    assert!(
        pos_t2 < pos_t3 && pos_t3 < pos_null_pair,
        "expected t2, t3 before nulled lateral Result:\n{p4652}"
    );
}

#[test]
fn join_4800_and_4836_null_unused_limit_outputs_and_keep_lateral_order() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int4_tbl(f1 int4)");
    execute(&mut s, "INSERT INTO int4_tbl VALUES (0),(123456),(-123456),(2147483647),(-2147483647)");
    execute(&mut s, "CREATE TABLE int8_tbl(q1 int8, q2 int8)");
    execute(
        &mut s,
        "INSERT INTO int8_tbl VALUES (123,456),(123,4567890123456789),(4567890123456789,123),(4567890123456789,4567890123456789),(4567890123456789,-4567890123456789)",
    );

    let p4800 = text_col(&rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM int8_tbl i8 INNER JOIN (SELECT (SELECT true) AS x FROM int4_tbl i4, LATERAL (SELECT i4.f1 AS y LIMIT 1) ss1 WHERE i4.f1 = 0) ss2 ON true RIGHT JOIN (SELECT false AS z) ss3 ON true, LATERAL (SELECT i8.q2 AS q2l WHERE x LIMIT 1) ss4 WHERE i8.q2 = 123",
    ))
    .join("\n");
    let pos_i4 = p4800.find("Seq Scan on public.int4_tbl i4").expect("i4 scan");
    let pos_null = p4800.find("Output: NULL::integer").expect("nulled ss1");
    assert!(pos_i4 < pos_null, "expected i4 before lateral ss1:\n{p4800}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT * FROM int8_tbl i8 INNER JOIN (SELECT (SELECT true) AS x FROM int4_tbl i4, LATERAL (SELECT i4.f1 AS y LIMIT 1) ss1 WHERE i4.f1 = 0) ss2 ON true RIGHT JOIN (SELECT false AS z) ss3 ON true, LATERAL (SELECT i8.q2 AS q2l WHERE x LIMIT 1) ss4 WHERE i8.q2 = 123",
        ),
        vec![vec![
            Datum::Int8(4567890123456789),
            Datum::Int8(123),
            Datum::Bool(true),
            Datum::Bool(false),
            Datum::Int8(123),
        ]]
    );

    let p4836 = text_col(&rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM int8_tbl i8 INNER JOIN (SELECT (SELECT true) AS x FROM int4_tbl i4, LATERAL (SELECT 1 AS y LIMIT 1) ss1 WHERE i4.f1 = 0) ss2 ON true RIGHT JOIN (SELECT false AS z) ss3 ON true, LATERAL (SELECT i8.q2 AS q2l WHERE x LIMIT 1) ss4 WHERE i8.q2 = 123",
    ))
    .join("\n");
    let lines: Vec<&str> = p4836.lines().map(str::trim).collect();
    assert!(
        lines
            .windows(4)
            .any(|w| w == ["->  Limit", "Output: NULL::integer", "->  Result", "Output: NULL::integer"]),
        "expected unused const 1 replaced with NULL::integer:\n{p4836}"
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT * FROM int8_tbl i8 INNER JOIN (SELECT (SELECT true) AS x FROM int4_tbl i4, LATERAL (SELECT 1 AS y LIMIT 1) ss1 WHERE i4.f1 = 0) ss2 ON true RIGHT JOIN (SELECT false AS z) ss3 ON true, LATERAL (SELECT i8.q2 AS q2l WHERE x LIMIT 1) ss4 WHERE i8.q2 = 123",
        ),
        vec![vec![
            Datum::Int8(4567890123456789),
            Datum::Int8(123),
            Datum::Bool(true),
            Datum::Bool(false),
            Datum::Int8(123),
        ]]
    );
}
