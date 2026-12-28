//! `DISTINCT` keys each target entry that is volatile on its own value, even when its syntax repeats another entry.
//! The expected values were taken from PostgreSQL 18.6.
use crate::support::{execute, rows};
use pgarbor_types::Datum;

#[test]
fn repeated_volatile_entries_are_each_a_distinct_key() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE SEQUENCE s");
    let found = rows(
        &mut s,
        "SELECT count(*) FROM (SELECT DISTINCT nextval('s') % 8 < 4, nextval('s') % 8 < 4 FROM generate_series(1,4)) u",
    );
    assert_eq!(found, vec![vec![Datum::Int8(4)]]);
}
