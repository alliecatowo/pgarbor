//! `array_in` with an element type OID that has no catalog row. Messages are PostgreSQL 18.6's (oracle).

use pgarbor_common::PgError;

fn error_of(sql: &str) -> PgError {
    let (_db, mut s) = crate::support::open_main();
    s.simple_query(sql).expect_err("refused")
}

#[test]
fn element_type_zero_is_a_cache_lookup_failure() {
    let e = error_of("SELECT array_in('{1}', 0, -1)");
    assert_eq!(e.message, "cache lookup failed for type 0");
    assert_eq!(e.sqlstate.to_string(), "XX000");
}

#[test]
fn unknown_element_type_is_a_cache_lookup_failure() {
    let e = error_of("SELECT array_in('{1}', 1000000000, -1)");
    assert_eq!(e.message, "cache lookup failed for type 1000000000");
    assert_eq!(e.sqlstate.to_string(), "XX000");
}
