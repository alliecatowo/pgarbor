//! SERIALIZABLE: the row that `INSERT ... ON CONFLICT` conflicts with counts as read, even when nothing is
//! written. The outcomes are those of PostgreSQL 18.7 (isolation spec `insert-conflict-serializable`);
//! 18.6 commits both transactions.
use pgarbor::{Database, SessionOptions};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Duration;

/// Session 1 writes `ioc_b` after `insert`, session 2 reads `ioc_b` and writes the conflicting row. Returns
/// the SQLSTATE of the write or commit of session 2.
fn outcome(setup: &str, insert: &str) -> Option<String> {
    let db = Arc::new(Database::in_memory().expect("database"));
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    a.simple_query(setup).expect("setup");
    a.simple_query("CREATE TABLE ioc_b(key int PRIMARY KEY, val int)").expect("ioc_b");
    a.simple_query("BEGIN ISOLATION LEVEL SERIALIZABLE").expect("begin");
    a.simple_query(insert).expect("insert");
    let (read, has_read) = channel();
    let (updated, is_updated) = channel();
    let (go, may_commit) = channel::<()>();
    let (done, result) = channel();
    let other = Arc::clone(&db);
    std::thread::spawn(move || {
        let mut b = other.session("main", SessionOptions::default()).expect("session b");
        b.simple_query("BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT count(*) FROM ioc_b").expect("read");
        read.send(()).expect("send");
        // DO NOTHING returns at once; DO UPDATE waits for the row lock until session 1 ends.
        let update = b.simple_query("UPDATE ioc_a SET val = 1 WHERE key = 1");
        updated.send(()).expect("send");
        // Session 2 commits after session 1 has written and committed, in the order of the 18.7 isolation spec.
        may_commit.recv().expect("go");
        let failed = update.and_then(|_| b.simple_query("COMMIT"));
        done.send(failed.err().map(|e| e.sqlstate.code().to_string())).expect("send");
    });
    has_read.recv_timeout(Duration::from_secs(30)).expect("session b read");
    let returned_early = is_updated.recv_timeout(Duration::from_secs(2)).is_ok();
    a.simple_query("INSERT INTO ioc_b VALUES (1, 10)").expect("write");
    a.simple_query("COMMIT").expect("commit");
    if !returned_early {
        is_updated.recv_timeout(Duration::from_secs(30)).expect("session b updated");
    }
    go.send(()).expect("go");
    result.recv_timeout(Duration::from_secs(30)).expect("session b ended")
}

#[test]
fn the_conflicting_row_is_read() {
    let plain = "CREATE TABLE ioc_a(key int PRIMARY KEY, val int); INSERT INTO ioc_a VALUES (1, 0)";
    let partitioned = "CREATE TABLE ioc_a(key int PRIMARY KEY, val int) PARTITION BY RANGE (key); \
        CREATE TABLE ioc_a1 PARTITION OF ioc_a FOR VALUES FROM (0) TO (10); INSERT INTO ioc_a VALUES (1, 0)";
    let view = format!("{plain}; CREATE VIEW v AS SELECT * FROM ioc_a");
    for (setup, target) in [(plain, "ioc_a"), (partitioned, "ioc_a"), (view.as_str(), "v")] {
        for action in ["DO NOTHING", "DO UPDATE SET val = 99 WHERE x.val > 100"] {
            let insert = format!("INSERT INTO {target} AS x VALUES (1, 99) ON CONFLICT (key) {action}");
            assert_eq!(outcome(setup, &insert).as_deref(), Some("40001"), "{insert}");
        }
    }
}

/// PostgreSQL 18.7: removing temporary objects at session exit never waits for a safe snapshot, whatever the
/// session made the default of its transactions. 18.6 waits for the serializable transaction to end.
#[test]
fn session_exit_drops_temporary_tables_without_waiting() {
    let db = Arc::new(Database::in_memory().expect("database"));
    let mut holder = db.session("main", SessionOptions::default()).expect("holder");
    let (ready, is_ready) = channel();
    let (go, gone) = channel::<()>();
    let (done, ended) = channel();
    let other = Arc::clone(&db);
    std::thread::spawn(move || {
        let mut s = other.session("main", SessionOptions::default()).expect("session");
        s.simple_query(
            "CREATE TEMP TABLE pg187_exit(a int); SET default_transaction_isolation = 'serializable'; \
             SET default_transaction_read_only = on; SET default_transaction_deferrable = on",
        )
        .expect("setup");
        ready.send(()).expect("send");
        gone.recv().expect("go");
        drop(s);
        done.send(()).expect("send");
    });
    is_ready.recv_timeout(Duration::from_secs(30)).expect("ready");
    holder.simple_query("BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT count(*) FROM pg_class").expect("hold");
    go.send(()).expect("send");
    ended.recv_timeout(Duration::from_secs(30)).expect("the session ended while the holder was open");
    holder.simple_query("COMMIT").expect("commit");
    // The name is gone from the catalog, not only invisible.
    holder
        .simple_query("DO $$ BEGIN ASSERT NOT EXISTS (SELECT FROM pg_class WHERE relname = 'pg187_exit'); END $$")
        .expect("dropped");
}
