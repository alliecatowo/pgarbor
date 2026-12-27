//! A plan that reads no relation names all of them (PostgreSQL 18.7 `tsrf.out`).

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_plan_that_is_one_dummy_result_qualifies_its_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE few (id int, dataa text, datab text)");
    let plan = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM few f1, (SELECT unnest(ARRAY[1,2]) FROM few f2 WHERE false OFFSET 0) ss");
    assert_eq!(plan[1][0], Datum::text("  Output: f1.id, f1.dataa, f1.datab, ss.unnest".to_string()));
}
