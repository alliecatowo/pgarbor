//! Plans over partitions, inheritance trees and `UNION ALL`. All plans and rows were recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn lines(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}")).iter().map(|row| format!("{row:?}\n")).collect()
}

fn tables(s: &mut Session) {
    for sql in [
        "CREATE TABLE r (a int, b int) PARTITION BY RANGE (a)",
        "CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10)",
        "CREATE INDEX ON r (a)",
        "INSERT INTO r SELECT g, 20 - g FROM generate_series(0, 19) g",
    ] {
        s.simple_query(sql).unwrap();
    }
}

#[test]
fn ordered_partitions_are_appended() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    s.simple_query("SET enable_seqscan = off").unwrap();
    let plan = lines(&mut s, "SELECT * FROM r ORDER BY a DESC");
    assert!(!plan.contains("Merge Append") && !plan.contains("Sort"), "{plan}");
    assert!(plan.find("r2_a_idx").unwrap() < plan.find("r1_a_idx").unwrap(), "{plan}");
    let found = rows(&mut s, "SELECT a FROM r ORDER BY a DESC LIMIT 2");
    assert!(format!("{found:?}").find("19").unwrap() < format!("{found:?}").find("18").unwrap(), "{found:?}");
    let plan = lines(&mut s, "SELECT min(a), max(a) FROM r");
    assert!(plan.contains("InitPlan 2") && !plan.contains("Aggregate"), "{plan}");
}

#[test]
fn a_sub_select_that_runs_once_restricts_the_inputs_of_union_all() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    let sql = "SELECT * FROM (SELECT * FROM r1 UNION ALL SELECT * FROM r2) u WHERE b = (SELECT 1)";
    let plan = lines(&mut s, sql);
    assert_eq!(plan.matches("Filter: (b = (InitPlan 1).col1)").count(), 2, "{plan}");
    let found = rows(&mut s, sql);
    assert!(format!("{found:?}").contains("19"), "{found:?}");
    assert_eq!(found.len(), 1);
}
