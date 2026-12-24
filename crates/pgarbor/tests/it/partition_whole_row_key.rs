//! A partition key that is the whole row of its table: the key has the table's own rowtype, so bounds
//! written as row literals are read as that type, and rows route to the partition that matches them.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn whole_row_key_routes_rows_and_refuses_the_rest() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE partitioned (a int, b int) PARTITION BY LIST ((partitioned))");
    execute(&mut s, "CREATE TABLE partitioned1 PARTITION OF partitioned FOR VALUES IN ('(1,2)')");
    execute(&mut s, "CREATE TABLE partitioned2 PARTITION OF partitioned FOR VALUES IN ('(2,4)')");

    execute(&mut s, "INSERT INTO partitioned VALUES (1, 2)");
    execute(&mut s, "INSERT INTO partitioned VALUES (2, 4)");
    let refused = s.simple_query("INSERT INTO partitioned VALUES (1, 3)");
    assert!(refused.is_err(), "a row no partition accepts must be refused");

    let one = rows(&mut s, "SELECT a, b FROM partitioned1");
    assert_eq!(one, [[Datum::Int4(1), Datum::Int4(2)]]);
    let two = rows(&mut s, "SELECT a, b FROM partitioned2");
    assert_eq!(two, [[Datum::Int4(2), Datum::Int4(4)]]);

    let found = rows(&mut s, "SELECT a FROM partitioned WHERE partitioned = '(1,2)'::partitioned");
    assert_eq!(found, [[Datum::Int4(1)]]);
}
