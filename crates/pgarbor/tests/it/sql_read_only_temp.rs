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

#[test]
fn temporary_tables_need_temporary_on_the_database() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r; SET ROLE r; CREATE TEMP TABLE before (x int); RESET ROLE");
    execute(&mut s, "REVOKE TEMP ON DATABASE postgres FROM PUBLIC; SET ROLE r");
    // The session already has its temporary schema: CREATE on it goes with TEMPORARY.
    let e = s.simple_query("CREATE TEMP TABLE after (x int)").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42501");
    assert!(e.message.starts_with("permission denied for schema pg_temp_"), "{}", e.message);
    assert_eq!(e.position, Some(19));

    // A session without one may not make it.
    let mut fresh = session(&db, "main");
    execute(&mut fresh, "SET ROLE r");
    let e = fresh.simple_query("CREATE TEMP TABLE t (x int)").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42501");
    assert_eq!(e.message, "permission denied to create temporary tables in database \"postgres\"");
}

#[test]
fn a_transaction_that_dropped_a_temporary_table_cannot_be_prepared() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for work in [
        "INSERT INTO t VALUES (1); DROP TABLE t",
        "DROP TABLE t",
        "CREATE TEMP TABLE u(a int); DROP TABLE u",
        "SAVEPOINT p; DROP TABLE t; ROLLBACK TO p",
    ] {
        execute(&mut s, "DROP TABLE IF EXISTS t; CREATE TEMP TABLE t(a int)");
        execute(&mut s, "BEGIN");
        execute(&mut s, work);
        let e = s.simple_query("PREPARE TRANSACTION 'p'").expect_err(work);
        assert_eq!(e.sqlstate.code(), "0A000", "{work}");
        assert_eq!(e.message, "cannot PREPARE a transaction that has operated on temporary objects");
    }
}
