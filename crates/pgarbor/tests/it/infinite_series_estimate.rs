//! PostgreSQL 18.6 estimates the default 1000 rows for a `generate_series` over infinite timestamps.

use crate::support::{rows, session};
use pgarbor::Database;

#[test]
fn an_infinite_timestamp_series_keeps_the_default_estimate() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "EXPLAIN SELECT * FROM generate_series(TIMESTAMPTZ '-infinity', TIMESTAMPTZ 'infinity', INTERVAL '1 day')";
    let plan = format!("{:?}", rows(&mut s, sql));
    assert!(plan.contains("rows=1000 "), "{plan}");
}
