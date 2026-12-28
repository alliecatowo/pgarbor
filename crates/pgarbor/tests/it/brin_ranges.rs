//! BRIN ranges cover the heap blocks of the rows' `ctid`s (PostgreSQL `brin.c`). The counts are the ones
//! PostgreSQL 18.6 returns for `brin.sql`'s summarize calls.

use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows};

/// A count from `count(*)` (int8) or a `brin_summarize_*` call (int4, `prorettype => 'int4'`).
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
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE brin_blocks (value int)");
    execute(&mut s, "CREATE INDEX brin_blocks_idx ON brin_blocks USING brin (value) WITH (pages_per_range = 2)");
    // 583 rows fill blocks 0 and 1 and put 131 rows on block 2 (PostgreSQL 18.6 packs 226 single-int rows a block).
    execute(&mut s, "INSERT INTO brin_blocks SELECT 1 FROM generate_series(1, 583)");
    // Range 0 covers blocks 0 and 1, range 1 covers blocks 2 and 3: summarize range 0, then range 2.
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 0)")), 0);
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 2)")), 1);
    // Nothing is left to summarize, and a block past the end of the table has no range.
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 4294967295)")), 0);
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_new_values('brin_blocks_idx')")), 0);
    assert_eq!(count(rows(&mut s, "SELECT brin_summarize_range('brin_blocks_idx', 4294967294)")), 0);
}

/// PostgreSQL 18.6 packs 226 single-int rows a block, so 131 of 583 rows are on block 2.
#[test]
fn ctids_follow_the_page_fill() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE ctid_blocks (value int)");
    execute(&mut s, "INSERT INTO ctid_blocks SELECT 1 FROM generate_series(1, 583)");
    assert_eq!(count(rows(&mut s, "SELECT count(*) FROM ctid_blocks WHERE ctid > '(2,0)'::tid")), 131);
}

/// The single text column of the first row.
fn text(out: Vec<Vec<Datum>>) -> String {
    match out.first().and_then(|r| r.first()) {
        Some(Datum::Text(t)) => t.to_string(),
        other => panic!("not text: {other:?}"),
    }
}

/// PostgreSQL 18.6: `fillfactor = 10` holds three such rows a page, also after ALTER TABLE rewrote them.
#[test]
fn a_rewrite_fills_pages_by_the_new_rows() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE wide (a int, b text) WITH (fillfactor = 10)");
    execute(&mut s, "INSERT INTO wide SELECT 1, repeat('x', 200) FROM generate_series(1, 8)");
    let last = "SELECT ctid::text FROM wide ORDER BY ctid DESC LIMIT 1";
    assert_eq!(text(rows(&mut s, last)), "(2,2)");
    execute(&mut s, "ALTER TABLE wide ALTER a TYPE bigint");
    assert_eq!(text(rows(&mut s, last)), "(2,2)");
}

/// PostgreSQL 18.6: the rows of a failed insert keep their space, until VACUUM truncates it.
#[test]
fn a_failed_insert_keeps_its_page() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE kept (a int NOT NULL)");
    let failed = "INSERT INTO kept SELECT CASE WHEN i = 300 THEN NULL ELSE 1 END FROM generate_series(1, 300) i";
    assert!(s.simple_query(failed).is_err());
    assert_eq!(count(rows(&mut s, "SELECT pg_relation_size('kept')")), 16384);
    execute(&mut s, "INSERT INTO kept VALUES (1)");
    assert_eq!(text(rows(&mut s, "SELECT ctid::text FROM kept")), "(1,74)");
}

/// Under ReadCommitted, VACUUM must propagate `catalog_retry` when unrelated DDL commits
/// concurrently rather than silently skipping BRIN summarization.
#[test]
fn vacuum_summarizes_brin_despite_concurrent_unrelated_ddl() {
    use pgarbor::SessionOptions;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let (db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE brin_ddl (id int, pad text) WITH (fillfactor = 10, autovacuum_enabled = off)");
    execute(&mut s, "INSERT INTO brin_ddl SELECT i, repeat('a', 200) FROM generate_series(1, 20) i");
    execute(&mut s, "CREATE INDEX brin_ddl_idx ON brin_ddl USING brin (id) WITH (pages_per_range = 1)");

    let db = Arc::new(db);
    let stop = Arc::new(AtomicBool::new(false));
    let ddl_db = Arc::clone(&db);
    let ddl_stop = Arc::clone(&stop);
    let ddl_worker = thread::spawn(move || {
        let mut d = ddl_db.session("main", SessionOptions::default()).expect("ddl session");
        let mut n = 0u64;
        while !ddl_stop.load(Ordering::Relaxed) {
            let tbl = format!("brin_noise_{n}");
            let _ = d.simple_query(&format!("CREATE TABLE {tbl} (x int)"));
            let _ = d.simple_query(&format!("DROP TABLE {tbl}"));
            n += 1;
        }
    });

    for iter in 0..15 {
        execute(&mut s, "INSERT INTO brin_ddl SELECT 100 + i, repeat('b', 200) FROM generate_series(1, 3) i");
        execute(&mut s, "SELECT brin_desummarize_range('brin_ddl_idx', 0)");
        execute(&mut s, "VACUUM brin_ddl");
        assert_eq!(
            count(rows(&mut s, "SELECT brin_summarize_new_values('brin_ddl_idx')")),
            0,
            "iteration {iter}: VACUUM skipped BRIN summarization under concurrent unrelated DDL"
        );
    }

    stop.store(true, Ordering::Relaxed);
    ddl_worker.join().expect("ddl worker");
}

#[test]
fn bitmap_index_scan_row_count_matches_pg187_across_dml_and_ranges() {
    use support::seen;
    fn index_actual_rows(plan: &str) -> String {
        for part in plan.split("; ") {
            if part.contains("Bitmap Index Scan") {
                if let Some(actual) = part.split("actual ").nth(1) {
                    if let Some(after) = actual.split("rows=").nth(1) {
                        return after.split(' ').next().unwrap_or("").to_string();
                    }
                }
            }
        }
        panic!("no Bitmap Index Scan in plan: {plan}");
    }

    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE brin_t(a int, b text)");
    execute(&mut s, "INSERT INTO brin_t SELECT i, repeat('x', 50) FROM generate_series(1, 10000) i");
    execute(&mut s, "CREATE INDEX brin_t_a_idx ON brin_t USING brin(a) WITH (pages_per_range = 1)");
    execute(&mut s, "ANALYZE brin_t");
    execute(&mut s, "SET enable_seqscan = off");

    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a BETWEEN 100 AND 120")), "10.00");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a = 500")), "10.00");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a = -999")), "0.00");

    execute(&mut s, "DELETE FROM brin_t WHERE a BETWEEN 50 AND 150");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a BETWEEN 100 AND 120")), "10.00");

    execute(&mut s, "UPDATE brin_t SET a = 500 WHERE a = 9000");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a = 500")), "20.00");

    // 500 new rows fill page 103 (sharing it with the moved updated row) and pages 104..108,
    // so 7 distinct heap pages match (PG 18.7 reports 70.00, not 80.00).
    execute(&mut s, "INSERT INTO brin_t SELECT 500, repeat('y', 50) FROM generate_series(1, 500)");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a = 500")), "70.00");

    execute(&mut s, "SELECT brin_desummarize_range('brin_t_a_idx', 0)");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a = 5")), "60.00");

    execute(&mut s, "SELECT brin_summarize_new_values('brin_t_a_idx')");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_t WHERE a = 500")), "70.00");

    // Trailing deletes without VACUUM keep their heap pages in PG 18.7.
    execute(&mut s, "CREATE TABLE brin_td(a int)");
    execute(&mut s, "INSERT INTO brin_td SELECT generate_series(1, 10000)");
    execute(&mut s, "CREATE INDEX brin_td_idx ON brin_td USING brin(a) WITH (pages_per_range = 1)");
    execute(&mut s, "ANALYZE brin_td");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_td WHERE a > 9000")), "60.00");
    execute(&mut s, "DELETE FROM brin_td WHERE a > 5000");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_td WHERE a > 9000")), "60.00");
    execute(&mut s, "VACUUM brin_td");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_td WHERE a > 9000")), "0.00");

    // Empty table before/after insert, delete, and VACUUM truncation.
    execute(&mut s, "CREATE TABLE brin_e(a int)");
    execute(&mut s, "CREATE INDEX brin_e_idx ON brin_e USING brin(a) WITH (pages_per_range = 1)");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_e WHERE a = 1")), "0.00");
    execute(&mut s, "INSERT INTO brin_e SELECT i FROM generate_series(1, 500) i");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_e WHERE a = 1")), "30.00");
    // Unsummarized pages 1 and 2 remain after DELETE until VACUUM (range 0 was summarized empty at build).
    execute(&mut s, "DELETE FROM brin_e");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_e WHERE a = 1")), "20.00");
    execute(&mut s, "VACUUM brin_e");
    assert_eq!(index_actual_rows(&seen(&mut s, "EXPLAIN ANALYZE SELECT * FROM brin_e WHERE a = 1")), "0.00");
}
