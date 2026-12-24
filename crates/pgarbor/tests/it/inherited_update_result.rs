//! PostgreSQL 18.7 shows a `Result` above the `Append` of an inheritance tree when an UPDATE computes a new value,
//! and none for a partitioned table.

use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn shape(s: &mut Session, sql: &str) -> Vec<String> {
    let lines = rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"));
    let text = lines.into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.to_string(),
        other => panic!("plan line is not text: {other:?}"),
    });
    text.filter(|line| line.contains("->")).collect()
}

#[test]
fn computed_values_of_an_inherited_update_have_a_result() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t1(a int, b text)");
    execute(&mut s, "CREATE TABLE t2(c int) INHERITS (t1)");
    execute(&mut s, "CREATE TABLE p(a int, b text) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)");
    let computed = shape(&mut s, "UPDATE t1 SET b = b || b");
    assert_eq!(computed, ["  ->  Result", "        ->  Append", "              ->  Seq Scan on t1 t1_1", "              ->  Seq Scan on t2 t1_2"]);
    assert_eq!(shape(&mut s, "UPDATE t1 SET b = b")[0], "  ->  Append");
    assert_eq!(shape(&mut s, "UPDATE p SET b = b || b")[0], "  ->  Append");
}
