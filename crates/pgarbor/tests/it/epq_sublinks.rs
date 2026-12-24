//! After a concurrent update, `IN` and `EXISTS` conditions of UPDATE and DELETE are joins that are checked again with the
//! partner the row had. Expectations taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;
use std::time::Duration;

#[test]
fn a_new_version_is_tested_against_the_partner_the_row_had() {
    let cases: [(&str, &[(i32, i32, i32)]); 4] = [
        // Row 1 had no partner with its new key: the recheck does not look for another one.
        ("UPDATE t SET v = v + 1 WHERE EXISTS (SELECT 1 FROM s WHERE s.k = t.k)", &[(1, 5, 0), (2, 2, 1), (3, 3, 0)]),
        ("DELETE FROM t WHERE k IN (SELECT k FROM s)", &[(1, 5, 0), (3, 3, 0)]),
        // An antijoin's row has no partner: the new version passes.
        ("UPDATE t SET v = v + 1 WHERE NOT EXISTS (SELECT 1 FROM s WHERE s.k = t.k)", &[(1, 5, 0), (2, 2, 0), (3, 3, 1)]),
        ("UPDATE t SET v = v + 1 WHERE k IN (SELECT s.k FROM s, u WHERE u.k = s.k)", &[(1, 5, 0), (2, 2, 1), (3, 3, 0)]),
    ];
    for (statement, expected) in cases {
        let db = Database::in_memory().expect("create");
        let mut a = session(&db, "main");
        execute(&mut a, "CREATE TABLE t (id int PRIMARY KEY, k int, v int)");
        execute(&mut a, "CREATE TABLE s (k int)");
        execute(&mut a, "CREATE TABLE u (k int)");
        execute(&mut a, "INSERT INTO t VALUES (1, 1, 0), (2, 2, 0), (3, 3, 0)");
        execute(&mut a, "INSERT INTO s VALUES (1), (2), (5)");
        execute(&mut a, "INSERT INTO u VALUES (1), (2)");
        execute(&mut a, "BEGIN");
        execute(&mut a, "UPDATE t SET k = 5 WHERE id = 1");
        std::thread::scope(|scope| {
            // A session stays on the thread it was made on.
            let waiting = scope.spawn(|| execute(&mut session(&db, "main"), statement));
            std::thread::sleep(Duration::from_millis(200));
            execute(&mut a, "COMMIT");
            waiting.join().expect("the waiting statement");
        });
        let expected: Vec<Vec<Datum>> = expected.iter().map(|r| vec![Datum::Int4(r.0), Datum::Int4(r.1), Datum::Int4(r.2)]).collect();
        assert_eq!(rows(&mut a, "SELECT id, k, v FROM t ORDER BY id"), expected, "{statement}");
    }
}

#[test]
fn a_nested_semijoin_is_joined_by_columns_its_rows_have() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, k int)");
    execute(&mut s, "CREATE TABLE s (k int)");
    execute(&mut s, "CREATE TABLE u (k int)");
    execute(&mut s, "CREATE INDEX ON t (k)");
    execute(&mut s, "CREATE INDEX ON s (k)");
    execute(&mut s, "INSERT INTO t SELECT g, g FROM generate_series(1, 3000) g");
    execute(&mut s, "INSERT INTO s SELECT g % 7 FROM generate_series(1, 40) g");
    execute(&mut s, "INSERT INTO u VALUES (1), (2)");
    execute(&mut s, "ANALYZE");
    let query = "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM s WHERE s.k = t.k AND EXISTS (SELECT 1 FROM u WHERE u.k = s.k)) ORDER BY id";
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
}
