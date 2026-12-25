//! Which tables `constraint_exclusion` leaves out. The rows and plans are PostgreSQL 18.7's.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn lines(s: &mut pgarbor::Session, sql: &str) -> Vec<Datum> {
    rows(s, sql).into_iter().flatten().collect()
}

/// A row whose value is NULL passes a CHECK, so the CHECK does not prove that there is none.
#[test]
fn a_check_does_not_exclude_the_rows_that_are_null() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int, b int);
        CREATE TABLE ch (CHECK (a > 0)) INHERITS (p);
        INSERT INTO ch VALUES (NULL, 1), (3, 2)");
    assert_eq!(rows(&mut s, "SELECT * FROM p WHERE a IS NULL"), [vec![Datum::Null, Datum::Int4(1)]]);
}

#[test]
fn on_looks_at_a_table_the_query_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l (a int, b int) PARTITION BY LIST (a);
        CREATE TABLE l1 PARTITION OF l FOR VALUES IN (1);
        CREATE TABLE n (b int CHECK (b IS NULL OR b = 5));
        SET constraint_exclusion = on");
    let never = ["Result", "  One-Time Filter: false"].map(Datum::text);
    assert_eq!(lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM l1 WHERE a = 2"), never);
    assert_eq!(lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM n WHERE b = 6"), never);
}

/// Two constants of one equivalence class that differ leave no row, whatever the setting.
#[test]
fn contradicting_constants_make_a_result_without_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int); INSERT INTO t VALUES (1, 1), (2, 2)");
    let never = ["Result", "  One-Time Filter: false"].map(Datum::text);
    assert_eq!(lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE a = 1 AND a = 2"), never);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t WHERE a = 1 AND a = 2"), [vec![Datum::Int8(0)]]);
}

/// Above a join the other conditions stay beside the contradiction, so the partitions of the side that has it are
/// pruned and the join is one empty result, not an `Append` of empty ones.
#[test]
fn a_contradiction_above_a_partitionwise_join_leaves_one_result() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l (a int, b int) PARTITION BY RANGE (a);
        CREATE TABLE l1 PARTITION OF l FOR VALUES FROM (0) TO (10);
        CREATE TABLE l2 PARTITION OF l FOR VALUES FROM (10) TO (20);
        CREATE TABLE r (a int, b int) PARTITION BY RANGE (b);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10);
        CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (20);
        SET enable_partitionwise_join = on");
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT * FROM l WHERE a = 1 AND a = 2) t1 LEFT JOIN r t2 ON t1.a = t2.b";
    assert_eq!(lines(&mut s, sql), ["Result", "  One-Time Filter: false"].map(Datum::text));
}

/// The value of an uncorrelated sub-query is a parameter, so its equality is evaluated after the other conditions.
#[test]
fn an_equality_with_an_initplan_value_is_evaluated_last() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE a = (SELECT 1) AND b > 0");
    assert_eq!(plan[..2], ["Seq Scan on t", "  Filter: ((b > 0) AND (a = (InitPlan 1).col1))"].map(Datum::text));
}
