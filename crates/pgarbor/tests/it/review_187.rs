//! Review repairs of the 18.7 batch. Expected results are PostgreSQL 18.7's.
use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

#[test]
fn an_unproven_not_null_does_not_drop_a_group_key() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int)");
    execute(&mut s, "INSERT INTO g VALUES (null,1),(null,2),(null,1),(null,2),(null,1),(5,5)");
    execute(&mut s, "CREATE UNIQUE INDEX ON g (a)");
    execute(&mut s, "ALTER TABLE g ADD CONSTRAINT g_nn NOT NULL a NOT VALID");
    execute(&mut s, "ANALYZE g");
    execute(&mut s, "SET enable_hashagg = off");
    let got = rows(&mut s, "SELECT coalesce(a, 0), b, count(*) FROM g GROUP BY a, b ORDER BY 1, 2");
    let row = |a, b, n| vec![Datum::Int4(a), Datum::Int4(b), Datum::Int8(n)];
    assert_eq!(got, [row(0, 1, 3), row(0, 2, 2), row(5, 5, 1)]);
}
