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
