//! A hashed sub-plan belongs to the node whose condition reads it, also below a `Limit` (PostgreSQL 18.7).

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_hashed_sub_plan_stays_with_its_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE s1(a int)");
    execute(&mut s, "CREATE TABLE s2(x int)");
    let lines = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT (SELECT a FROM s1 WHERE a IN (SELECT x FROM s2) OR a = 1 LIMIT 1) FROM s2");
    let text: Vec<String> = lines.into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.to_string(),
        other => panic!("plan line is not text: {other:?}"),
    }).collect();
    assert_eq!(
        text,
        [
            "Seq Scan on s2",
            "  InitPlan 2",
            "    ->  Limit",
            "          ->  Seq Scan on s1",
            "                Filter: ((ANY (a = (hashed SubPlan 1).col1)) OR (a = 1))",
            "                SubPlan 1",
            "                  ->  Seq Scan on s2 s2_1",
        ]
    );
}

#[test]
fn a_generic_plan_lists_the_partition_left_after_pruning() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)");
    execute(&mut s, "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)");
    execute(&mut s, "SET plan_cache_mode = force_generic_plan");
    execute(&mut s, "PREPARE d(int) AS DELETE FROM p WHERE a = $1");
    let lines = rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE d(2)");
    assert_eq!(lines[1], [Datum::Text("  Delete on p2 p_1".into())]);
}
