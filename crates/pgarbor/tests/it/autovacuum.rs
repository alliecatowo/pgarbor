//! Background autovacuum and autoanalyze: what runs, what gives way, and what no vacuum may take.
use std::time::{Duration, Instant};

use crate::support::*;
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_types::Datum;

fn open() -> Database {
    let mut options = OpenOptions::in_memory();
    options.settings.push(("autovacuum_naptime".into(), "1s".into()));
    Database::create("autovacuum.pga", options).unwrap()
}

fn count(s: &mut Session, sql: &str) -> i64 {
    match rows(s, sql).first().and_then(|r| r.first()) {
        Some(Datum::Int8(n)) => *n,
        None => 0,
        other => panic!("a count expected: {other:?}"),
    }
}

fn wait_for(s: &mut Session, sql: &str) {
    let start = Instant::now();
    while count(s, sql) == 0 {
        assert!(start.elapsed() < Duration::from_secs(30), "still nothing: {sql}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const VACUUMED: &str = "SELECT autovacuum_count FROM pg_stat_user_tables WHERE relname = 't'";
/// The worker of `t` once it holds the table.
const WORKERS: &str = "SELECT count(*) FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid \
                       WHERE a.backend_type = 'autovacuum worker' AND a.query = 'autovacuum: VACUUM ANALYZE public.t' \
                       AND l.relation = 't'::regclass AND l.mode = 'ShareUpdateExclusiveLock' AND l.granted";

#[test]
fn changed_tables_are_analyzed_and_vacuumed_and_old_snapshots_keep_their_rows() {
    let db = open();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "INSERT INTO t SELECT generate_series(1, 2000)");
    wait_for(&mut s, "SELECT autoanalyze_count FROM pg_stat_user_tables WHERE relname = 't'");
    assert_eq!(count(&mut s, "SELECT reltuples::bigint FROM pg_class WHERE relname = 't'"), 2000);
    db.create_branch("before", "main").unwrap();
    let mut reader = session(&db, "main");
    execute(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(count(&mut reader, "SELECT sum(a) FROM t"), 2_001_000);
    let vacuums = count(&mut s, VACUUMED);
    execute(&mut s, "DELETE FROM t WHERE a > 500");
    wait_for(&mut s, &format!("{VACUUMED} AND autovacuum_count > {vacuums}"));
    assert_eq!(count(&mut reader, "SELECT sum(a) FROM t"), 2_001_000);
    execute(&mut reader, "COMMIT");
    assert_eq!(count(&mut reader, "SELECT count(*) FROM t"), 500);
    let mut before = session(&db, "before");
    assert_eq!(count(&mut before, "SELECT sum(a) FROM t"), 2_001_000);
    assert_eq!(count(&mut s, "SELECT vacuum_count + analyze_count FROM pg_stat_user_tables WHERE relname = 't'"), 0);
}

/// A table whose autovacuum stays in the expression of its index while `gate` has a row.
fn slow_table(s: &mut Session) {
    execute(s, "CREATE TABLE gate (x int)");
    execute(
        s,
        "CREATE FUNCTION public.slow(a int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS \
         $$ BEGIN IF EXISTS (SELECT FROM public.gate) THEN PERFORM pg_sleep(60); END IF; RETURN a; END $$",
    );
    execute(s, "CREATE TABLE t (a int)");
    execute(s, "CREATE INDEX ON t (public.slow(a))");
    execute(s, "BEGIN");
    execute(s, "INSERT INTO t SELECT generate_series(1, 2000)");
    execute(s, "INSERT INTO gate VALUES (1)");
    execute(s, "COMMIT");
}

#[test]
fn a_worker_gives_way_to_a_statement_that_needs_its_table() {
    let db = open();
    let mut s = session(&db, "main");
    slow_table(&mut s);
    wait_for(&mut s, WORKERS);
    let start = Instant::now();
    execute(&mut s, "ALTER TABLE t ADD COLUMN b int");
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

#[test]
fn a_worker_stops_for_a_branch_deletion_and_a_close() {
    let db = open();
    let mut s = session(&db, "main");
    db.create_branch("side", "main").unwrap();
    let mut side = session(&db, "side");
    slow_table(&mut side);
    wait_for(&mut side, WORKERS);
    drop(side);
    let start = Instant::now();
    db.delete_branch("side", false).unwrap();
    slow_table(&mut s);
    wait_for(&mut s, WORKERS);
    drop(s);
    db.close().unwrap();
    assert!(start.elapsed() < Duration::from_secs(45), "{:?}", start.elapsed());
}

#[test]
fn a_worker_stops_for_drop_database() {
    let db = open();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".into(), ..SessionOptions::default() };
    let mut there = db.session("main", options).unwrap();
    slow_table(&mut there);
    wait_for(&mut there, WORKERS);
    drop(there);
    let start = Instant::now();
    execute(&mut s, "DROP DATABASE other");
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

#[test]
fn a_worker_does_not_queue_behind_an_open_schema_change() {
    let db = open();
    let mut s = session(&db, "main");
    let mut other = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TABLE v (a int)");
    execute(&mut other, "INSERT INTO t SELECT generate_series(1, 3000)");
    std::thread::sleep(Duration::from_millis(2500));
    // It would otherwise be a deadlock: the worker holding `t` and waiting for this transaction.
    execute(&mut s, "ALTER TABLE t ADD COLUMN b int");
    execute(&mut s, "COMMIT");
    wait_for(&mut s, "SELECT autoanalyze_count FROM pg_stat_user_tables WHERE relname = 't'");
}
