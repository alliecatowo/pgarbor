//! Integration tests for Wave 9 Lane 9a performance optimizations:
//! - O(log N) range deletion on `DROP TABLE` / `delete_relation_data` (including sibling safety and
//!   explicit transaction rollback fallback).
//! - Single-row PK `UPDATE` fast path (`write_row_locked` with `known_header` + `lock_held`),
//!   key-changing fallback, and BEFORE trigger fallback under concurrent writers.

use std::sync::{Arc, Barrier};
use std::thread;

use crate::support::{execute, rows, seen, session};
use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_types::Datum;

#[test]
fn drop_and_recreate_bulk_table_preserves_sibling_and_rollback() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE keep_me(id int primary key, v text)");
    execute(&mut s, "INSERT INTO keep_me SELECT g, 'k' || g FROM generate_series(1, 200) g");
    execute(&mut s, "CREATE TABLE drop_me(id serial primary key, v text)");
    execute(&mut s, "INSERT INTO drop_me(v) SELECT 'row-' || g FROM generate_series(1, 5000) g");

    // Explicit transaction rollback must not leak bulk range deletion.
    execute(&mut s, "BEGIN");
    execute(&mut s, "DROP TABLE drop_me");
    execute(&mut s, "ROLLBACK");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM drop_me"), "5000");

    // Implicit autocommit DROP TABLE uses O(log N) range deletion and leaves sibling intact.
    execute(&mut s, "DROP TABLE drop_me");
    execute(&mut s, "CREATE TABLE drop_me(id serial primary key, v text)");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM drop_me"), "0");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM keep_me"), "200");
    execute(&mut s, "INSERT INTO drop_me(v) VALUES ('fresh')");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM drop_me"), "1");
}

#[test]
fn pk_update_fast_path_key_change_and_trigger_fallback_stay_exact() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("pk_upd.pga");
    let db = Arc::new(Database::open_or_create(&path, OpenOptions::default()).expect("db"));
    {
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE TABLE accounts(id int primary key, b int not null)");
        execute(&mut s, "INSERT INTO accounts SELECT g, 0 FROM generate_series(1, 64) g");
        // Key-changing update must fall back to ForUpdate cleanly.
        execute(&mut s, "UPDATE accounts SET id = 1001 WHERE id = 64");
        assert_eq!(
            rows(&mut s, "SELECT b FROM accounts WHERE id = 1001"),
            vec![vec![Datum::Int4(0)]]
        );
        execute(&mut s, "UPDATE accounts SET id = 64 WHERE id = 1001");
        // Table with BEFORE UPDATE trigger must stay accurate (disables lock_held/known_header shortcut).
        execute(&mut s, "CREATE TABLE trig_t(id int primary key, b int not null)");
        execute(&mut s, "INSERT INTO trig_t VALUES (1, 10)");
        execute(
            &mut s,
            "CREATE FUNCTION bump_b() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN NEW.b := NEW.b + 1; RETURN NEW; END $$",
        );
        execute(
            &mut s,
            "CREATE TRIGGER trg BEFORE UPDATE ON trig_t FOR EACH ROW EXECUTE FUNCTION bump_b()",
        );
        execute(&mut s, "UPDATE trig_t SET b = 20 WHERE id = 1");
        assert_eq!(seen(&mut s, "SELECT b FROM trig_t WHERE id = 1"), "21");
    }

    let threads = 4usize;
    let per_thread = 50usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for tid in 0..threads {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut s = db.session("main", SessionOptions::default()).expect("session");
            execute(&mut s, "SET synchronous_commit = off");
            barrier.wait();
            for i in 0..per_thread {
                let id = ((tid * 13 + i * 7) % 64) + 1;
                execute(&mut s, &format!("UPDATE accounts SET b = b + 1 WHERE id = {id}"));
            }
        }));
    }
    for h in handles {
        h.join().expect("join");
    }
    let mut s = session(&db, "main");
    assert_eq!(
        seen(&mut s, "SELECT sum(b) FROM accounts"),
        (threads * per_thread).to_string()
    );
}

#[test]
fn track_activities_off_clears_query_id_on_simple_cache_miss() {
    let db = Database::in_memory().expect("in-memory database");
    let mut s1 = session(&db, "main");
    let mut s2 = session(&db, "main");
    execute(&mut s1, "SET compute_query_id = on");
    execute(&mut s1, "SET track_activities = on");
    let q = "SELECT query_id IS NOT NULL AS qid_set FROM pg_stat_activity WHERE pid = pg_backend_pid()";
    assert_eq!(seen(&mut s1, q), "t");
    // Bump catalog version so `s1` misses the simple-plan cache on the next execution of `q`.
    execute(&mut s2, "CREATE TABLE bump_cat_ver(x int)");
    execute(&mut s1, "SET track_activities = off");
    assert_eq!(seen(&mut s1, q), "f");
}
