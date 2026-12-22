//! A user-defined aggregate over a moving window frame uses its moving-aggregate functions.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn moving_window_uses_inverse_transition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    // The inverse is deliberately not exact, so recomputing each frame would give other numbers.
    execute(&mut s, "CREATE FUNCTION keep(int4, int4) RETURNS int4 LANGUAGE sql STRICT AS 'SELECT $1'");
    execute(
        &mut s,
        "CREATE AGGREGATE msum (int4) (sfunc = int4pl, stype = int4, initcond = '0', \
         msfunc = int4pl, minvfunc = keep, mstype = int4, minitcond = '0')",
    );
    let out = rows(
        &mut s,
        "SELECT msum(x) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) \
         FROM (VALUES (1),(2),(3)) v(x)",
    );
    let got: Vec<&Datum> = out.iter().map(|r| &r[0]).collect();
    assert_eq!(got, [&Datum::Int4(1), &Datum::Int4(3), &Datum::Int4(6)]);
}
