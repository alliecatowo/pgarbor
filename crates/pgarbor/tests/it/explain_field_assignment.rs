//! EXPLAIN VERBOSE of an UPDATE of fields and elements: the new values as PostgreSQL's FieldStore and
//! SubscriptingRef print.

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn field_and_element_assignments_in_the_target_list() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TYPE c AS (r float8, i float8)");
    execute(&mut s, "CREATE TABLE one (d1 c)");
    execute(&mut s, "CREATE TABLE many (d1 c[])");
    let lines = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE one SET d1.r = (d1).r - 1, d1.i = (d1).i + 1");
    assert_eq!(lines[2][0], Datum::text("        Output: ROW(((d1).r - '1'::double precision), ((d1).i + '1'::double precision)), ctid".to_string()));
    let lines = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE many SET d1[1].r = d1[1].r - 1, d1[1].i = d1[1].i + 1");
    let output = "        Output: (d1[1].r := (d1[1].r - '1'::double precision))[1].i := (d1[1].i + '1'::double precision), ctid";
    assert_eq!(lines[2][0], Datum::text(output.to_string()));
}
