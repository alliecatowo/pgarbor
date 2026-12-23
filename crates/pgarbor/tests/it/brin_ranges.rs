//! BRIN ranges cover the heap blocks of the rows' `ctid`s (PostgreSQL `brin.c`). The counts are the ones
//! PostgreSQL 18.6 returns for `brin.sql`'s summarize calls.

use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows, session};

fn count(out: Vec<Vec<Datum>>) -> i64 {
    match out.first().and_then(|r| r.first()) {
        // The summarize functions return `integer`, `count(*)` returns `bigint`.
        Some(Datum::Int4(n)) => i64::from(*n),
        Some(Datum::Int8(n)) => *n,
        other => panic!("not a count: {other:?}"),
    }
}

#[test]
fn summarizing_every_block_leaves_no_range_to_summarize() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE brin_blocks (value int)");
    execute(&mut s, "CREATE INDEX brin_blocks_idx ON brin_blocks USING brin (value) WITH (pages_per_range = 2)");
    // 583 rows fill blocks 0, 1 and 2 of the `ctid` numbering (291 rows a block).
    execute(&mut s, "INSERT INTO brin_blocks SELECT 1 FROM generate_series(1, 583)");
    assert_eq!(count(rows(&mut s, "SELECT count(*) FROM brin_blocks WHERE ctid > '(2,0)'::tid")), 1);
    // Range 0 covers blocks 0 and 1, range 1 covers block 2: summarize both explicitly.
    count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 0)"));
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 2)")), 1);
    // Nothing is left to summarize, and a block past the end of the table has no range.
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 4294967295)")), 0);
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_new_values('brin_blocks_idx')")), 0);
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 4294967294)")), 0);
}
