//! Groups of a partitionwise aggregate split in two steps come out in the order of the Merge Append below, and a hashed
//! DISTINCT reads all its input first. Results are
//! those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn final_aggregate_over_merge_append_keeps_the_order() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE p (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20);
         INSERT INTO p VALUES (1, 5), (2, 3), (11, 1), (12, 4);
         SET enable_partitionwise_join = on; SET enable_partitionwise_aggregate = on; SET enable_hashagg = off",
    );
    let pairs = |v: &[(i32, i32)]| v.iter().map(|(a, b)| vec![Datum::Int4(*a), Datum::Int4(*b)]).collect::<Vec<_>>();
    for (query, expected) in [
        ("SELECT b, max(a) FROM p GROUP BY b ORDER BY b", pairs(&[(1, 11), (3, 2), (4, 12), (5, 1)])),
        ("SELECT x.b, max(x.a) FROM p x LEFT JOIN p y ON x.a = y.a GROUP BY x.b ORDER BY x.b DESC LIMIT 2", pairs(&[(5, 1), (4, 12)])),
    ] {
        let plan = format!("{:?}", rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")));
        assert!(plan.contains("Merge Append"), "{query}: {plan}");
        assert_eq!(rows(&mut s, query), expected, "{query}");
    }
}

#[test]
fn hashed_distinct_reads_all_its_input_before_limit() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int); INSERT INTO t SELECT g FROM generate_series(1, 20) g; ANALYZE t");
    let error = s.simple_query("SELECT DISTINCT a FROM t WHERE 100 / (a - 12) > -1000 LIMIT 3").expect_err("division by zero");
    assert_eq!(error.sqlstate.code(), "22012");
}
