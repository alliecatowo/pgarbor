//! EXPLAIN VERBOSE of `SET (a, b) = (SELECT ..)`: PostgreSQL 18.7's target list has the new values, then one hidden
//! entry for the sub-select (`rescan`, or a null left by an init plan), then the row identity.

use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn outputs(s: &mut Session, sql: &str) -> Vec<String> {
    let lines = rows(s, &format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"));
    let text = lines.into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.trim().to_string(),
        other => panic!("plan line is not text: {other:?}"),
    });
    text.filter(|line| line.starts_with("Output: (")).collect()
}

#[test]
fn the_sub_select_of_a_multi_column_set_has_its_own_entry() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b int, c int)");
    execute(&mut s, "CREATE TABLE s(a int, b int)");
    assert_eq!(
        outputs(&mut s, "UPDATE t SET (c, a) = (SELECT a, b FROM s WHERE s.a = t.c), b = 3"),
        ["Output: (SubPlan 1).col2, 3, (SubPlan 1).col1, (rescan SubPlan 1), t.ctid"]
    );
    assert_eq!(
        outputs(&mut s, "UPDATE t SET (a, b) = (SELECT a, b FROM s), c = 1"),
        ["Output: (InitPlan 1).col1, (InitPlan 1).col2, 1, NULL::record, t.ctid"]
    );
    // A row comparison inside a value is no multi-column SET.
    assert_eq!(
        outputs(&mut s, "UPDATE t SET a = ((a, b) = (SELECT a, b FROM s WHERE s.a = t.a))::int, b = 1")
            .iter()
            .filter(|line| line.contains("rescan") || line.contains("NULL::record"))
            .count(),
        0
    );
}
