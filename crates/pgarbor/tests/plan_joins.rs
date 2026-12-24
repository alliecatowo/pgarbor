mod support;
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
