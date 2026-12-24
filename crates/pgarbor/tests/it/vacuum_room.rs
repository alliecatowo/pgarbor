//! VACUUM records the room of a table whoever else is active, as PostgreSQL does, and hands out no slot that a
//! snapshot, a branch or a running transaction still has.
use crate::support::*;
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_fault::{FaultPlan, FaultVfs};
use pgarbor_types::Datum;
use std::sync::Arc;

fn options(vfs: &FaultVfs) -> OpenOptions {
    let mut options = OpenOptions { vfs: Some(Arc::new(vfs.clone())), max_prepared_transactions: 2, ..OpenOptions::default() };
    options.settings.push(("autovacuum".into(), "off".into()));
    options
}

fn open() -> (Database, FaultVfs) {
    let vfs = FaultVfs::new(FaultPlan::none(1));
    (Database::create("/room.pga", options(&vfs)).expect("create"), vfs)
}

fn number(s: &mut Session, sql: &str) -> i64 {
    match rows(s, sql).first().and_then(|r| r.first()) {
        Some(Datum::Int8(n)) => *n,
        other => panic!("a number expected for {sql}: {other:?}"),
    }
}

const SIZE: &str = "SELECT pg_relation_size('t')";

/// Fill `t`; returns its size.
fn fill(s: &mut Session) -> i64 {
    execute(s, "CREATE TABLE t (a int, b text)");
    execute(s, "CREATE INDEX t_a ON t (a)");
    execute(s, "INSERT INTO t SELECT i, repeat('x', 100) FROM generate_series(1, 4000) i");
    number(s, SIZE)
}

fn add(s: &mut Session, from: i32, to: i32) {
    execute(s, &format!("INSERT INTO t SELECT i, repeat('y', 100) FROM generate_series({from}, {to}) i"));
}

/// Every row has its own `ctid`, and the index finds the rows a scan of the table finds.
fn sound(s: &mut Session, count: i64) {
    assert_eq!(number(s, "SELECT count(*) FROM t"), count);
    assert_eq!(number(s, "SELECT count(DISTINCT ctid::text) FROM t"), count);
    execute(s, "SET enable_seqscan = off");
    assert_eq!(number(s, "SELECT count(*) FROM t WHERE a > 0"), count);
    execute(s, "RESET enable_seqscan");
}

fn other_database(db: &Database, s: &mut Session) -> Session {
    execute(s, "CREATE DATABASE d2");
    let options = SessionOptions { database: "d2".to_string(), ..SessionOptions::default() };
    db.session("main", options).expect("connect")
}

#[test]
fn a_transaction_of_another_database_costs_a_table_no_room() {
    let (db, _) = open();
    let mut s = session(&db, "main");
    let mut other = other_database(&db, &mut s);
    execute(&mut other, "CREATE TABLE o (a int)");
    let full = fill(&mut s);
    execute(&mut other, "BEGIN");
    execute(&mut other, "INSERT INTO o VALUES (1)");
    execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
    execute(&mut s, "VACUUM t");
    add(&mut s, 1, 1900);
    assert_eq!(number(&mut s, SIZE), full);
    sound(&mut s, 3900);
}

/// Twenty rounds with other tables and databases at work keep the table as large as it was.
#[test]
fn rounds_of_delete_vacuum_and_insert_keep_the_size() {
    let (db, _) = open();
    let mut s = session(&db, "main");
    let mut other = other_database(&db, &mut s);
    execute(&mut other, "CREATE TABLE o (a int)");
    let full = fill(&mut s);
    execute(&mut s, "CREATE TABLE u (a int)");
    let mut writer = session(&db, "main");
    for _ in 0..20 {
        execute(&mut other, "BEGIN");
        execute(&mut other, "INSERT INTO o VALUES (1)");
        execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
        execute(&mut writer, "BEGIN");
        execute(&mut writer, "INSERT INTO u VALUES (1)");
        execute(&mut s, "VACUUM t");
        execute(&mut s, "INSERT INTO t SELECT i, repeat('y', 100) FROM generate_series(2, 4000, 2) i");
        execute(&mut writer, "COMMIT");
        execute(&mut other, "COMMIT");
        execute(&mut s, "VACUUM t");
        assert_eq!(number(&mut s, SIZE), full);
        sound(&mut s, 4000);
    }
}

#[test]
fn versions_of_running_transactions_keep_their_slots() {
    let (db, _) = open();
    let mut s = session(&db, "main");
    let full = fill(&mut s);
    execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
    execute(&mut s, "VACUUM t");
    // Into freed room, not committed, part of it rolled back to a savepoint; and one transaction prepared.
    let mut writer = session(&db, "main");
    execute(&mut writer, "BEGIN");
    add(&mut writer, 10_001, 10_300);
    execute(&mut writer, "SAVEPOINT a");
    add(&mut writer, 20_001, 20_100);
    execute(&mut writer, "ROLLBACK TO a");
    let mut two = session(&db, "main");
    execute(&mut two, "BEGIN");
    add(&mut two, 30_001, 30_100);
    execute(&mut two, "PREPARE TRANSACTION 'two'");
    execute(&mut s, "DELETE FROM t WHERE a % 4 = 1 AND a <= 4000");
    execute(&mut s, "VACUUM t");
    add(&mut s, 40_001, 41_000);
    assert_eq!(number(&mut s, SIZE), full);
    execute(&mut writer, "COMMIT");
    execute(&mut s, "COMMIT PREPARED 'two'");
    sound(&mut s, 1000 + 300 + 100 + 1000);
}

#[test]
fn an_old_snapshot_and_a_branch_keep_their_rows() {
    let (db, _) = open();
    let mut s = session(&db, "main");
    let full = fill(&mut s);
    let sum = 8_002_000;
    db.create_branch("before", "main").expect("branch");
    let mut reader = session(&db, "main");
    execute(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(number(&mut reader, "SELECT sum(a) FROM t"), sum);
    execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
    execute(&mut s, "VACUUM t");
    add(&mut s, 10_001, 11_900);
    // The reader may still see the deleted rows, so their room is not free yet.
    assert!(number(&mut s, SIZE) > full);
    assert_eq!(number(&mut reader, "SELECT sum(a) FROM t"), sum);
    sound(&mut reader, 4000);
    execute(&mut reader, "COMMIT");
    execute(&mut s, "VACUUM t");
    let grown = number(&mut s, SIZE);
    add(&mut s, 20_001, 21_900);
    assert_eq!(number(&mut s, SIZE), grown);
    sound(&mut s, 5800);
    let mut before = session(&db, "before");
    assert_eq!(number(&mut before, "SELECT sum(a) FROM t"), sum);
    sound(&mut before, 4000);
}

#[test]
fn a_transaction_prepared_before_the_file_was_opened_keeps_its_slots() {
    let (db, vfs) = open();
    let mut s = session(&db, "main");
    fill(&mut s);
    execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
    execute(&mut s, "VACUUM t");
    execute(&mut s, "BEGIN");
    add(&mut s, 10_001, 10_500);
    execute(&mut s, "PREPARE TRANSACTION 'two'");
    drop(s);
    drop(db);
    let db = Database::open("/room.pga", options(&vfs)).expect("open");
    let mut s = session(&db, "main");
    execute(&mut s, "DELETE FROM t WHERE a % 4 = 1 AND a <= 4000");
    execute(&mut s, "VACUUM t");
    add(&mut s, 20_001, 21_000);
    execute(&mut s, "COMMIT PREPARED 'two'");
    sound(&mut s, 1000 + 500 + 1000);
}
