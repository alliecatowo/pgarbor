//! Contradicting constants leave nothing to scan, also when the other table of a join is removed. The plan is
//! PostgreSQL 18.7's.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_contradiction_stays_alone_over_the_table_that_is_left() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE parent (k int PRIMARY KEY); CREATE TABLE child (k int PRIMARY KEY)");
    let sql = "EXPLAIN (COSTS OFF) SELECT p.* FROM parent p LEFT JOIN child c ON c.k = p.k WHERE p.k = 1 AND p.k = 2";
    let plan: Vec<Datum> = rows(&mut s, sql).into_iter().flatten().collect();
    assert_eq!(plan, ["Result", "  One-Time Filter: false"].map(Datum::text));
}
