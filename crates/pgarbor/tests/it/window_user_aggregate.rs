use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// A sliding frame removes rows with the inverse transition; NULL inputs are never added or removed.
#[test]
fn moving_user_aggregate_slides_over_nulls() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE AGGREGATE msum (int4) (stype = int4, sfunc = int4pl, mstype = int4, msfunc = int4pl, minvfunc = int4mi)",
    );
    let out = rows(
        &mut s,
        "SELECT msum(v) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) \
         FROM (VALUES (1, 1), (2, NULL), (3, NULL), (4, 8), (5, 16)) t(i, v) ORDER BY i",
    );
    let n = |v: i32| vec![Datum::Int4(v)];
    assert_eq!(out, vec![n(1), n(1), vec![Datum::Null], n(8), n(24)]);
}
