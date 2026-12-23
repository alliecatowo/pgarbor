//! GIN's pending list (PostgreSQL `ginfast.c`): rows inserted while `fastupdate` is on wait there until
//! VACUUM or `gin_clean_pending_list` merges them. The page count is the one the list takes. The
//! statements are those of PostgreSQL 18.6's `gin.sql`, whose first call reports more than 10 pages.

use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows, session};

fn count(out: Vec<Vec<Datum>>) -> i64 {
    match out.first().and_then(|r| r.first()) {
        Some(Datum::Int8(n)) => *n,
        other => panic!("not a count: {other:?}"),
    }
}

#[test]
fn the_pending_list_is_merged_by_clean_and_vacuum() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE gin_pending (i int4[]) WITH (autovacuum_enabled = off)");
    execute(
        &mut s,
        "CREATE INDEX gin_pending_idx ON gin_pending USING gin (i) WITH (fastupdate = on, gin_pending_list_limit = 4096)",
    );
    execute(&mut s, "INSERT INTO gin_pending SELECT array[1, 2, g] FROM generate_series(1, 20000) g");
    assert!(count(rows(&mut s, "SELECT gin_clean_pending_list('gin_pending_idx')")) > 10);
    // Merged: nothing is left to flush until more rows come in.
    assert_eq!(count(rows(&mut s, "SELECT gin_clean_pending_list('gin_pending_idx')")), 0);
    execute(&mut s, "INSERT INTO gin_pending SELECT array[3, 1, g] FROM generate_series(1, 10) g");
    assert!(count(rows(&mut s, "SELECT gin_clean_pending_list('gin_pending_idx')")) >= 1);
    execute(&mut s, "INSERT INTO gin_pending SELECT array[3, 1, g] FROM generate_series(1, 10) g");
    execute(&mut s, "VACUUM gin_pending");
    assert_eq!(count(rows(&mut s, "SELECT gin_clean_pending_list('gin_pending_idx')")), 0);
}
