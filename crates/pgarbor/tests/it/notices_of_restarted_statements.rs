//! A statement that starts again because another session changed the catalog reports its notices once.
use crate::support::{execute, seen, session};
use pgarbor::Database;
use std::sync::mpsc::channel;

/// The messages of `sql` in a session that has run `setup`. It has to wait for another session, which commits
/// a catalog change then.
fn notices_after_a_wait(db: &Database, setup: &[&str], sql: &str) -> Vec<String> {
    let mut other = session(db, "main");
    let ((ready, is_ready), (go, may_go)) = (channel(), channel());
    std::thread::scope(|scope| {
        let waiting = scope.spawn(move || {
            let mut s = session(db, "main");
            setup.iter().for_each(|sql| execute(&mut s, sql));
            ready.send(()).expect("test thread");
            may_go.recv().expect("test thread");
            let out = s.simple_query(sql).expect("the statement that waited");
            out.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect::<Vec<_>>()
        });
        is_ready.recv().expect("setup");
        execute(&mut other, "BEGIN");
        // DDL that keeps the catalog lock alone: a `CREATE TABLE` runs beside another one, as in PostgreSQL.
        execute(&mut other, "CREATE VIEW made_meanwhile AS SELECT 1 AS a");
        go.send(()).expect("waiting session");
        let mut observer = session(db, "main");
        let started = std::time::Instant::now();
        while seen(&mut observer, "SELECT count(*) FROM pg_locks WHERE NOT granted") == "0" {
            if waiting.is_finished() || started.elapsed().as_secs() >= 30 {
                break; // It did not wait: the lock is released, so that the scope can end.
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let waited = !waiting.is_finished();
        execute(&mut other, "COMMIT");
        let messages = waiting.join().expect("waiting session");
        assert!(waited, "{sql} did not wait");
        messages
    })
}

#[test]
fn vacuum_warns_once() {
    let db = Database::in_memory().unwrap();
    let setup = [
        "CREATE TEMPORARY TABLE tmp (a int PRIMARY KEY)",
        "CREATE INDEX tmp_idx1 ON tmp (a)",
        "INSERT INTO tmp SELECT generate_series(1, 1000)",
    ];
    let warned = notices_after_a_wait(&db, &setup, "VACUUM (PARALLEL 1) tmp");
    assert_eq!(warned, ["disabling parallel option of vacuum on \"tmp\" --- cannot vacuum temporary tables in parallel"]);
}

#[test]
fn a_postponed_trigger_reports_once() {
    let db = Database::in_memory().unwrap();
    let setup = [
        "CREATE TABLE t(a int)",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'fired'; CREATE TABLE by_trigger(); \
         RETURN NULL; END $$",
        "CREATE CONSTRAINT TRIGGER late AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION f()",
        "BEGIN",
        "INSERT INTO t VALUES (1)",
    ];
    assert_eq!(notices_after_a_wait(&db, &setup, "COMMIT"), ["fired"]);
    assert_eq!(seen(&mut session(&db, "main"), "SELECT count(*) FROM pg_class WHERE relname = 'by_trigger'"), "1");
}
