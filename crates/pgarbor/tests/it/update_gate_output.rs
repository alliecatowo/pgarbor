//! EXPLAIN VERBOSE of an UPDATE under a gating Result (`One-Time Filter`): the scan below it returns only the columns the
//! new values read and the row identity, as PostgreSQL 18.7 shows them.

use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql).into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.to_string(),
        other => panic!("plan line is not text: {other:?}"),
    }).collect()
}

#[test]
fn update_under_gate_outputs_only_what_it_reads() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE ut (a int, b int, c int)");
    let gated = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE ut SET b = 5 WHERE CURRENT_USER = SESSION_USER");
    assert_eq!(
        gated,
        [
            "Update on public.ut",
            "  ->  Result",
            "        Output: 5, ctid",
            "        One-Time Filter: (CURRENT_USER = SESSION_USER)",
            "        ->  Seq Scan on public.ut",
            "              Output: ctid",
        ]
    );
    let gated_value = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE ut t SET a = t.b + 1 WHERE CURRENT_USER = SESSION_USER");
    assert_eq!(
        gated_value,
        [
            "Update on public.ut t",
            "  ->  Result",
            "        Output: (b + 1), ctid",
            "        One-Time Filter: (CURRENT_USER = SESSION_USER)",
            "        ->  Seq Scan on public.ut t",
            "              Output: b, ctid",
        ]
    );
}

#[test]
fn delete_and_returning_update_under_gate_read_only_what_the_target_list_reads() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE ut (a int, b int, c int)");
    let deleted = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM ut WHERE CURRENT_USER = SESSION_USER");
    assert_eq!(
        deleted,
        [
            "Delete on public.ut",
            "  ->  Result",
            "        Output: ctid",
            "        One-Time Filter: (CURRENT_USER = SESSION_USER)",
            "        ->  Seq Scan on public.ut",
            "              Output: ctid",
        ]
    );
    let returned = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE ut t SET a = t.b + 1 WHERE CURRENT_USER = SESSION_USER RETURNING *");
    assert_eq!(
        returned,
        [
            "Update on public.ut t",
            "  Output: a, b, c",
            "  ->  Result",
            "        Output: (b + 1), ctid",
            "        One-Time Filter: (CURRENT_USER = SESSION_USER)",
            "        ->  Seq Scan on public.ut t",
            "              Output: b, ctid",
        ]
    );
}

#[test]
fn update_subplan_is_shown_under_its_input() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE ut (a int, b int, c int)");
    let sub = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE ut t SET a = (SELECT b FROM ut s WHERE s.a = t.a) WHERE t.b > 0");
    assert_eq!(
        sub,
        [
            "Update on public.ut t",
            "  ->  Seq Scan on public.ut t",
            "        Output: (SubPlan 1), t.ctid",
            "        Filter: (t.b > 0)",
            "        SubPlan 1",
            "          ->  Seq Scan on public.ut s",
            "                Output: s.b",
            "                Filter: (s.a = t.a)",
        ]
    );
}
