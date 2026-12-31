use super::*;
use crate::database::Database;
use crate::types::{SessionOptions, TxnStatus};
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_sql::ir::BoundStatement;

#[test]
fn failed_block_error_is_25p02() {
    let e = failed_block_err();
    assert_eq!(e.sqlstate.code(), "25P02");
    assert_eq!(e.message, "current transaction is aborted, commands ignored until end of transaction block");
}

#[test]
fn failed_block_accepts_only_exit_statements() {
    let commit = BoundStatement::Transaction(TransactionStmt::Commit { chain: false });
    let rb = BoundStatement::Transaction(TransactionStmt::Rollback { chain: true });
    let rb_to = BoundStatement::Transaction(TransactionStmt::RollbackToSavepoint("a".to_string()));
    let sp = BoundStatement::Transaction(TransactionStmt::Savepoint("a".to_string()));
    assert!(allowed_in_failed_block(&commit));
    assert!(allowed_in_failed_block(&rb));
    assert!(allowed_in_failed_block(&rb_to));
    assert!(!allowed_in_failed_block(&sp));
}

/// A statement that changes the catalog builds it once, so that creating a table among thousands
/// does not read them all twice. A temporary table's `ON COMMIT` action still runs.
#[test]
fn a_committed_change_builds_the_catalog_once() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE TABLE warmup (id int PRIMARY KEY)")?;
    s.simple_query("SELECT 1 FROM warmup")?;
    let before = CatalogSnapshot::loads_on_this_thread();
    for i in 0..10 {
        s.simple_query(&format!("CREATE TABLE t{i} (id int PRIMARY KEY, a text)"))?;
    }
    s.simple_query("SELECT 1 FROM t9")?;
    let loads = CatalogSnapshot::loads_on_this_thread() - before;
    assert!(loads <= 11, "10 tables built the catalog {loads} times");

    s.simple_query("CREATE TEMP TABLE kept (a int) ON COMMIT DELETE ROWS")?;
    s.simple_query("INSERT INTO kept VALUES (1)")?;
    let count = s.simple_query("SELECT count(*) FROM kept")?;
    assert_eq!(format!("{:?}", count[0].result.rows()), "[[Int8(0)]]");
    Ok(())
}

/// pg_dump locks every table it dumps. A lock that finds the catalog unchanged does not read it again,
/// and one that follows a change does.
#[test]
fn locking_a_table_does_not_read_an_unchanged_catalog() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE TABLE parent (a int); CREATE TABLE child () INHERITS (parent)")?;
    s.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
    s.simple_query("LOCK TABLE parent IN ACCESS SHARE MODE")?;
    let before = CatalogSnapshot::loads_on_this_thread();
    for _ in 0..10 {
        s.simple_query("LOCK TABLE parent IN ACCESS SHARE MODE")?;
    }
    assert_eq!(CatalogSnapshot::loads_on_this_thread(), before);

    let mut other = db.session("main", SessionOptions::default())?;
    other.simple_query("CREATE TABLE later () INHERITS (parent)")?;
    s.simple_query("LOCK TABLE parent IN ACCESS SHARE MODE")?;
    let held = s.simple_query("SELECT count(*) FROM pg_locks WHERE mode = 'AccessShareLock' AND relation = 'later'::regclass")?;
    assert_eq!(format!("{:?}", held[0].result.rows()), "[[Int8(1)]]");
    Ok(())
}

#[test]
fn sql_isolation_maps_to_core() {
    assert_eq!(core_isolation(SqlIsolation::ReadUncommitted), IsolationLevel::ReadUncommitted);
    assert_eq!(core_isolation(SqlIsolation::ReadCommitted), IsolationLevel::ReadCommitted);
    assert_eq!(core_isolation(SqlIsolation::RepeatableRead), IsolationLevel::RepeatableRead);
    assert_eq!(core_isolation(SqlIsolation::Serializable), IsolationLevel::Serializable);
}

#[test]
fn end_tags_and_bool_spelling() {
    assert_eq!(tag_for(CommitOutcome::Committed { seq: None }), "COMMIT");
    assert_eq!(tag_for(CommitOutcome::RolledBack), "ROLLBACK");
    assert_eq!(on_off(true), "on");
    assert_eq!(on_off(false), "off");
}

#[test]
fn block_requirements_follow_state() {
    let db = Database::in_memory().expect("in-memory database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert!(s.require_transaction_block("SAVEPOINT").is_err());
    assert!(s.prevent_in_transaction_block("VACUUM").is_ok());
    s.block = BlockState::ImplicitBlock;
    assert!(s.require_transaction_block("SAVEPOINT").is_err());
    assert!(s.require_any_block("LOCK TABLE").is_ok());
    assert_eq!(s.prevent_in_transaction_block("VACUUM").err().map(|e| e.sqlstate.code().to_string()).as_deref(), Some("25001"));
    s.block = BlockState::InBlock;
    assert!(s.require_transaction_block("SAVEPOINT").is_ok());
    s.block = BlockState::Failed;
    assert!(s.require_transaction_block("SAVEPOINT").is_ok());
    s.block = BlockState::Idle;
}

// Session-level behavior: needs the connect path (API-04/API-05) and simple Query (API-07/API-08).

fn session() -> Session {
    let db = Database::in_memory().expect("in-memory database");
    db.session("main", SessionOptions::default()).expect("session")
}

#[test]
fn commit_outside_block_warns_and_tags_commit() {
    let mut s = session();
    let out = s.simple_query_raw("COMMIT");
    assert!(out.error.is_none());
    assert_eq!(out.statements[0].result.tag(), "COMMIT");
    assert!(out.statements[0].notices.iter().any(|n| n.message == "there is no transaction in progress"));
    assert_eq!(out.status, TxnStatus::Idle);
}

#[test]
fn savepoint_outside_block_is_25p01() {
    let mut s = session();
    let out = s.simple_query_raw("SAVEPOINT a");
    let err = out.error.expect("error");
    assert_eq!(err.sqlstate.code(), "25P01");
    assert_eq!(err.message, "SAVEPOINT can only be used in transaction blocks");
}

#[test]
fn begin_twice_warns_25001() {
    let mut s = session();
    let out = s.simple_query_raw("BEGIN; BEGIN");
    assert!(out.error.is_none());
    assert_eq!(out.status, TxnStatus::InTransaction);
    assert!(out.statements[1].notices.iter().any(|n| n.message == "there is already a transaction in progress"));
}

#[test]
fn error_in_block_fails_until_rollback() {
    let mut s = session();
    let out = s.simple_query_raw("BEGIN; SELECT 1/0; SELECT 1");
    assert_eq!(out.status, TxnStatus::Failed);
    let next = s.simple_query_raw("SELECT 1");
    assert_eq!(next.error.as_ref().map(|e| e.sqlstate.code()), Some("25P02"));
    let end = s.simple_query_raw("COMMIT");
    assert_eq!(end.statements[0].result.tag(), "ROLLBACK");
    assert_eq!(end.status, TxnStatus::Idle);
}

#[test]
fn rollback_to_savepoint_leaves_failed_state() {
    let mut s = session();
    let out = s.simple_query_raw("BEGIN; SAVEPOINT a; SELECT 1/0");
    assert_eq!(out.status, TxnStatus::Failed);
    let back = s.simple_query_raw("ROLLBACK TO a");
    assert!(back.error.is_none());
    assert_eq!(back.status, TxnStatus::InTransaction);
}

#[test]
fn on_commit_drop_retries_after_concurrent_ddl() {
    let db = Database::in_memory().expect("in-memory database");
    let mut s1 = db.session("main", SessionOptions::default()).expect("s1");
    let mut s2 = db.session("main", SessionOptions::default()).expect("s2");

    let start = s1.simple_query_raw("BEGIN; CREATE TEMP TABLE temptest(col int) ON COMMIT DROP; INSERT INTO temptest VALUES (1)");
    assert!(start.error.is_none());
    assert_eq!(start.status, TxnStatus::InTransaction);

    // Concurrent DDL on another session changes the branch catalog before s1 commits.
    let ddl = s2.simple_query_raw("CREATE TABLE other_ddl(id int)");
    assert!(ddl.error.is_none());

    let commit = s1.simple_query_raw("COMMIT");
    assert!(commit.error.is_none(), "unexpected error: {:?}", commit.error);
    assert_eq!(commit.statements[0].result.tag(), "COMMIT");
    assert!(
        !commit.statements[0].notices.iter().any(|n| n.message == "there is no transaction in progress"),
        "spurious warning on COMMIT: {:?}",
        commit.statements[0].notices
    );
    assert_eq!(commit.status, TxnStatus::Idle);

    let after = s1.simple_query_raw("SELECT * FROM temptest");
    assert_eq!(after.error.as_ref().map(|e| e.sqlstate.code()), Some("42P01"));
}

#[test]
fn ensure_txn_honors_cached_default_transaction_gucs() {
    let mut s = session();
    s.simple_query("SET default_transaction_isolation = 'serializable'").unwrap();
    s.simple_query("SET default_transaction_read_only = on").unwrap();
    s.ensure_txn().unwrap();
    let txn = s.txn.as_ref().unwrap();
    assert_eq!(txn.isolation(), IsolationLevel::Serializable);
    assert!(txn.is_read_only());
    s.end_transaction(true).unwrap();

    s.simple_query("RESET default_transaction_isolation; RESET default_transaction_read_only").unwrap();
    s.ensure_txn().unwrap();
    let txn = s.txn.as_ref().unwrap();
    assert_eq!(txn.isolation(), IsolationLevel::ReadCommitted);
    assert!(!txn.is_read_only());
}
