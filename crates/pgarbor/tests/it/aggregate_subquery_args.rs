//! Sub-queries inside the arguments and clauses of aggregate and window function calls. Expected
//! values were taken from PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn aggregate_and_window_calls_take_sub_queries() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let got = rows(
        &mut s,
        "select max((select 1)), max(x + (select 1)), count((select x % 2)) \
         from generate_series(1,3) x",
    );
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(4), Datum::Int8(3)]]);
    let got = rows(
        &mut s,
        "select lag(g, (select 1), (select 0)) over (partition by (select 1) order by g \
         rows between (select 1) preceding and current row) from generate_series(1,3) g",
    );
    assert_eq!(got, vec![vec![Datum::Int4(0)], vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    // A NaN constant still finds its own window call.
    let got = rows(&mut s, "select lag('(NaN,1)'::point) over ()");
    assert_eq!(got, vec![vec![Datum::Null]]);
}
