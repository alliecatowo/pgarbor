//! `EXPLAIN (SETTINGS)` and the `Disabled` mark. Expected text is PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.to_string(),
            other => panic!("not a plan line: {other:?}"),
        })
        .collect()
}

#[test]
fn settings_list_changed_planner_parameters_in_the_order_they_were_set() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let explain = "EXPLAIN (SETTINGS, COSTS OFF) SELECT 1";
    assert_eq!(lines(&mut s, explain), ["Result"]);
    for sql in [
        "SET enable_sort = off",
        "SET work_mem = '8MB'",
        "SET search_path = public, pg_catalog",
        "SET application_name = 'x y'",
        "SET random_page_cost = 4",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        lines(&mut s, explain),
        ["Result", "Settings: enable_sort = 'off', work_mem = '8MB', search_path = 'public, pg_catalog'"]
    );
    execute(&mut s, "RESET enable_sort");
    execute(&mut s, "RESET search_path");
    execute(&mut s, "SET enable_sort = off");
    assert_eq!(lines(&mut s, explain), ["Result", "Settings: work_mem = '8MB', enable_sort = 'off'"]);
}

#[test]
fn nodes_used_against_a_switch_are_marked() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int4)");
    execute(&mut s, "SET enable_sort = off");
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t ORDER BY a"),
        ["Sort", "  Disabled: true", "  Sort Key: a", "  ->  Seq Scan on t"]
    );
}
