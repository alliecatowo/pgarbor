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

#[test]
fn peers_of_one_window_frame_share_the_final_result() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE calls");
    execute(&mut s, "CREATE FUNCTION numbered(int4) RETURNS int8 LANGUAGE sql AS $$SELECT nextval('calls')$$");
    execute(&mut s, "CREATE AGGREGATE tally (int4) (sfunc = int4pl, stype = int4, initcond = '0', finalfunc = numbered)");
    let mut column = |over: &str| -> Vec<Datum> {
        execute(&mut s, "ALTER SEQUENCE calls RESTART");
        let sql = format!("SELECT tally(x) OVER ({over}) FROM (VALUES (1),(1),(2),(2)) v(x)");
        rows(&mut s, &sql).iter().map(|r| r[0].clone()).collect()
    };
    let ints = |values: [i64; 4]| values.map(Datum::Int8).to_vec();
    assert_eq!(column("ORDER BY x"), ints([1, 1, 2, 2]));
    assert_eq!(column(""), ints([1, 1, 1, 1]));
    assert_eq!(column("ORDER BY x GROUPS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"), ints([1, 1, 2, 2]));
    // Other frame ends and exclusions finalize every row, even when the frame stays the same.
    assert_eq!(column("ROWS BETWEEN UNBOUNDED PRECEDING AND 3 FOLLOWING"), ints([1, 2, 3, 4]));
    assert_eq!(column("ORDER BY x RANGE UNBOUNDED PRECEDING EXCLUDE NO OTHERS"), ints([1, 1, 2, 2]));
    assert_eq!(column("ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES"), ints([1, 2, 3, 4]));
}

#[test]
fn a_moved_frame_head_restarts_an_aggregate_without_an_inverse() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE calls");
    execute(&mut s, "CREATE FUNCTION step(int4, int4) RETURNS int4 LANGUAGE sql AS $$SELECT nextval('calls')::int4$$");
    execute(&mut s, "CREATE AGGREGATE numbered (int4) (sfunc = step, stype = int4, initcond = '0')");
    // The row leaving the frame at the third row never reached the state.
    let out = rows(
        &mut s,
        "SELECT numbered(x) FILTER (WHERE x > 1) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) \
         FROM (VALUES (1),(2),(3)) v(x)",
    );
    let got: Vec<&Datum> = out.iter().map(|r| &r[0]).collect();
    assert_eq!(got, [&Datum::Int4(0), &Datum::Int4(1), &Datum::Int4(3)]);
}
