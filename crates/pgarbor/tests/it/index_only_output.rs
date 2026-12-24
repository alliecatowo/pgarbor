//! `EXPLAIN VERBOSE` of an index-only scan over an index with a column it cannot return. Expected plans
//! are from PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn only_read_columns_are_listed_when_one_is_not_returnable() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE g (p point)",
        "INSERT INTO g SELECT point(i, i) FROM generate_series(1, 1000) i",
        "CREATE INDEX g_multi ON g USING gist (circle(p, 1), p)",
        "SET enable_seqscan = off",
        "SET enable_bitmapscan = off",
    ] {
        execute(&mut s, sql);
    }
    let plan = |s: &mut pgarbor::Session, sql: &str| -> Vec<String> {
        rows(s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"))
            .iter()
            .map(|r| match &r[0] {
                Datum::Text(t) => t.clone(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let count = plan(&mut s, "SELECT count(*) FROM g");
    assert!(count.iter().any(|l| l.contains("Index Only Scan")), "{count:?}");
    assert!(!count.iter().any(|l| l.ends_with("Output: p")), "{count:?}");
    let read = plan(&mut s, "SELECT p FROM g WHERE circle(p, 1) @> circle(point(0, 0), 0.95)");
    assert!(read.iter().any(|l| l.trim() == "Output: p"), "{read:?}");
}
