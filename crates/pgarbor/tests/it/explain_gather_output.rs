//! `EXPLAIN VERBOSE` of a `Gather` over a computed value. Expected plans are from PostgreSQL 18.7.
use crate::support;
use pgarbor_types::Datum;
use support::{execute, rows};

#[test]
fn a_computed_value_passed_up_is_parenthesized() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE FUNCTION e() RETURNS text LANGUAGE plpgsql PARALLEL SAFE AS 'begin return 1; end'");
    execute(&mut s, "SET debug_parallel_query TO on");
    let outputs: Vec<String> = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT e(), 2, e() || 'x'")
        .iter()
        .filter_map(|r| match &r[0] {
            Datum::Text(t) => t.trim().strip_prefix("Output: ").map(str::to_string),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(outputs, ["(e()), 2, ((e() || 'x'::text))", "e(), 2, (e() || 'x'::text)"]);
}
