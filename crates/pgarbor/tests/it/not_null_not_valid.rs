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
