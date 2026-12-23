//! Index conditions and combined bitmap scans. The plans are recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

const TABLE: &str = "CREATE TABLE z(a int, b int, c int, f bool, t text COLLATE \"C\"); CREATE INDEX za ON z(a); CREATE INDEX zb ON z(b); CREATE INDEX zf ON z(f); CREATE INDEX zac ON z(a, c); CREATE INDEX zp ON z(c) WHERE b > 10; CREATE INDEX zt ON z(t)";

/// Conditions on `z` and their plans with `enable_seqscan = off`.
const PLANS: &[(&str, &[&str])] = &[
    (
        "a IS NOT NULL",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (a IS NOT NULL)",
            "  ->  Bitmap Index Scan on zac",
            "        Index Cond: (a IS NOT NULL)",
        ],
    ),
    (
        "a IS NOT NULL AND a > 5",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a IS NOT NULL) AND (a > 5))",
            "  ->  Bitmap Index Scan on zac",
            "        Index Cond: ((a IS NOT NULL) AND (a > 5))",
        ],
    ),
    (
        "a IS NOT NULL AND a < 8 AND a = 5",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a IS NOT NULL) AND (a < 8) AND (a = 5))",
            "  ->  Bitmap Index Scan on zac",
            "        Index Cond: ((a IS NOT NULL) AND (a < 8) AND (a = 5))",
        ],
    ),
    (
        "a = 1 AND c IS NOT NULL",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (a = 1)",
            "  Filter: (c IS NOT NULL)",
            "  ->  Bitmap Index Scan on za",
            "        Index Cond: (a = 1)",
        ],
    ),
    (
        "a > 1 AND c = 2",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a > 1) AND (c = 2))",
            "  ->  Bitmap Index Scan on zac",
            "        Index Cond: ((a > 1) AND (c = 2))",
        ],
    ),
    (
        "1 = a AND 5 > c",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((1 = a) AND (5 > c))",
            "  ->  Bitmap Index Scan on zac",
            "        Index Cond: ((a = 1) AND (c < 5))",
        ],
    ),
    (
        "a = 1 AND b = 2",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a = 1) AND (b = 2))",
            "  ->  BitmapAnd",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 2)",
        ],
    ),
    (
        "a = 1 AND b = 2 AND t = 'x'",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((t = 'x'::text) AND (a = 1))",
            "  Filter: (b = 2)",
            "  ->  BitmapAnd",
            "        ->  Bitmap Index Scan on zt",
            "              Index Cond: (t = 'x'::text)",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
        ],
    ),
    (
        "a = 1 OR b = 2",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a = 1) OR (b = 2))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 2)",
        ],
    ),
    (
        "a = 1 OR a = 2",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a = 1) OR (a = 2))",
            "  ->  Bitmap Index Scan on zac",
            "        Index Cond: (a = ANY ('{1,2}'::integer[]))",
        ],
    ),
    (
        "b = 3 OR a = 1 OR a = 2",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((b = 3) OR ((a = 1) OR (a = 2)))",
            "  Filter: ((b = 3) OR (a = 1) OR (a = 2))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 3)",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = ANY ('{1,2}'::integer[]))",
        ],
    ),
    (
        "(a = 1 AND c = 2) OR b = 3",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (((a = 1) AND (c = 2)) OR (b = 3))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: ((a = 1) AND (c = 2))",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 3)",
        ],
    ),
    (
        "(a = 1 OR b = 3) AND c = 5",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (((a = 1) AND (c = 5)) OR (b = 3))",
            "  Filter: (c = 5)",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: ((a = 1) AND (c = 5))",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 3)",
        ],
    ),
    (
        "(a = 1 AND f IS NULL) OR b = 3",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (((a = 1) AND (f IS NULL)) OR (b = 3))",
            "  ->  BitmapOr",
            "        ->  BitmapAnd",
            "              ->  Bitmap Index Scan on zac",
            "                    Index Cond: (a = 1)",
            "              ->  Bitmap Index Scan on zf",
            "                    Index Cond: (f IS NULL)",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 3)",
        ],
    ),
    (
        "(a = 1 OR b = 3) AND (a = 2 OR b = 5)",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a = 1) OR (b = 3))",
            "  Filter: ((a = 2) OR (b = 5))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 3)",
        ],
    ),
    (
        "a = 1 OR a > 5",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a = 1) OR (a > 5))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a > 5)",
        ],
    ),
    (
        "a = 1 OR a = 2::bigint",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((a = 1) OR (a = '2'::bigint))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = '2'::bigint)",
        ],
    ),
    (
        "f",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: f",
            "  ->  Bitmap Index Scan on zf",
            "        Index Cond: (f = true)",
        ],
    ),
    (
        "NOT f",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (NOT f)",
            "  ->  Bitmap Index Scan on zf",
            "        Index Cond: (f = false)",
        ],
    ),
    (
        "f IS TRUE",
        &[
            "Bitmap Heap Scan on z",
            "  Filter: (f IS TRUE)",
            "  ->  Bitmap Index Scan on zf",
            "        Index Cond: (f = true)",
        ],
    ),
    (
        "c = 5 AND b > 11",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((c = 5) AND (b > 10))",
            "  Filter: (b > 11)",
            "  ->  Bitmap Index Scan on zp",
            "        Index Cond: (c = 5)",
        ],
    ),
    (
        "(c = 5 AND b > 11) OR a = 1",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: (((c = 5) AND (b > 10)) OR (a = 1))",
            "  Filter: (((c = 5) AND (b > 11)) OR (a = 1))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zp",
            "              Index Cond: (c = 5)",
            "        ->  Bitmap Index Scan on zac",
            "              Index Cond: (a = 1)",
        ],
    ),
    (
        "t LIKE 'foo%'",
        &[
            "Bitmap Heap Scan on z",
            "  Filter: (t ~~ 'foo%'::text)",
            "  ->  Bitmap Index Scan on zt",
            "        Index Cond: ((t >= 'foo'::text) AND (t < 'fop'::text))",
        ],
    ),
    (
        "t LIKE 'foo%bar' AND t > 'a' AND b = 1",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((b = 1) AND (t > 'a'::text))",
            "  Filter: (t ~~ 'foo%bar'::text)",
            "  ->  BitmapAnd",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 1)",
            "        ->  Bitmap Index Scan on zt",
            "              Index Cond: ((t >= 'foo'::text) AND (t < 'fop'::text) AND (t > 'a'::text))",
        ],
    ),
    (
        "t LIKE 'foo%' OR b = 1",
        &[
            "Bitmap Heap Scan on z",
            "  Recheck Cond: ((t ~~ 'foo%'::text) OR (b = 1))",
            "  Filter: ((t ~~ 'foo%'::text) OR (b = 1))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on zt",
            "              Index Cond: ((t >= 'foo'::text) AND (t < 'fop'::text))",
            "        ->  Bitmap Index Scan on zb",
            "              Index Cond: (b = 1)",
        ],
    ),
];

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    let text = |row: &Vec<Datum>| match row.first() {
        Some(Datum::Text(line)) => line.to_string(),
        other => format!("{other:?}"),
    };
    rows(s, sql).iter().map(text).collect()
}

#[test]
fn plans_are_those_of_postgresql() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(TABLE).expect("table");
    s.simple_query("SET enable_seqscan = off").expect("set");
    for (condition, expected) in PLANS {
        assert_eq!(plan(&mut s, &format!("EXPLAIN (COSTS OFF) SELECT * FROM z WHERE {condition}")), *expected, "{condition}");
    }
}

#[test]
fn every_way_finds_the_same_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(TABLE).expect("table");
    let values = "SELECT nullif(g % 7, 6), nullif(g % 13, 12), nullif(g % 11, 10), \
                  CASE g % 3 WHEN 0 THEN true WHEN 1 THEN false END, \
                  (ARRAY['x', 'foo', 'foobar', 'fop', NULL])[1 + g % 5] FROM generate_series(1, 2000) g";
    s.simple_query(&format!("INSERT INTO z {values}")).expect("rows");
    let ways = ["enable_seqscan", "enable_bitmapscan", "enable_indexscan"];
    for (condition, _) in PLANS {
        let query = format!("SELECT ctid, * FROM z WHERE {condition} ORDER BY ctid");
        let mut found = Vec::new();
        for way in ways {
            for other in ways {
                s.simple_query(&format!("SET {other} = {}", if other == way { "on" } else { "off" })).expect("set");
            }
            found.push(rows(&mut s, &query));
        }
        assert_eq!(found[0], found[1], "bitmap scan for {condition}");
        assert_eq!(found[0], found[2], "index scan for {condition}");
    }
}

#[test]
fn a_bitmap_and_stops_at_the_first_empty_bitmap() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(TABLE).expect("table");
    s.simple_query("SET enable_seqscan = off").expect("set");
    let sql = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) SELECT * FROM z WHERE a = 1 AND b = 2";
    assert_eq!(
        plan(&mut s, sql),
        [
            "Bitmap Heap Scan on z (actual rows=0.00 loops=1)",
            "  Recheck Cond: ((a = 1) AND (b = 2))",
            "  ->  BitmapAnd (actual rows=0.00 loops=1)",
            "        ->  Bitmap Index Scan on zac (actual rows=0.00 loops=1)",
            "              Index Cond: (a = 1)",
            "              Index Searches: 1",
            "        ->  Bitmap Index Scan on zb (never executed)",
            "              Index Cond: (b = 2)",
            "              Index Searches: 0",
        ]
    );
}
