use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// A lateral sub-query whose outer join reads the other side keeps the condition at that join: PostgreSQL 18.6 returns
/// every row of `b` for every row of `a`.
#[test]
fn lateral_reference_in_an_outer_join_condition_stays_with_the_join() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a (x int);
        CREATE TABLE c (y int, z int);
        INSERT INTO a VALUES (1), (2);
        INSERT INTO c VALUES (1, 7)");
    let found = rows(&mut s, "SELECT a.x, ss.x, ss.y FROM a, LATERAL (SELECT b.x, c.y FROM a b LEFT JOIN c ON b.x = c.y AND a.x = c.z) ss
        ORDER BY 1, 2");
    let row = |a: i32, b: i32| vec![Datum::Int4(a), Datum::Int4(b), Datum::Null];
    assert_eq!(found, vec![row(1, 1), row(1, 2), row(2, 1), row(2, 2)]);
}

/// A function in FROM that folds to a constant is that constant (PostgreSQL 18.6 prints the same plan).
#[test]
fn a_constant_function_in_from_becomes_its_value() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int); INSERT INTO t VALUES (1), (2)");
    let query = "SELECT t.a, x FROM t, abs(-2) x WHERE x = t.a";
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Int4(2), Datum::Int4(2)]]);
    let plan: Vec<Datum> = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}")).into_iter().flatten().collect();
    assert_eq!(plan, ["Seq Scan on t", "  Filter: (2 = a)"].map(Datum::text));
}

/// A table joined to itself inside `IN (SELECT ...)` is read once there too (PostgreSQL 18.6 removes `t2`).
#[test]
fn a_self_join_inside_a_semi_join_is_removed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sj (a int UNIQUE, b int, c int UNIQUE);
        INSERT INTO sj VALUES (1, NULL, 2), (NULL, 2, NULL), (2, 1, 1)");
    let query = "SELECT t1.a FROM sj t1 WHERE t1.b IN (SELECT t2.b FROM sj t2 JOIN sj t3 ON t2.c = t3.c)";
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Int4(2)]]);
    let plan = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    let scans = plan.iter().flatten().filter(|line| matches!(line, Datum::Text(t) if t.contains("Scan on sj"))).count();
    assert_eq!(scans, 2);
}

/// A left join to a `SELECT` of no table is dropped, but not where an outer join above can make its column NULL.
/// Plan and rows are PostgreSQL 18.6's.
#[test]
fn a_left_join_to_one_result_row_is_dropped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int); INSERT INTO t VALUES (0), (5)");
    let query = "SELECT t.a, s.x FROM t LEFT JOIN (SELECT 1 AS x) s ON true ORDER BY 1";
    let row = |a: i32, x: Datum| vec![Datum::Int4(a), x];
    assert_eq!(rows(&mut s, query), vec![row(0, Datum::Int4(1)), row(5, Datum::Int4(1))]);
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t LEFT JOIN (SELECT 1 AS x) s ON true");
    assert_eq!(plan, vec![vec![Datum::text("Seq Scan on t")]]);
    let nulled = "SELECT t.a, s.x FROM t LEFT JOIN (t u LEFT JOIN (SELECT 1 AS x) s ON true) ON t.a = u.a AND u.a = 0 ORDER BY 1";
    assert_eq!(rows(&mut s, nulled), vec![row(0, Datum::Int4(1)), row(5, Datum::Null)]);
}
