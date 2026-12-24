//! Volatile targets beside set-returning ones. Expectations taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn ints(s: &mut pgarbor::Session, sql: &str) -> Vec<Vec<i64>> {
    let int = |d: &Datum| match d {
        Datum::Int4(v) => i64::from(*v),
        Datum::Int8(v) => *v,
        other => panic!("expected an integer: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(int).collect()).collect()
}

#[test]
fn a_volatile_target_waits_for_a_sort_by_a_set() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE sq");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2), (3), (4)");
    let got = ints(&mut s, "SELECT generate_series(1,2) s, nextval('sq') FROM t ORDER BY s");
    assert_eq!(got, (1..=8).map(|x| vec![if x <= 4 { 1 } else { 2 }, x]).collect::<Vec<_>>());
    execute(&mut s, "SELECT setval('sq', 1)");
    let got = ints(&mut s, "SELECT generate_series(1,2) s, generate_series(1,3) u, nextval('sq'), a FROM t ORDER BY s, a, u LIMIT 5");
    assert_eq!(got, vec![vec![1, 1, 2, 1], vec![1, 1, 3, 2], vec![1, 1, 4, 3], vec![1, 1, 5, 4], vec![2, 2, 6, 1]]);
    let got = rows(&mut s, "SELECT generate_series(1,2) s, random() < 2 FROM t ORDER BY s, a");
    assert_eq!(got.len(), 8);
}
