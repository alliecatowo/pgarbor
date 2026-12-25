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

#[test]
fn the_target_list_over_a_parent_that_is_its_own_child() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE foo (f1 int, f2 int)");
    execute(&mut s, "CREATE TABLE foochild (fc int) INHERITS (foo)");
    execute(&mut s, "DROP TABLE foochild");
    let plan = |s: &mut pgarbor::Session, sql: &str| -> Vec<String> {
        rows(s, sql).iter().map(|l| format!("{:?}", l[0])).collect()
    };
    let expected = |lines: &[&str]| -> Vec<String> {
        lines.iter().map(|l| format!("{:?}", Datum::text(l.to_string()))).collect()
    };
    assert_eq!(
        plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE foo SET f2 = 100 WHERE f1 = 5"),
        expected(&[
            "Update on public.foo",
            "  Update on public.foo foo_1",
            "  ->  Result",
            "        Output: 100, foo_1.tableoid, foo_1.ctid",
            "        ->  Seq Scan on public.foo foo_1",
            "              Output: foo_1.tableoid, foo_1.ctid",
            "              Filter: (foo_1.f1 = 5)",
        ])
    );
}
