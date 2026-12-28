//! Wave 19 (`#186`): stress tests for non-blocking `CREATE INDEX CONCURRENTLY`,
//! `CREATE UNIQUE INDEX CONCURRENTLY`, and `REINDEX INDEX CONCURRENTLY` under concurrent
//! INSERT/UPDATE/DELETE writers.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor::{Database, Session};
use pgarbor_types::Datum;

use crate::support::{execute, rows, session, text_rows_space as text};

fn index_flags(s: &mut Session, table: &str, index: &str) -> String {
    let sql = format!(
        "SELECT indisready || ' ' || indisvalid FROM pg_index JOIN pg_class ON oid = indexrelid \
         WHERE indrelid = '{table}'::regclass AND relname = '{index}'"
    );
    text(s, &sql).into_iter().next().unwrap_or_default()
}

fn assert_index_matches_seqscan(s: &mut Session, table: &str, index: &str, key: &str) {
    let all = format!("SELECT id, k, v FROM {table} WHERE {key} >= -1000000 ORDER BY {key}, id");
    let run = |s: &mut Session, idx_on: &str, seq_on: &str| {
        execute(s, "SET enable_bitmapscan = off");
        execute(s, &format!("SET enable_seqscan = {seq_on}"));
        execute(s, "SET enable_sort = on");
        execute(s, &format!("SET enable_indexscan = {idx_on}"));
        let plan = text(s, &format!("EXPLAIN (COSTS OFF) {all}")).join("\n");
        let got = rows(s, &all);
        (plan, got)
    };
    let (idx_plan, from_idx) = run(s, "on", "off");
    assert!(
        idx_plan.contains(&format!("using {index} on {table}")),
        "expected index scan using {index}, got:\n{idx_plan}"
    );
    let (seq_plan, from_seq) = run(s, "off", "on");
    assert!(
        seq_plan.contains(&format!("Seq Scan on {table}")),
        "expected seq scan on {table}, got:\n{seq_plan}"
    );
    assert_eq!(from_idx.len(), from_seq.len(), "row count mismatch between index and seq scan");
    assert_eq!(from_idx, from_seq, "row content mismatch between index and seq scan");
    // Also verify zero duplicate `id` values from scanning the index alone.
    let ids_sql = format!("SELECT id FROM {table} WHERE {key} >= -1000000 ORDER BY {key}, id");
    execute(s, "SET enable_seqscan = off");
    execute(s, "SET enable_indexscan = on");
    let mut ids: Vec<i32> = rows(s, &ids_sql)
        .into_iter()
        .map(|r| match r.as_slice() {
            [Datum::Int4(id)] => *id,
            other => panic!("unexpected id datum: {other:?}"),
        })
        .collect();
    let total = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), total, "duplicate entries found in index scan of {index}");
}

#[test]
fn cic_5000_rows_nonblocking_under_two_concurrent_writers() {
    let db = Database::in_memory().expect("create db");
    let mut setup = session(&db, "main");
    execute(&mut setup, "CREATE TABLE cic_t (id int primary key, k int, v text)");
    execute(
        &mut setup,
        "INSERT INTO cic_t SELECT i, (i * 37) % 1000, 'init-' || i FROM generate_series(1, 5000) i",
    );

    let stop = Arc::new(AtomicBool::new(false));
    let ops_done = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
    let build_done = Arc::new(AtomicBool::new(false));
    let max_stall_ms = Arc::new(AtomicUsize::new(0));

    std::thread::scope(|scope| {
        let mut writers = Vec::with_capacity(2);
        for (wid, counter) in ops_done.iter().enumerate() {
            let db_ref = &db;
            let stop_ref = Arc::clone(&stop);
            let done_ref = Arc::clone(counter);
            let stall_ref = Arc::clone(&max_stall_ms);
            writers.push(scope.spawn(move || {
                let mut s = session(db_ref, "main");
                let mut iter = 0usize;
                let base_id = 100_000 + (wid as i32) * 100_000;
                while !stop_ref.load(Ordering::Relaxed) {
                    let t0 = Instant::now();
                    let new_id = base_id + iter as i32;
                    let target_id = 1 + ((wid * 2500 + iter * 13) % 5000) as i32;
                    let new_k = ((iter * 17 + wid * 31) % 2000) as i32;
                    match iter % 3 {
                        0 => execute(
                            &mut s,
                            &format!("INSERT INTO cic_t VALUES ({new_id}, {new_k}, 'w{wid}-{iter}')"),
                        ),
                        1 => execute(
                            &mut s,
                            &format!("UPDATE cic_t SET k = {new_k}, v = 'u{wid}-{iter}' WHERE id = {target_id}"),
                        ),
                        _ => {
                            if iter >= 3 {
                                let del_id = base_id + (iter - 3) as i32;
                                execute(&mut s, &format!("DELETE FROM cic_t WHERE id = {del_id}"));
                            } else {
                                execute(
                                    &mut s,
                                    &format!("UPDATE cic_t SET k = {new_k} WHERE id = {target_id}"),
                                );
                            }
                        }
                    }
                    let elapsed_ms = t0.elapsed().as_millis() as usize;
                    let _ = stall_ref.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        (elapsed_ms > cur).then_some(elapsed_ms)
                    });
                    done_ref.fetch_add(1, Ordering::Relaxed);
                    iter += 1;
                }
            }));
        }

        // Wait until both writers are actively running before kicking off CIC.
        let wait_start = Instant::now();
        while ops_done[0].load(Ordering::Relaxed) < 10 || ops_done[1].load(Ordering::Relaxed) < 10 {
            assert!(wait_start.elapsed() < Duration::from_secs(10), "writers failed to start");
            std::thread::sleep(Duration::from_millis(2));
        }

        let before_w0 = ops_done[0].load(Ordering::Relaxed);
        let before_w1 = ops_done[1].load(Ordering::Relaxed);

        let build_t0 = Instant::now();
        let mut builder = session(&db, "main");
        execute(&mut builder, "SET statement_timeout = '60s'");
        let res = builder.simple_query("CREATE INDEX CONCURRENTLY cic_t_k ON cic_t (k)");
        let build_elapsed = build_t0.elapsed();
        build_done.store(true, Ordering::Relaxed);

        let after_w0 = ops_done[0].load(Ordering::Relaxed);
        let after_w1 = ops_done[1].load(Ordering::Relaxed);

        // Give writers a couple more iterations after CIC completes, then stop them.
        std::thread::sleep(Duration::from_millis(15));
        stop.store(true, Ordering::Relaxed);
        for h in writers {
            h.join().expect("writer thread panicked");
        }

        res.expect("CREATE INDEX CONCURRENTLY failed");
        let w0_during = after_w0.saturating_sub(before_w0);
        let w1_during = after_w1.saturating_sub(before_w1);
        assert!(
            w0_during > 0 && w1_during > 0,
            "writers made no progress during CIC ({build_elapsed:?}): w0={w0_during}, w1={w1_during}"
        );
    });

    assert_eq!(index_flags(&mut setup, "cic_t", "cic_t_k"), "true true");
    assert_index_matches_seqscan(&mut setup, "cic_t", "cic_t_k", "k");
}

#[test]
fn unique_cic_rejects_concurrent_duplicate_leaving_invalid_index() {
    let db = Database::in_memory().expect("create db");
    let mut gate = session(&db, "main");
    let mut writer = session(&db, "main");
    execute(
        &mut writer,
        "CREATE FUNCTION w19_gate(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS \
         'BEGIN PERFORM pg_advisory_xact_lock_shared(19186); RETURN $1; END'",
    );
    execute(&mut writer, "CREATE TABLE ucic_t (id int primary key, k int, v text)");
    execute(&mut writer, "INSERT INTO ucic_t SELECT i, i, 'init' FROM generate_series(1, 500) i");
    execute(&mut gate, "SELECT pg_advisory_lock(19186)");

    let res = std::thread::scope(|scope| {
        let builder = scope.spawn(|| {
            let mut s = session(&db, "main");
            execute(&mut s, "SET statement_timeout = '60s'");
            s.simple_query("CREATE UNIQUE INDEX CONCURRENTLY ucic_t_k ON ucic_t (w19_gate(k))")
        });

        let wait_start = Instant::now();
        while rows(&mut gate, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted")
            != [[Datum::Int8(1)]]
        {
            assert!(wait_start.elapsed() < Duration::from_secs(20), "CIC never hit advisory gate");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Introduce a duplicate while CIC is mid-build (index is not yet ready).
        execute(&mut writer, "INSERT INTO ucic_t VALUES (9999, 42, 'dup')");
        assert_eq!(index_flags(&mut writer, "ucic_t", "ucic_t_k"), "false false");

        execute(&mut gate, "SELECT pg_advisory_unlock(19186)");
        builder.join().expect("builder thread panicked")
    });

    let err = res.expect_err("expected unique violation from concurrent duplicate");
    assert_eq!(err.sqlstate.code(), "23505");
    assert_eq!(index_flags(&mut writer, "ucic_t", "ucic_t_k"), "true false");

    // Once duplicate is removed, REINDEX INDEX CONCURRENTLY repairs the index.
    execute(&mut writer, "DELETE FROM ucic_t WHERE id = 9999");
    execute(&mut writer, "REINDEX INDEX CONCURRENTLY ucic_t_k");
    assert_eq!(index_flags(&mut writer, "ucic_t", "ucic_t_k"), "true true");
    assert_index_matches_seqscan(&mut writer, "ucic_t", "ucic_t_k", "w19_gate(k)");
}

#[test]
fn reindex_index_concurrently_under_concurrent_writes() {
    let db = Database::in_memory().expect("create db");
    let mut setup = session(&db, "main");
    execute(&mut setup, "CREATE TABLE ric_t (id int primary key, k int, v text)");
    execute(
        &mut setup,
        "INSERT INTO ric_t SELECT i, (i * 29) % 1000, 'init-' || i FROM generate_series(1, 5000) i",
    );
    execute(&mut setup, "CREATE INDEX ric_t_k ON ric_t (k)");

    let stop = Arc::new(AtomicBool::new(false));
    let ops_done = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];

    std::thread::scope(|scope| {
        let mut writers = Vec::with_capacity(2);
        for (wid, counter) in ops_done.iter().enumerate() {
            let db_ref = &db;
            let stop_ref = Arc::clone(&stop);
            let done_ref = Arc::clone(counter);
            writers.push(scope.spawn(move || {
                let mut s = session(db_ref, "main");
                let mut iter = 0usize;
                let base_id = 200_000 + (wid as i32) * 100_000;
                while !stop_ref.load(Ordering::Relaxed) {
                    let new_id = base_id + iter as i32;
                    let target_id = 1 + ((wid * 2500 + iter * 19) % 5000) as i32;
                    let new_k = ((iter * 23 + wid * 41) % 2000) as i32;
                    match iter % 3 {
                        0 => execute(
                            &mut s,
                            &format!("INSERT INTO ric_t VALUES ({new_id}, {new_k}, 'r{wid}-{iter}')"),
                        ),
                        1 => execute(
                            &mut s,
                            &format!("UPDATE ric_t SET k = {new_k}, v = 'ru{wid}-{iter}' WHERE id = {target_id}"),
                        ),
                        _ => {
                            if iter >= 3 {
                                let del_id = base_id + (iter - 3) as i32;
                                execute(&mut s, &format!("DELETE FROM ric_t WHERE id = {del_id}"));
                            } else {
                                execute(
                                    &mut s,
                                    &format!("UPDATE ric_t SET k = {new_k} WHERE id = {target_id}"),
                                );
                            }
                        }
                    }
                    done_ref.fetch_add(1, Ordering::Relaxed);
                    iter += 1;
                }
            }));
        }

        let wait_start = Instant::now();
        while ops_done[0].load(Ordering::Relaxed) < 10 || ops_done[1].load(Ordering::Relaxed) < 10 {
            assert!(wait_start.elapsed() < Duration::from_secs(10), "writers failed to start");
            std::thread::sleep(Duration::from_millis(2));
        }

        let before_w0 = ops_done[0].load(Ordering::Relaxed);
        let before_w1 = ops_done[1].load(Ordering::Relaxed);

        let mut reindexer = session(&db, "main");
        execute(&mut reindexer, "SET statement_timeout = '60s'");
        let res = reindexer.simple_query("REINDEX INDEX CONCURRENTLY ric_t_k");

        let after_w0 = ops_done[0].load(Ordering::Relaxed);
        let after_w1 = ops_done[1].load(Ordering::Relaxed);

        stop.store(true, Ordering::Relaxed);
        for h in writers {
            h.join().expect("writer thread panicked");
        }

        res.expect("REINDEX INDEX CONCURRENTLY failed");
        assert!(
            after_w0 > before_w0 && after_w1 > before_w1,
            "writers made no progress during REINDEX CONCURRENTLY: w0={}, w1={}",
            after_w0 - before_w0,
            after_w1 - before_w1
        );
    });

    assert_eq!(index_flags(&mut setup, "ric_t", "ric_t_k"), "true true");
    assert_index_matches_seqscan(&mut setup, "ric_t", "ric_t_k", "k");
}
