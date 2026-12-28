//! The statistics of the server and its databases (behavior from PostgreSQL 18.6).
use crate::support;
use pgarbor::{Database, OpenOptions};
use support::{execute, rows, session};

#[test]
fn server_views_count_checkpoints_commits_and_tuples() {
    let (_db, mut s) = crate::support::open_main();
    let s = &mut s;
    let same = |s: &mut _, query: &str, expected: &str| {
        assert_eq!(format!("{:?}", rows(s, query)), format!("{:?}", rows(s, expected)), "{query}");
    };
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t VALUES (1), (2)");
    execute(s, "CHECKPOINT");
    same(s, "SELECT num_requested, num_done FROM pg_stat_checkpointer", "SELECT 1::int8, 1::int8");
    let database = "SELECT xact_commit >= 2, tup_inserted FROM pg_stat_database WHERE datname = current_database()";
    same(s, database, "SELECT true, 2::int8");
    same(s, "SELECT count(*) FROM pg_stat_slru", "SELECT 8::int8");
    same(s, "SELECT count(*) FROM pg_stat_io", "SELECT 79::int8");
    execute(s, "SELECT pg_stat_reset_shared('checkpointer')");
    same(s, "SELECT num_requested FROM pg_stat_checkpointer", "SELECT 0::int8");
    let err = s.simple_query("SELECT pg_stat_reset_shared('unknown')").expect_err("unknown target");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("22023", "unrecognized reset target: \"unknown\""));
}

#[test]
fn explain_shows_the_buffers_of_a_scan_unless_they_are_off() {
    let (_db, mut s) = crate::support::open_main();
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT generate_series(1, 1000)");
    let explain = |s: &mut _, options: &str| format!("{:?}", rows(s, &format!("EXPLAIN ({options}) SELECT * FROM t")));
    let on = explain(s, "ANALYZE");
    assert!(on.contains("Buffers: shared "), "{on}");
    let off = explain(s, "ANALYZE, BUFFERS OFF");
    assert!(!off.contains("Buffers"), "{off}");
    let json = explain(s, "ANALYZE, FORMAT JSON");
    assert!(json.contains("Shared Hit Blocks") && json.contains("Planning"), "{json}");
}

#[test]
fn prepared_transactions_count_when_they_are_resolved() {
    let path = std::env::temp_dir().join(format!("pgarbor-stats-2pc-{}.pga", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let options = OpenOptions { max_prepared_transactions: 2, ..OpenOptions::default() };
    let db = Database::open_or_create(&path, options).unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    let counted = "SELECT n_tup_ins, n_live_tup, n_dead_tup FROM pg_stat_user_tables WHERE relname = 't'";
    let same = |s: &mut _, expected: &str| {
        assert_eq!(format!("{:?}", rows(s, counted)), format!("{:?}", rows(s, expected)));
    };
    for (gid, end) in [("a", "COMMIT"), ("b", "ROLLBACK")] {
        execute(s, "BEGIN");
        execute(s, "INSERT INTO t VALUES (1)");
        execute(s, &format!("PREPARE TRANSACTION '{gid}'"));
        execute(s, &format!("{end} PREPARED '{gid}'"));
    }
    same(s, "SELECT 2::int8, 1::int8, 1::int8");
    let _ = std::fs::remove_file(&path);
}

/// PostgreSQL 18.6 matches SLRU names exactly: another spelling resets `other`.
#[test]
fn an_slru_name_in_another_case_resets_other() {
    let (_db, mut s) = crate::support::open_main();
    let s = &mut s;
    let reset = |s: &mut _, name: &str| format!("{:?}", rows(s, &format!("SELECT stats_reset FROM pg_stat_slru WHERE name = '{name}'")));
    let (transaction, other) = (reset(s, "transaction"), reset(s, "other"));
    std::thread::sleep(std::time::Duration::from_millis(2));
    execute(s, "SELECT pg_stat_reset_slru('TRANSACTION')");
    assert_eq!(reset(s, "transaction"), transaction);
    assert_ne!(reset(s, "other"), other);
}

/// The single integer of a query.
fn int(s: &mut pgarbor::Session, query: &str) -> i64 {
    match rows(s, query).first().and_then(|row| row.first()) {
        Some(pgarbor::Datum::Int4(v)) => i64::from(*v),
        Some(pgarbor::Datum::Int8(v)) => *v,
        other => panic!("{query}: {other:?}"),
    }
}

/// PostgreSQL shows nothing for the process ID of a session that has ended.
#[test]
fn an_ended_session_has_no_backend_statistics() {
    let (db, mut a) = crate::support::open_main();
    let mut b = session(&db, "main");
    let pid = int(&mut b, "SELECT pg_backend_pid()");
    let io = format!("SELECT count(*) FROM pg_stat_get_backend_io({pid})");
    let wal = format!("SELECT count(*) FROM pg_stat_get_backend_wal({pid}) w WHERE w.wal_records IS NOT NULL");
    assert!(int(&mut a, &io) > 0);
    drop(b);
    assert_eq!((int(&mut a, &io), int(&mut a, &wal)), (0, 0));
}

/// The reads of a transaction stay its own when another session commits on the same thread meanwhile.
#[test]
fn sessions_on_one_thread_keep_their_own_file_work() {
    let (db, mut a) = crate::support::open_main();
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(a int, b text)");
    execute(&mut a, "INSERT INTO t SELECT i, repeat('x', 100) FROM generate_series(1, 100000) i");
    let pid = int(&mut b, "SELECT pg_backend_pid()");
    let hits = format!("SELECT sum(hits)::int8 FROM pg_stat_get_backend_io({pid})");
    execute(&mut b, "SELECT 1");
    let before = int(&mut b, &hits);
    execute(&mut a, "BEGIN");
    execute(&mut a, "SELECT count(*) FROM t");
    execute(&mut a, "SELECT count(*) FROM t");
    execute(&mut b, "SELECT 1");
    let others = int(&mut b, &hits) - before;
    execute(&mut a, "COMMIT");
    let pid = int(&mut a, "SELECT pg_backend_pid()");
    let own = int(&mut a, &format!("SELECT sum(hits)::int8 FROM pg_stat_get_backend_io({pid})"));
    assert!(others < 500 && own > 2000, "other session {others}, scanning session {own}");
}

#[test]
fn pg_stat_io_tracks_vacuum_bulkwrite_temp_and_tablespace_rewrite() {
    let (_db, mut s) = crate::support::open_main();
    let s = &mut s;
    let sum = |s: &mut _, col: &str, cond: &str| {
        int(s, &format!("SELECT coalesce(sum({col}), 0)::int8 FROM pg_stat_io WHERE {cond}"))
    };

    // 1. Bulkwrite strategy: CTAS on a non-temp table extends in context='bulkwrite'.
    let bw_before = sum(s, "extends", "context = 'bulkwrite' AND object = 'relation'");
    let bw_bytes_before = sum(s, "extend_bytes", "context = 'bulkwrite' AND object = 'relation'");
    execute(s, "CREATE TABLE test_io_bw AS SELECT i FROM generate_series(1, 100) i");
    assert!(sum(s, "extends", "context = 'bulkwrite' AND object = 'relation'") > bw_before);
    assert!(sum(s, "extend_bytes", "context = 'bulkwrite' AND object = 'relation'") > bw_bytes_before);

    // 2. Vacuum strategy: VACUUM (FULL) beyond wal_skip_threshold marks pages cold;
    //    subsequent VACUUM reads them into the vacuum ring (reads + evictions + reuses).
    execute(s, "SET wal_skip_threshold = '1 kB'");
    let v_reads_before = sum(s, "reads", "context = 'vacuum'");
    let v_re_before = sum(s, "reuses", "context = 'vacuum'") + sum(s, "evictions", "context = 'vacuum'");
    execute(s, "CREATE TABLE test_io_vac(a int, b int) WITH (autovacuum_enabled = 'false')");
    execute(s, "INSERT INTO test_io_vac SELECT i, i FROM generate_series(1, 4500) i");
    execute(s, "VACUUM (FULL) test_io_vac");
    execute(s, "VACUUM (PARALLEL 0, BUFFER_USAGE_LIMIT 128) test_io_vac");
    assert!(sum(s, "reads", "context = 'vacuum'") > v_reads_before);
    assert!(
        sum(s, "reuses", "context = 'vacuum'") + sum(s, "evictions", "context = 'vacuum'") > v_re_before
    );
    execute(s, "RESET wal_skip_threshold");

    // 3. Temp buffers pressure: scanning a temp table larger than temp_buffers records reads & evictions.
    execute(s, "SET temp_buffers TO 100");
    execute(s, "CREATE TEMPORARY TABLE test_io_tmp(a int, b text)");
    execute(s, "INSERT INTO test_io_tmp SELECT generate_series(1, 5000), repeat('a', 200)");
    let t_reads_before = sum(s, "reads", "context = 'normal' AND object = 'temp relation'");
    let t_evict_before = sum(s, "evictions", "context = 'normal' AND object = 'temp relation'");
    execute(s, "SELECT count(*) FROM test_io_tmp");
    assert!(sum(s, "reads", "context = 'normal' AND object = 'temp relation'") > t_reads_before);
    assert!(sum(s, "evictions", "context = 'normal' AND object = 'temp relation'") > t_evict_before);

    // 4. Backend IO reflects the same context counters, and pg_stat_reset_shared('io') resets them.
    let pid = int(s, "SELECT pg_backend_pid()");
    let b_bw = int(
        s,
        &format!(
            "SELECT extends::int8 FROM pg_stat_get_backend_io({pid}) \
             WHERE object = 'relation' AND context = 'bulkwrite'"
        ),
    );
    let b_vac = int(
        s,
        &format!(
            "SELECT reads::int8 FROM pg_stat_get_backend_io({pid}) \
             WHERE object = 'relation' AND context = 'vacuum'"
        ),
    );
    assert!(b_bw > 0 && b_vac > 0, "backend bulkwrite={b_bw}, vacuum={b_vac}");

    execute(s, "SELECT pg_stat_reset_shared('io')");
    assert_eq!(sum(s, "extends", "context = 'bulkwrite' AND object = 'relation'"), 0);
    assert_eq!(sum(s, "reads", "context = 'vacuum'"), 0);
    assert_eq!(sum(s, "reads", "context = 'normal' AND object = 'temp relation'"), 0);
}
