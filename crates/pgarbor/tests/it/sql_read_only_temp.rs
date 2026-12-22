//! A read-only transaction may change the contents of temporary tables, and nothing else.
//! Expected results are PostgreSQL 18.6's.
use crate::support::{execute, session};
use pgarbor::Database;

#[test]
fn read_only_transactions_write_temporary_data_only() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE t(a serial PRIMARY KEY, b int); CREATE TABLE p(a int)");
    execute(&mut s, "BEGIN READ ONLY; INSERT INTO t(b) VALUES (1); UPDATE t SET b = 2; DELETE FROM t; COMMIT");
    for (sql, command) in [
        ("INSERT INTO p VALUES (1)", "INSERT"),
        ("TRUNCATE t", "TRUNCATE TABLE"),
        ("CREATE TEMP TABLE u(a int)", "CREATE TABLE"),
    ] {
        execute(&mut s, "BEGIN READ ONLY");
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "25006", "{sql}");
        assert_eq!(err.message, format!("cannot execute {command} in a read-only transaction"));
        execute(&mut s, "ROLLBACK");
    }
}
