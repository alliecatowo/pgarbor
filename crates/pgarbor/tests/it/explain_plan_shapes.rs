//! EXPLAIN output recorded from PostgreSQL 18.6 for plan shapes no case covers.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

/// Every line of `lines` stands in the plan of `sql`, in this order.
fn assert_lines(session: &mut Session, sql: &str, lines: &[&str]) {
    let plan: Vec<String> = rows(session, sql).iter().map(|row| format!("{row:?}")).collect();
    let mut rest = plan.iter();
    for line in lines {
        assert!(rest.any(|shown| shown.contains(line)), "no {line:?} (in order) in {plan:#?}");
    }
}

#[test]
fn verbose_lists_the_keys_of_every_window() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE wt (a int, b text, c int, d int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT sum(a) OVER w FROM wt WINDOW w AS (PARTITION BY b) ORDER BY c",
        &["Sort", "  Output: (sum(a) OVER w), c, b", "  ->  WindowAgg", "        Output: sum(a) OVER w, c, b"],
    );
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT d, sum(a) OVER w FROM wt WINDOW w AS (PARTITION BY b)",
        &["WindowAgg", "  Output: d, sum(a) OVER w, b"],
    );
}

#[test]
fn a_sub_select_shows_the_aggregate_it_is_given() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t (id int)").unwrap();
    assert_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT (SELECT count(t.id)) FROM t",
        &["Aggregate", "  Output: (SubPlan 1)", "  SubPlan 1", "          Output: count(t.id)"],
    );
}
