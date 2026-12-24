//! Review findings of the stack that changed which rows or values came back (PostgreSQL 18.6).

mod support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn int8s(rows: &[[i64; 2]]) -> Vec<Vec<Datum>> {
    rows.iter().map(|r| r.iter().map(|v| Datum::Int8(*v)).collect()).collect()
}

#[test]
fn sort_keys_written_alike_keep_their_own_values() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int4)");
    execute(&mut s, "INSERT INTO g VALUES (1), (2)");
    execute(&mut s, "CREATE SEQUENCE n");
    execute(&mut s, "CREATE SEQUENCE other");
    let got = rows(&mut s, "SELECT k, l FROM (SELECT nextval('n') k, nextval('n') l, nextval('other') m FROM g ORDER BY 1, 2 OFFSET 0) q");
    assert_eq!(got, int8s(&[[1, 2], [3, 4]]));
    assert_eq!(rows(&mut s, "SELECT last_value, currval('n') FROM other"), int8s(&[[2, 4]]));
}
