//! EXPLAIN VERBOSE of a DELETE: the scan below the ModifyTable returns only the row identity (`ctid`),
//! as PostgreSQL 18.6 shows it, even when the DELETE returns the whole row.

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
fn delete_scan_outputs_only_ctid() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t(pk int PRIMARY KEY, c int, d text)");
    let delete = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM t WHERE c = 1 RETURNING *");
    assert_eq!(
        delete,
        [
            "Delete on public.t",
            "  Output: pk, c, d",
            "  ->  Seq Scan on public.t",
            "        Output: ctid",
            "        Filter: (t.c = 1)",
        ]
    );
}
