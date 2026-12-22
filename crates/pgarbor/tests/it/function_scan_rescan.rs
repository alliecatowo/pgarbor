//! A rescanned function scan keeps the rows of its functions and filters them again on every pass;
//! expected values observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_volatile_filter_runs_on_every_pass_over_the_function_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE s; CREATE SEQUENCE f; SET enable_material = off");
    let row = |a: i32, g: Option<i64>| vec![Datum::Int4(a), g.map_or(Datum::Null, Datum::Int8)];
    // The functions are volatile too: they run once, the filter on each of the three passes.
    let got = rows(
        &mut s,
        "SELECT * FROM (VALUES (1), (2), (3)) v(a) LEFT JOIN (SELECT g FROM generate_series(nextval('f'), \
         nextval('f')) g WHERE (nextval('s') + g) % 3 = 0 OFFSET 0) x ON true ORDER BY 1, 2",
    );
    assert_eq!(got, vec![row(1, None), row(2, Some(2)), row(3, Some(1))]);
    assert_eq!(rows(&mut s, "SELECT currval('s'), currval('f')"), vec![vec![Datum::Int8(6), Datum::Int8(2)]]);
    execute(&mut s, "SELECT setval('s', 1, false)");
    let got = rows(
        &mut s,
        "SELECT * FROM (VALUES (1), (2), (3)) v(a) LEFT JOIN (SELECT g FROM generate_series(1::bigint, 2) g \
         WHERE (nextval('s') + g) % 3 = 0 OFFSET 0) x ON true ORDER BY 1, 2",
    );
    assert_eq!(got, vec![row(1, None), row(2, Some(2)), row(3, Some(1))]);
    assert_eq!(rows(&mut s, "SELECT currval('s')"), vec![vec![Datum::Int8(6)]]);
}
