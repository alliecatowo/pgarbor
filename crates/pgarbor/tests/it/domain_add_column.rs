//! ADD COLUMN of a constrained domain checks every existing row, as `ATExecAddColumn` does.
use crate::support::{execute, rows, session};
use pgarbor::Database;

#[test]
fn add_column_of_a_constrained_domain_checks_existing_rows() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN req AS int NOT NULL");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "ALTER TABLE t ADD COLUMN b req");
    execute(&mut s, "ALTER TABLE t DROP COLUMN b");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    let error = s.simple_query("ALTER TABLE t ADD COLUMN c req").expect_err("NOT NULL domain");
    assert_eq!(error.sqlstate.code(), "23502");
    execute(&mut s, "CREATE DOMAIN five AS int DEFAULT 5 CHECK (VALUE > 0)");
    execute(&mut s, "ALTER TABLE t ADD COLUMN d five");
    assert_eq!(rows(&mut s, "SELECT d FROM t").len(), 1);
}
