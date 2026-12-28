//! PostgreSQL 18.6 estimates the default 1000 rows for a `generate_series` over infinite timestamps.

use crate::support::rows;

#[test]
fn an_infinite_timestamp_series_keeps_the_default_estimate() {
    let (_db, mut s) = crate::support::open_main();
    let sql = "EXPLAIN SELECT * FROM generate_series(TIMESTAMPTZ '-infinity', TIMESTAMPTZ 'infinity', INTERVAL '1 day')";
    let plan = format!("{:?}", rows(&mut s, sql));
    assert!(plan.contains("rows=1000 "), "{plan}");
}
