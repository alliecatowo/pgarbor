//! Which order an aggregate without ORDER BY sees its rows in when another one has an ORDER BY and a FILTER.
//! The expected values are PostgreSQL 18.6's.

use crate::support;

use pgarbor_types::Datum;
use support::rows;

#[test]
fn filtered_aggregate_over_a_sub_select_row_does_not_presort() {
    let (_db, mut s) = crate::support::open_main();
    // The whole row of the merged sub-SELECT is a `ROW(...)`, which a FILTER keeps from being computed early.
    let got = rows(
        &mut s,
        "SELECT array_agg(bar)::text, (array_agg(foo ORDER BY bar) FILTER (WHERE bar > 2))::text \
         FROM (VALUES (3), (1), (2)) foo(bar)",
    );
    assert_eq!(got[0][0], Datum::Text("{3,1,2}".into()));
    // A plain column is computed for all rows, so the input is sorted for the second aggregate.
    let got = rows(
        &mut s,
        "SELECT array_agg(bar)::text, (array_agg(bar ORDER BY bar) FILTER (WHERE bar > 2))::text \
         FROM (VALUES (3), (1), (2)) foo(bar)",
    );
    assert_eq!(got[0][0], Datum::Text("{1,2,3}".into()));
}
