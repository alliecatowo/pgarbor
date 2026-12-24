//! Partition bounds made of constants and stable functions are evaluated when the partition is
//! created (PG `transformPartitionBoundValue` runs `evaluate_expr`).

use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn a_list_bound_of_constant_operators_is_evaluated() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE lp (a int) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE lp1 PARTITION OF lp FOR VALUES IN (2 + 1)");
    execute(&mut s, "INSERT INTO lp VALUES (3)");
    assert_eq!(rows(&mut s, "SELECT a FROM lp1").len(), 1);
}

#[test]
fn a_range_bound_of_current_timestamp_is_evaluated() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tp (t timestamptz) PARTITION BY RANGE (t)");
    execute(
        &mut s,
        "CREATE TABLE tp1 PARTITION OF tp FOR VALUES FROM (current_timestamp - interval '1 day') \
         TO (current_timestamp + interval '1 day')",
    );
    execute(&mut s, "INSERT INTO tp VALUES (now())");
    assert_eq!(rows(&mut s, "SELECT t FROM tp1").len(), 1);
}
