//! What a query does not read is not computed, and the rest stays right: rows of PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn open() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE es(i int PRIMARY KEY, j int, t text);
         INSERT INTO es SELECT g, g % 10, 'x' || g FROM generate_series(1, 50) g",
    )
    .expect("setup");
    (db, s)
}

#[test]
fn unread_outputs_of_a_sub_query_are_not_computed() {
    let (_db, mut s) = open();
    let ints = |ns: &[i32]| ns.iter().map(|n| vec![Datum::Int4(*n)]).collect::<Vec<_>>();
    let query = "SELECT i FROM (SELECT i, 1 / (i - i) AS b FROM es OFFSET 0) q ORDER BY i LIMIT 2";
    assert_eq!(rows(&mut s, query), ints(&[1, 2]));
    let grouped = "SELECT q.j FROM (SELECT j, sum(i) AS s, max(1 / (j - j)) AS m FROM es GROUP BY j) q ORDER BY 1 LIMIT 2";
    assert_eq!(rows(&mut s, grouped), ints(&[0, 1]));
    // What the sub-query sorts by, or what makes rows, is.
    let sorted = "SELECT i FROM (SELECT i, 1 / (i - i) AS b FROM es ORDER BY b) q LIMIT 1";
    assert!(s.simple_query(sorted).is_err());
    let made = "SELECT q.i FROM (SELECT i, row_number() OVER (ORDER BY t) AS r, generate_series(1, 2) AS g FROM es WHERE i < 3) q ORDER BY 1";
    assert_eq!(rows(&mut s, made), ints(&[1, 1, 2, 2]));
    // Each (j, z) pair is distinct, so dropping either key of the DISTINCT changes the count.
    let distinct = "SELECT count(*) FROM (SELECT DISTINCT j, i / 10 AS z FROM es) q";
    assert_eq!(rows(&mut s, distinct), [[Datum::Int8(50)]]);
}

#[test]
fn windows_can_sort_by_the_grouping_of_a_row() {
    let (_db, mut s) = open();
    let query = "SELECT j, rank() OVER (ORDER BY grouping(j), j) FROM es WHERE j < 2 GROUP BY ROLLUP (j) ORDER BY 2";
    assert_eq!(
        rows(&mut s, query),
        [[Datum::Int4(0), Datum::Int8(1)], [Datum::Int4(1), Datum::Int8(2)], [Datum::Null, Datum::Int8(3)]]
    );
}
