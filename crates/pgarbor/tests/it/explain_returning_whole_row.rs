//! EXPLAIN VERBOSE of RETURNING as PostgreSQL 18.7 prints it (`returning.out`): a whole row is one Var, and a table
//! that lost its last child is still expanded to itself until ANALYZE.

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn whole_rows_and_the_parent_that_is_its_own_child() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE foo (f1 int, f2 text)");
    execute(&mut s, "CREATE TABLE foochild (fc int) INHERITS (foo)");
    execute(&mut s, "DROP TABLE foochild");
    let lines = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM foo WHERE f1 = 5 RETURNING old, new.*");
    let shown: Vec<Datum> = lines.iter().take(3).map(|l| l[0].clone()).collect();
    let expected = ["Delete on public.foo", "  Output: old.*, new.f1, new.f2", "  Delete on public.foo foo_1"];
    assert_eq!(shown, expected.map(|l| Datum::text(l.to_string())));
}
