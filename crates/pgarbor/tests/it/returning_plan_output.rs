//! EXPLAIN VERBOSE of a data-modifying statement with RETURNING: the ModifyTable node shows the
//! RETURNING list as its Output, as PostgreSQL 18.6 does. Without RETURNING it has no Output.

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
fn modify_table_outputs_its_returning_list() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t(pk int PRIMARY KEY, c int, d text)");
    let delete = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM t WHERE pk BETWEEN 10 AND 20 RETURNING *");
    assert_eq!(delete[..2], ["Delete on public.t", "  Output: pk, c, d"]);
    let update = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE t SET c = 1 RETURNING c");
    assert_eq!(update[..2], ["Update on public.t", "  Output: c"]);
    let no_returning = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM t WHERE pk = 1");
    assert!(no_returning.iter().all(|line| !line.contains("Output:") || !line.starts_with("  Output")));
}
