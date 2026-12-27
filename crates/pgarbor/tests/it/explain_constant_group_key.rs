//! A grouping key that equals a constant is in no group clause, and a condition without columns goes into the
//! sub-select's `HAVING` (PostgreSQL 18.7, `make_pathkeys_for_sortclauses_extended`, `subquery_push_qual`).

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn the_constant_key_leaves_and_the_volatile_condition_goes_down() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t (owner text, s int)");
    execute(&mut s, "CREATE FUNCTION f(text) RETURNS bool LANGUAGE plpgsql AS 'begin return true; end'");
    let plan = rows(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT owner FROM (SELECT owner, max(s) FROM t WHERE owner = 'a' GROUP BY owner) v WHERE f('c')",
    );
    let shown: Vec<Datum> = plan.iter().map(|l| l[0].clone()).collect();
    let expected = [
        "Subquery Scan on v",
        "  ->  Group",
        "        Filter: f('c'::text)",
        "        ->  Seq Scan on t",
        "              Filter: (owner = 'a'::text)",
    ];
    assert_eq!(shown, expected.map(|l| Datum::text(l.to_string())));
    // No key is left, but there is still no group without a row.
    let grouped = "SELECT owner, count(*) FROM t WHERE owner = 'a' GROUP BY owner";
    assert!(rows(&mut s, grouped).is_empty());
    execute(&mut s, "INSERT INTO t VALUES ('a', 1), ('a', 2), ('b', 3)");
    assert_eq!(rows(&mut s, grouped), vec![vec![Datum::text("a".to_string()), Datum::Int8(2)]]);
}
