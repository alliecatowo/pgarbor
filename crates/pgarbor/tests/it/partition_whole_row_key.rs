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

#[test]
fn altering_a_column_of_a_whole_row_key_table_is_refused_as_in_postgres() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE u (a int, b int) PARTITION BY LIST ((u))");
    execute(&mut s, "CREATE TABLE u1 PARTITION OF u FOR VALUES IN ('(1,2)')");
    let err = s.simple_query("ALTER TABLE u ALTER COLUMN b TYPE int USING 0").unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("0A000", "cannot alter table \"u\" because table u uses its row type")
    );
}

#[test]
fn adding_or_dropping_a_column_of_a_whole_row_key_tree_is_refused_and_the_table_still_works() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int) PARTITION BY LIST ((t))");
    execute(&mut s, "CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('(1,2)')");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    let err = s.simple_query("ALTER TABLE t ADD COLUMN c int").unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    let err = s.simple_query("ALTER TABLE t DROP COLUMN b").unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    // A partition's column is inherited: PostgreSQL says so first.
    let err = s.simple_query("ALTER TABLE t1 DROP COLUMN b").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P16");

    // Nothing changed: the rows, the bounds and new partitions still work.
    let all = rows(&mut s, "SELECT a, b FROM t");
    assert_eq!(all, [[Datum::Int4(1), Datum::Int4(2)]]);
    execute(&mut s, "CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('(2,4)')");
    execute(&mut s, "INSERT INTO t VALUES (2, 4)");
    assert!(s.simple_query("INSERT INTO t VALUES (1, 3)").is_err());
}

#[test]
fn a_lower_level_whole_row_key_refuses_a_column_change_of_the_tree() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int, b int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE m PARTITION OF r FOR VALUES FROM (0) TO (10) PARTITION BY LIST ((m))");
    execute(&mut s, "CREATE TABLE g PARTITION OF m FOR VALUES IN ('(1,2)')");
    let err = s.simple_query("ALTER TABLE r ADD COLUMN c int").unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    let err = s.simple_query("ALTER TABLE r DROP COLUMN b").unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    execute(&mut s, "INSERT INTO r VALUES (1, 2)");
    let found = rows(&mut s, "SELECT a FROM g");
    assert_eq!(found, [[Datum::Int4(1)]]);
}
