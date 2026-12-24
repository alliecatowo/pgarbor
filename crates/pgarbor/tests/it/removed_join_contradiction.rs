//! Contradicting constants leave nothing to scan, also when the other table of a join is removed. The plan is
//! PostgreSQL 18.7's.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_contradiction_stays_alone_over_the_table_that_is_left() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE parent (k int PRIMARY KEY); CREATE TABLE child (k int PRIMARY KEY)");
    let sql = "EXPLAIN (COSTS OFF) SELECT p.* FROM parent p LEFT JOIN child c ON c.k = p.k WHERE p.k = 1 AND p.k = 2";
    let plan: Vec<Datum> = rows(&mut s, sql).into_iter().flatten().collect();
    assert_eq!(plan, ["Result", "  One-Time Filter: false"].map(Datum::text));
}

/// A partitioned table shows the contradiction once, with or without a removed join.
#[test]
fn a_contradiction_over_a_partitioned_table_is_shown_once() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE parent (k int PRIMARY KEY) PARTITION BY RANGE (k);
        CREATE TABLE parent_1 PARTITION OF parent FOR VALUES FROM (0) TO (10); CREATE TABLE child (k int PRIMARY KEY)");
    for from in ["parent p", "parent p LEFT JOIN child c ON c.k = p.k"] {
        let sql = format!("EXPLAIN (COSTS OFF) SELECT p.* FROM {from} WHERE p.k = 1 AND p.k = 2");
        let plan: Vec<Datum> = rows(&mut s, &sql).into_iter().flatten().collect();
        assert_eq!(plan, ["Result", "  One-Time Filter: false"].map(Datum::text), "{from}");
    }
}

#[test]
fn a_join_that_a_nested_sub_select_reads_stays() {
    let db = pgarbor::Database::in_memory().expect("database");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TABLE a (x int)",
        "CREATE TABLE c (x int PRIMARY KEY, y int)",
        "CREATE TABLE d (x int, y int)",
        "CREATE UNIQUE INDEX ON a (x)",
        "INSERT INTO a VALUES (1), (2), (3)",
        "INSERT INTO c VALUES (1, 1), (2, 2), (3, 3)",
        "INSERT INTO d VALUES (1, 1), (2, 2), (3, 9)",
    ] {
        crate::support::execute(&mut s, sql);
    }
    let nested = "EXISTS (SELECT 1 FROM c i WHERE i.y = r0.x AND i.x IN (SELECT q.x FROM d q WHERE q.y = r2.x))";
    for (condition, expected) in [(nested.to_owned(), 2), (format!("NOT {nested}"), 1)] {
        let sql = format!("SELECT count(*) FROM a r0 LEFT JOIN a r2 ON r0.x = r2.x WHERE {condition}");
        let got = crate::support::rows(&mut s, &sql);
        assert_eq!(got, [vec![pgarbor_types::Datum::Int8(expected)]], "{condition}");
    }
}
