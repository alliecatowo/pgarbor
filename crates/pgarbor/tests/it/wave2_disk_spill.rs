//! Disk spill integration tests for external merge sort and partitioned hash aggregation
//! (issue #238). Expected row checksums recorded from PostgreSQL 18.7 oracle.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

const SETUP: &str = "
    CREATE TABLE spill_t (k int, v int, pad text);
    INSERT INTO spill_t SELECT (i * 7919) % 25000, i, repeat('x', 20) FROM generate_series(1, 25000) AS s(i);
    ANALYZE spill_t;
";

fn explain(s: &mut Session, sql: &str) -> String {
    let explain = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) {sql}");
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line) | Datum::Json(line)) => line,
        other => format!("{other:?}"),
    };
    rows(s, &explain).into_iter().map(text).collect::<Vec<_>>().join("\n")
}

#[test]
fn sort_spills_to_disk_and_matches_pg187() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    s.simple_query("SET work_mem = '64kB'").expect("set work_mem");

    let plan = explain(&mut s, "SELECT k, v, pad FROM spill_t ORDER BY k, v");
    assert!(plan.contains("Sort Method: external merge  Disk:"), "expected external merge disk spill:\n{plan}");

    let ordered = rows(&mut s, "SELECT k, v, pad FROM spill_t ORDER BY k, v");
    assert_eq!(ordered.len(), 25000);
    // Verify strictly ascending key order matching PG 18.7 oracle.
    let mut prev: Option<(i32, i32)> = None;
    let mut sum_v: i64 = 0;
    for row in &ordered {
        let (Datum::Int4(k), Datum::Int4(v), Datum::Text(pad)) = (&row[0], &row[1], &row[2]) else {
            panic!("unexpected row shape: {row:?}");
        };
        assert_eq!(pad.len(), 20);
        if let Some((pk, pv)) = prev {
            assert!((*k, *v) > (pk, pv), "out of order: ({k}, {v}) after ({pk}, {pv})");
        }
        prev = Some((*k, *v));
        sum_v += i64::from(*v);
    }
    assert_eq!(sum_v, 312_512_500);
    assert_eq!((&ordered[0][0], &ordered[0][1]), (&Datum::Int4(0), &Datum::Int4(25000)));
    assert_eq!((&ordered[1][0], &ordered[1][1]), (&Datum::Int4(1), &Datum::Int4(17679)));
    assert_eq!((&ordered[2][0], &ordered[2][1]), (&Datum::Int4(2), &Datum::Int4(10358)));
    assert_eq!((&ordered[24999][0], &ordered[24999][1]), (&Datum::Int4(24999), &Datum::Int4(7321)));
}

#[test]
fn hash_agg_spills_to_disk_and_matches_pg187() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    s.simple_query("SET work_mem = '64kB'; SET enable_sort = off").expect("set");

    let plan = explain(&mut s, "SELECT k, count(*), sum(v::bigint) FROM spill_t GROUP BY k");
    assert!(plan.contains("HashAggregate"), "expected HashAggregate:\n{plan}");
    assert!(plan.contains("Batches:"), "expected Batches line:\n{plan}");

    let grouped = rows(&mut s, "SELECT k, count(*), sum(v::bigint) FROM spill_t GROUP BY k");
    assert_eq!(grouped.len(), 25000);
    let mut total_count: i64 = 0;
    let mut total_sum: i64 = 0;
    for row in &grouped {
        let (Datum::Int4(_k), Datum::Int8(c), Datum::Int8(sv)) = (&row[0], &row[1], &row[2]) else {
            panic!("unexpected row shape: {row:?}");
        };
        assert_eq!(*c, 1);
        total_count += *c;
        total_sum += *sv;
    }
    assert_eq!(total_count, 25000);
    assert_eq!(total_sum, 312_512_500);
}
