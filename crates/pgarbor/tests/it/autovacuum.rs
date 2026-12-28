//! Background autovacuum and autoanalyze: what runs, what gives way, and what no vacuum may take.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::support::*;
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_types::Datum;

fn open() -> Database {
    let mut options = OpenOptions::in_memory();
    options.settings.push(("autovacuum_naptime".into(), "1s".into()));
    let db = Database::create("autovacuum.pga", options).unwrap();
    db.set_autovacuum_naptime(Duration::from_millis(50));
    db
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
        std::thread::sleep(Duration::from_millis(10));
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
fn a_worker_stops_for_a_rename_and_a_copy_of_its_database() {
    let db = open();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".into(), ..SessionOptions::default() };
    let mut there = db.session("main", options).unwrap();
    slow_table(&mut there);
    wait_for(&mut there, WORKERS);
    drop(there);
    let start = Instant::now();
    execute(&mut s, "ALTER DATABASE other RENAME TO renamed");
    execute(&mut s, "CREATE DATABASE copy TEMPLATE renamed");
    execute(&mut s, "DROP DATABASE renamed WITH (FORCE)");
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

/// PG `CountOtherDBBackends`: a session that is on its way out is waited for, one that stays is not.
#[test]
fn a_command_that_needs_a_database_waits_for_its_users_to_leave() {
    let db = open();
    // Confirm PG's 5s default before shortening for this test.
    assert_eq!(db.database_users_wait(), Duration::from_secs(5));
    db.set_database_users_wait(Duration::from_millis(200));
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".into(), ..SessionOptions::default() };
    for sql in ["CREATE DATABASE copy TEMPLATE other", "ALTER DATABASE other RENAME TO other2", "DROP DATABASE other2"] {
        let name = if sql.starts_with("DROP") { "other2" } else { "other" };
        std::thread::scope(|scope| {
            let (connected, wait) = std::sync::mpsc::channel();
            let (db, options) = (&db, options.clone());
            scope.spawn(move || {
                let there = db.session("main", SessionOptions { database: name.into(), ..options }).unwrap();
                connected.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                drop(there);
            });
            wait.recv().unwrap();
            execute(&mut s, sql);
        });
    }
    execute(&mut s, "CREATE DATABASE held");
    let _there = db.session("main", SessionOptions { database: "held".into(), ..options }).unwrap();
    for sql in ["ALTER DATABASE held RENAME TO free", "DROP DATABASE held"] {
        let start = Instant::now();
        let error = s.simple_query(sql).expect_err(sql);
        assert!(start.elapsed() >= Duration::from_millis(200), "{:?}", start.elapsed());
        assert_eq!(error.message, "database \"held\" is being accessed by other users");
        assert_eq!(error.detail.as_deref(), Some("There is 1 other session using the database."));
    }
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
    std::thread::sleep(Duration::from_millis(250));
    // It would otherwise be a deadlock: the worker holding `t` and waiting for this transaction.
    execute(&mut s, "ALTER TABLE t ADD COLUMN b int");
    execute(&mut s, "COMMIT");
    wait_for(&mut s, "SELECT autoanalyze_count FROM pg_stat_user_tables WHERE relname = 't'");
}

/// A database that keeps what the server logs.
fn logged() -> (Database, Arc<Mutex<Vec<String>>>) {
    let db = open();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    db.on_server_log(move |line| sink.lock().unwrap().push(line.to_string()));
    (db, lines)
}

fn wait_for_lines(lines: &Mutex<Vec<String>>, part: &str, at_least: usize) {
    let start = Instant::now();
    while lines.lock().unwrap().iter().filter(|l| l.contains(part)).count() < at_least {
        assert!(start.elapsed() < Duration::from_secs(30), "no {part:?} in {:?}", lines.lock().unwrap());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn what_autovacuum_did_is_logged_as_the_tables_min_duration_says() {
    let (db, lines) = logged();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE quiet (a int) WITH (log_autovacuum_min_duration = -1)");
    execute(&mut s, "CREATE TABLE t (a int) WITH (log_autovacuum_min_duration = 0)");
    execute(&mut s, "INSERT INTO quiet SELECT generate_series(1, 2000)");
    execute(&mut s, "INSERT INTO t SELECT generate_series(1, 2000)");
    wait_for_lines(&lines, "automatic vacuum of table \"postgres.public.t\"", 1);
    wait_for_lines(&lines, "automatic analyze of table \"postgres.public.t\"", 1);
    wait_for(&mut s, "SELECT autoanalyze_count FROM pg_stat_user_tables WHERE relname = 'quiet'");
    assert!(!lines.lock().unwrap().iter().any(|l| l.contains("quiet")));
}

#[test]
fn a_table_that_autovacuum_fails_on_is_logged_each_time() {
    let (db, lines) = logged();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE gate (x int)");
    execute(
        &mut s,
        "CREATE FUNCTION public.checked(a int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS \
         $$ BEGIN IF EXISTS (SELECT FROM public.gate) THEN RAISE 'the gate is shut'; END IF; RETURN a; END $$",
    );
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE INDEX ON t (public.checked(a))");
    execute(&mut s, "BEGIN");
    execute(&mut s, "INSERT INTO t SELECT generate_series(1, 2000)");
    execute(&mut s, "INSERT INTO gate VALUES (1)");
    execute(&mut s, "COMMIT");
    wait_for_lines(&lines, "ERROR:  the gate is shut", 2);
    wait_for_lines(&lines, "of table \"postgres.public.t\"", 2);
}

#[test]
fn a_deleted_branch_and_a_dropped_database_are_no_errors() {
    let (db, lines) = logged();
    let mut s = session(&db, "main");
    db.create_branch("side", "main").unwrap();
    let mut side = session(&db, "side");
    execute(&mut side, "CREATE TABLE t (a int)");
    execute(&mut side, "INSERT INTO t SELECT generate_series(1, 2000)");
    drop(side);
    db.delete_branch("side", false).unwrap();
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".into(), ..SessionOptions::default() };
    let mut there = db.session("main", options).unwrap();
    execute(&mut there, "CREATE TABLE t (a int)");
    execute(&mut there, "INSERT INTO t SELECT generate_series(1, 2000)");
    drop(there);
    execute(&mut s, "DROP DATABASE other");
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(*lines.lock().unwrap(), Vec::<String>::new());
}

#[test]
fn the_launcher_is_listed_while_autovacuum_is_on() {
    let row = "SELECT concat_ws('|', datname, usename, state, wait_event_type, wait_event, query) \
               FROM pg_stat_activity WHERE backend_type = 'autovacuum launcher'";
    let db = open();
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, row), vec![vec![Datum::text("Activity|AutovacuumMain|")]]);
    execute(&mut s, "ALTER SYSTEM SET autovacuum = off");
    execute(&mut s, "SELECT pg_reload_conf()");
    assert!(rows(&mut s, row).is_empty());
}

/// Vacuumed rows leave room that the next rows take, as the pages record it.
#[test]
fn rows_inserted_after_an_autovacuum_take_the_room_it_freed() {
    let db = open();
    let mut s = session(&db, "main");
    let size = "SELECT pg_relation_size('t')";
    execute(&mut s, "CREATE TABLE t (a int, b text)");
    execute(&mut s, "INSERT INTO t SELECT i, repeat('x', 100) FROM generate_series(1, 4000) i");
    wait_for(&mut s, VACUUMED);
    let full = count(&mut s, size);
    let vacuums = count(&mut s, VACUUMED);
    execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
    wait_for(&mut s, &format!("{VACUUMED} AND autovacuum_count > {vacuums}"));
    execute(&mut s, "INSERT INTO t SELECT i, repeat('x', 100) FROM generate_series(1, 1900) i");
    assert_eq!(count(&mut s, size), full);
}

/// Use up two transaction ids `count` times.
fn burn_ids(s: &mut Session, count: u32) {
    execute(s, &format!("DO $$ BEGIN FOR i IN 1..{count} LOOP PERFORM pg_current_xact_id(); COMMIT; END LOOP; END $$"));
}

/// PG `vacuum_get_cutoffs`: VACUUM freezes rows older than half of `autovacuum_freeze_max_age` when that
/// is less than `vacuum_freeze_min_age`.
#[test]
fn vacuum_freezes_at_half_of_a_low_freeze_max_age() {
    let mut options = OpenOptions::in_memory();
    options.settings.push(("autovacuum".into(), "off".into()));
    options.settings.push(("autovacuum_freeze_max_age".into(), "100000".into()));
    let db = Database::create("freeze.pga", options).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    burn_ids(&mut s, 10_000);
    execute(&mut s, "INSERT INTO t VALUES (2)");
    burn_ids(&mut s, 20_000);
    let age = "SELECT age(relfrozenxid)::bigint FROM pg_class WHERE relname = 't'";
    assert!(count(&mut s, age) > 50_000);
    execute(&mut s, "VACUUM t");
    let after = count(&mut s, age);
    // The first row is frozen and the second, 40000 ids old, is not.
    assert!((40_000..=40_020).contains(&after), "{after}");
}

/// PostgreSQL's other workers go on while one waits for the lock of a table it must vacuum.
#[test]
fn a_locked_table_that_must_be_vacuumed_keeps_no_other_table_waiting() {
    let mut options = OpenOptions::in_memory();
    options.settings.push(("autovacuum_naptime".into(), "1s".into()));
    options.settings.push(("autovacuum_freeze_max_age".into(), "100000".into()));
    let db = Database::create("wraparound.pga", options).unwrap();
    db.set_autovacuum_naptime(Duration::from_millis(50));
    let mut holder = session(&db, "main");
    execute(&mut holder, "CREATE TABLE held (a int)");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "LOCK TABLE held IN ACCESS EXCLUSIVE MODE");
    let mut s = session(&db, "main");
    burn_ids(&mut s, 55_000);
    let waiting = "SELECT count(*) FROM pg_stat_activity WHERE query LIKE '%public.held (to prevent wraparound)' \
                   AND wait_event_type = 'Lock'";
    wait_for(&mut s, waiting);
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "INSERT INTO t SELECT generate_series(1, 1000)");
    execute(&mut s, "DELETE FROM t WHERE a < 500");
    wait_for(&mut s, &format!("{VACUUMED} AND autovacuum_count > 0 AND n_dead_tup = 0"));
    assert_eq!(count(&mut s, waiting), 1);
    execute(&mut holder, "COMMIT");
    wait_for(&mut s, "SELECT autovacuum_count FROM pg_stat_user_tables WHERE relname = 'held'");
}

/// PostgreSQL's launcher makes its schedule anew when the settings are reloaded.
#[test]
fn a_reload_starts_the_nap_again() {
    let mut options = OpenOptions::in_memory();
    options.settings.push(("autovacuum_naptime".into(), "4s".into()));
    let db = Database::create("reload.pga", options).unwrap();
    db.set_autovacuum_naptime(Duration::from_millis(400));
    let start = Instant::now();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "INSERT INTO t SELECT generate_series(1, 2000)");
    std::thread::sleep(Duration::from_millis(250).saturating_sub(start.elapsed()));
    execute(&mut s, "SELECT pg_reload_conf()");
    // The nap that began with the database would have ended by now.
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(count(&mut s, "SELECT autoanalyze_count FROM pg_stat_user_tables WHERE relname = 't'"), 0);
    wait_for(&mut s, "SELECT autoanalyze_count FROM pg_stat_user_tables WHERE relname = 't'");
}

/// A long-running reader pins the later delete. The worker can still
/// reclaim the earlier one without changing what the reader sees.
#[test]
fn autovacuum_reuses_the_older_delete_with_a_reader_open() {
    let db = open();
    let (mut s, mut reader) = (session(&db, "main"), session(&db, "main"));
    execute(&mut s, "CREATE TABLE t (a int) WITH (autovacuum_enabled = off)");
    execute(&mut s, "INSERT INTO t SELECT generate_series(1, 2000)");
    execute(&mut s, "DELETE FROM t WHERE a % 2 = 0");
    execute(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(count(&mut reader, "SELECT count(*) FROM t"), 1000);
    execute(&mut s, "DELETE FROM t WHERE a = 1");
    execute(&mut s, "ALTER TABLE t SET (autovacuum_enabled = on)");
    wait_for(&mut s, VACUUMED);
    execute(&mut s, "INSERT INTO t SELECT generate_series(2001, 2900)");
    assert_eq!(count(&mut s, "SELECT count(*) FROM t WHERE ctid = '(0,1)'"), 0);
    assert_eq!(count(&mut s, "SELECT count(*) FROM t WHERE ctid = '(0,2)'"), 1);
    assert_eq!(count(&mut reader, "SELECT sum(a) FROM t"), 1_000_000);
}
