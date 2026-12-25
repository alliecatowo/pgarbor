//! A boolean key column that a condition fixes keeps its place in the order an index or the partitions give.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The plans are PostgreSQL 18.6's.
#[test]
fn a_fixed_boolean_key_needs_no_sort() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (b bool, a int) PARTITION BY RANGE (b, a);
        CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (false, 0) TO (false, 1000);
        CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (true, 0) TO (true, 1000);
        CREATE TABLE p3 PARTITION OF p FOR VALUES FROM (true, 1000) TO (true, 2000);
        CREATE INDEX ON p (b, a);
        CREATE TABLE t (b bool, a int);
        CREATE INDEX ON t (b, a);
        INSERT INTO p VALUES (true, 1500), (true, 1), (false, 5);
        SET enable_seqscan = off;
        SET enable_bitmapscan = off");
    let plan = |s: &mut pgarbor::Session, sql: &str| -> Vec<Datum> { rows(s, sql).into_iter().flatten().collect() };
    let want = [
        "Append",
        "  ->  Index Only Scan using p2_b_a_idx on p2 p_1",
        "        Index Cond: (b = true)",
        "  ->  Index Only Scan using p3_b_a_idx on p3 p_2",
        "        Index Cond: (b = true)",
    ];
    assert_eq!(plan(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM p WHERE b ORDER BY b, a"), want.map(Datum::text));
    let single = ["Index Only Scan using t_b_a_idx on t", "  Index Cond: (b = true)"];
    assert_eq!(plan(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE b ORDER BY b, a"), single.map(Datum::text));
    let found = rows(&mut s, "SELECT a FROM p WHERE b ORDER BY b, a");
    assert_eq!(found, vec![vec![Datum::Int4(1)], vec![Datum::Int4(1500)]]);
}
