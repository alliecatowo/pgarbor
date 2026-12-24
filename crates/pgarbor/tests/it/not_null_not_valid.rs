//! PG 18 `NOT NULL ... NOT VALID` table constraints. Expected behaviour taken from PostgreSQL 18.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn not_valid_not_null_is_enforced_for_new_rows_until_validated() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int)");
    execute(&mut s, "INSERT INTO t VALUES (NULL)");
    execute(&mut s, "ALTER TABLE t ADD CONSTRAINT n NOT NULL x NOT VALID");
    let state = "SELECT convalidated FROM pg_constraint WHERE conname = 'n'";
    assert_eq!(rows(&mut s, state), vec![vec![Datum::Bool(false)]]);
    assert!(s.simple_query("INSERT INTO t VALUES (NULL)").is_err());
    assert!(s.simple_query("ALTER TABLE t ADD PRIMARY KEY (x)").is_err());
    assert!(s.simple_query("ALTER TABLE t VALIDATE CONSTRAINT n").is_err());
    execute(&mut s, "DELETE FROM t");
    execute(&mut s, "ALTER TABLE t ALTER x SET NOT NULL");
    assert_eq!(rows(&mut s, state), vec![vec![Datum::Bool(true)]]);
    execute(&mut s, "CREATE TABLE u (a int, NOT NULL a NOT VALID)");
}

#[test]
fn a_duplicate_key_is_reported_before_a_null_in_a_table_not_rewritten() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    crate::support::execute(&mut s, "create table dup_null (a int, b int)");
    crate::support::execute(&mut s, "insert into dup_null values (null, 1), (1, 1), (1, 2)");
    for (sql, error) in [
        ("alter table dup_null add primary key (a)", "23505 could not create unique index \"dup_null_pkey\""),
        ("alter table dup_null add check (b > 1), add unique (a)", "23505 could not create unique index \"dup_null_a_key\""),
        ("alter table dup_null alter a type bigint, add primary key (a)", "23502 column \"a\" of relation \"dup_null\" contains null values"),
    ] {
        assert_eq!(crate::support::seen(&mut s, sql), error, "{sql}");
    }
}
