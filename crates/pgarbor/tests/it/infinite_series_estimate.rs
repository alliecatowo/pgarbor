//! PostgreSQL 18.6 estimates the default 1000 rows for a `generate_series` over infinite timestamps.

use pgarbor::Database;

#[test]
fn an_infinite_timestamp_series_keeps_the_default_estimate() {
    let db = Database::in_memory().expect("create");
    let mut s = db.connect().expect("session");
    let out = s
        .simple_query(
            "EXPLAIN SELECT * FROM generate_series(TIMESTAMPTZ '-infinity', TIMESTAMPTZ 'infinity', INTERVAL '1 day')",
        )
        .expect("explain");
    assert!(format!("{:?}", out[0].rows).contains("rows=1000 "), "{:?}", out[0].rows);
}
