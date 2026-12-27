//! VACUUM records the room of a table whoever else is active, as PostgreSQL does, and hands out no slot that a
//! snapshot, a branch or a running transaction still has.
use crate::support::*;
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_fault::{CrashMode, DiskImage, FaultPlan, FaultVfs};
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

/// Every row a session sees, by a scan of the table and by one of the index, each row with its own `ctid`.
fn seen(s: &mut Session) -> Vec<Vec<Datum>> {
    let table = rows(s, "SELECT a, left(b, 1) FROM t ORDER BY a");
    execute(s, "SET enable_seqscan = off");
    let index = rows(s, "SELECT a, left(b, 1) FROM t WHERE a > 0 ORDER BY a");
    execute(s, "RESET enable_seqscan");
    assert!(table == index, "the index and the table differ");
    assert_eq!(number(s, "SELECT count(DISTINCT ctid::text) FROM t"), table.len() as i64);
    table
}

/// Delete a fifth, update a few, insert a fifth and VACUUM.
fn churn(s: &mut Session, round: i32) {
    execute(s, &format!("DELETE FROM t WHERE a <= {}", (round + 1) * 800));
    execute(s, &format!("UPDATE t SET b = repeat(chr(65 + {}), 100) WHERE a % 17 = {}", round % 26, round % 17));
    add(s, 4001 + round * 800, 4800 + round * 800);
    execute(s, "VACUUM t");
}

fn snapshot(db: &Database) -> (Session, Vec<Vec<Datum>>) {
    let mut s = session(db, "main");
    execute(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    let rows = seen(&mut s);
    (s, rows)
}

/// There is always a snapshot, but each VACUUM takes back the rows that were gone before the oldest one
/// (PG `HeapTupleSatisfiesVacuumHorizon`), and each snapshot goes on seeing its own.
#[test]
fn overlapping_snapshots_hold_only_the_rows_they_see() {
    let (db, _) = open();
    let mut s = session(&db, "main");
    let full = fill(&mut s);
    let mut readers = vec![snapshot(&db), snapshot(&db)];
    for round in 0..30 {
        churn(&mut s, round);
        for (reader, expected) in &mut readers {
            assert!(seen(reader) == *expected, "round {round}: a snapshot sees other rows");
        }
        // The older one ends and another starts.
        let (mut old, _) = readers.remove(0);
        execute(&mut old, "COMMIT");
        readers.push(snapshot(&db));
        seen(&mut s);
    }
    let size = number(&mut s, SIZE);
    assert!(size <= full * 2, "{full} grew to {size}");
}

/// The rows of `t` at the start, and the image of the file they are in.
fn baseline() -> (Vec<Vec<Datum>>, DiskImage) {
    let (db, vfs) = open();
    let mut s = session(&db, "main");
    fill(&mut s);
    let rows = seen(&mut s);
    drop(s);
    db.close().expect("close");
    (rows, vfs.live_image().expect("image"))
}

/// Open `image` again: the committed rows are there, and stay through VACUUM, new snapshots and new rows.
fn recovers(image: &DiskImage, expected: &[Vec<Datum>], context: &str) {
    let vfs = FaultVfs::from_image(image, FaultPlan::none(1));
    let db = Database::open("/room.pga", options(&vfs)).unwrap_or_else(|e| panic!("{context}: {e:?}"));
    let mut s = session(&db, "main");
    assert!(seen(&mut s) == expected, "{context}: rows lost or changed");
    let (mut reader, before) = snapshot(&db);
    execute(&mut s, "DELETE FROM t WHERE a % 3 = 0");
    execute(&mut s, "VACUUM t");
    add(&mut s, 90_001, 91_500);
    assert!(seen(&mut reader) == before, "{context}: a later snapshot sees other rows");
    execute(&mut reader, "COMMIT");
    execute(&mut s, "VACUUM t");
    add(&mut s, 92_001, 93_000);
    let kept = expected.iter().filter(|r| matches!(r.first(), Some(Datum::Int4(a)) if a % 3 != 0)).count();
    assert_eq!(seen(&mut s).len(), kept + 2500, "{context}");
    assert!(db.engine().branches().verify(pgarbor::VerifyLevel::Full).unwrap().is_ok(), "{context}: doctor");
}

/// The file stops taking writes at every step of a VACUUM beside open snapshots, and at the end of it and of
/// the inserts that follow into the room it freed.
#[test]
fn a_crash_during_and_after_vacuum_beside_snapshots_loses_no_row() {
    let (_, image) = baseline();
    // Two snapshots, one older and one newer than the rows VACUUM is to take back.
    let prepare = |plan: FaultPlan| {
        let vfs = FaultVfs::from_image(&image, plan);
        let db = Database::open("/room.pga", options(&vfs)).expect("open");
        let mut s = session(&db, "main");
        execute(&mut s, "DELETE FROM t WHERE a % 5 = 0");
        let older = snapshot(&db);
        execute(&mut s, "DELETE FROM t WHERE a % 5 = 1");
        let newer = snapshot(&db);
        execute(&mut s, "UPDATE t SET b = repeat('u', 100) WHERE a % 5 = 2");
        let rows = seen(&mut s);
        (vfs, db, s, [older, newer], rows)
    };
    let (vfs, db, mut s, readers, expected) = prepare(FaultPlan::none(1));
    let start = vfs.controller().mutating_ops();
    execute(&mut s, "VACUUM t");
    let end = vfs.controller().mutating_ops();
    assert!(end > start);
    drop((readers, s, db));
    for mode in [CrashMode::DropUnsynced, CrashMode::KeepUnsynced] {
        for cut in start..end {
            let mut plan = FaultPlan::crash_at(1, cut);
            plan.crash_mode = mode;
            let (vfs, _db, mut s, _readers, rows) = prepare(plan);
            assert!(rows == expected);
            let _ = s.simple_query("VACUUM t");
            assert!(vfs.controller().crashed(), "cut {cut}: not reached");
            recovers(&vfs.crash_image().expect("image"), &expected, &format!("{mode:?} cut {cut}"));
        }
        let mut plan = FaultPlan::none(1);
        plan.crash_mode = mode;
        let (vfs, _db, mut s, mut readers, _) = prepare(plan);
        execute(&mut s, "VACUUM t");
        add(&mut s, 50_001, 52_000);
        for (reader, before) in &mut readers {
            assert!(seen(reader) == *before, "a snapshot sees other rows after VACUUM and inserts");
        }
        let after = seen(&mut s);
        vfs.controller().trigger_crash();
        recovers(&vfs.crash_image().expect("image"), &after, &format!("{mode:?} after VACUUM"));
    }
}
