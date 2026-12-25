//! A subquery that drops an unused column keeps the volatile columns it still evaluates in their
//! list order, so `nextval` runs in the order the query lists them (PostgreSQL 18.6).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn pruning_a_subquery_keeps_volatile_targets_in_list_order() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE seq");
    // PostgreSQL evaluates a first (1), then b (2), so the outer query reads 2 and last_value is 2.
    let got = rows(&mut s, "SELECT s.b FROM (SELECT nextval('seq') AS a, nextval('seq') AS b FROM generate_series(1, 1)) s");
    assert_eq!(got, vec![vec![Datum::Int8(2)]]);
    assert_eq!(rows(&mut s, "SELECT last_value FROM seq"), vec![vec![Datum::Int8(2)]]);
}
