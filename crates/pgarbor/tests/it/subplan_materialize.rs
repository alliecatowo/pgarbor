//! An `ANY`/`ALL` sub-plan that is neither hashed nor correlated keeps its rows (PostgreSQL 18.6).

use pgarbor_types::Datum;

#[test]
fn an_unhashed_uncorrelated_subplan_is_materialized() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    let plan = crate::support::rows(&mut s, "EXPLAIN (COSTS OFF) SELECT 1 = ALL (SELECT (SELECT 1))");
    let lines: Vec<&str> = plan.iter().filter_map(|r| match &r[0] { Datum::Text(t) => Some(t.as_str()), _ => None }).collect();
    assert_eq!(lines, ["Result", "  SubPlan 2", "    ->  Materialize", "          InitPlan 1", "            ->  Result", "          ->  Result"]);
}
