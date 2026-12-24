//! Two-session SERIALIZABLE (SSI) contract.
use pgarbor::{Database, Datum, Session, SessionOptions, StatementResult};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

fn pair(setup: &str) -> (Database, Session, Session) {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let b = db.session("main", SessionOptions::default()).expect("session b");
    a.simple_query(setup).expect("setup");
    (db, a, b)
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn state(s: &mut Session, sql: &str) -> Option<String> {
    s.simple_query(sql).err().map(|e| e.sqlstate.code().to_string())
}

const DOCTORS: &str = "CREATE TABLE doctors(id int primary key, on_call bool); INSERT INTO doctors VALUES(1,true),(2,true)";
const BEGIN: &str = "BEGIN ISOLATION LEVEL SERIALIZABLE";

#[test]
fn write_skew_aborts_second_committer() {
    let (_db, mut a, mut b) = pair(DOCTORS);
    run(&mut a, BEGIN);
    run(&mut b, BEGIN);
    run(&mut a, "SELECT count(*) FROM doctors WHERE on_call");
    run(&mut b, "SELECT count(*) FROM doctors WHERE on_call");
    run(&mut a, "UPDATE doctors SET on_call=false WHERE id=1");
    run(&mut b, "UPDATE doctors SET on_call=false WHERE id=2");
    run(&mut a, "COMMIT");
    assert_eq!(state(&mut b, "COMMIT").as_deref(), Some("40001"));
}

#[test]
fn write_after_concurrent_commit_fails_at_the_statement() {
    let (_db, mut a, mut b) = pair(DOCTORS);
    run(&mut a, BEGIN);
    run(&mut b, BEGIN);
    run(&mut a, "SELECT count(*) FROM doctors WHERE on_call");
    run(&mut b, "SELECT count(*) FROM doctors WHERE on_call");
    run(&mut a, "UPDATE doctors SET on_call=false WHERE id=1");
    run(&mut a, "COMMIT");
    assert_eq!(state(&mut b, "UPDATE doctors SET on_call=false WHERE id=2").as_deref(), Some("40001"));
    assert_eq!(state(&mut b, "SELECT 1").as_deref(), Some("25P02"));
    run(&mut b, "ROLLBACK");
}

#[test]
fn predicate_insert_skew_aborts_one() {
    let (_db, mut a, mut b) = pair("CREATE TABLE mytab(class int, value int); INSERT INTO mytab VALUES(1,10),(2,100)");
    run(&mut a, BEGIN);
    run(&mut b, BEGIN);
    run(&mut a, "INSERT INTO mytab SELECT 2, sum(value) FROM mytab WHERE class=1");
    run(&mut b, "INSERT INTO mytab SELECT 1, sum(value) FROM mytab WHERE class=2");
    run(&mut a, "COMMIT");
    assert_eq!(state(&mut b, "COMMIT").as_deref(), Some("40001"));
}

#[test]
fn disjoint_primary_key_access_commits_both() {
    let (_db, mut a, mut b) = pair(DOCTORS);
    run(&mut a, BEGIN);
    run(&mut b, BEGIN);
    run(&mut a, "SELECT * FROM doctors WHERE id=1");
    run(&mut b, "SELECT * FROM doctors WHERE id=2");
    run(&mut a, "UPDATE doctors SET on_call=false WHERE id=1");
    run(&mut b, "UPDATE doctors SET on_call=false WHERE id=2");
    run(&mut a, "INSERT INTO doctors VALUES(3,true)");
    run(&mut b, "INSERT INTO doctors VALUES(4,true)");
    run(&mut a, "COMMIT");
    run(&mut b, "COMMIT");
}

/// Catalog accesses are not predicate-locked. Only one transaction runs DDL here: DDL on a branch
/// is serialized by the catalog lock (KNOWN_GAPS.md).
#[test]
fn unrelated_ddl_is_not_a_conflict() {
    let (_db, mut a, mut b) = pair("CREATE TABLE other(v int)");
    run(&mut a, BEGIN);
    run(&mut b, BEGIN);
    run(&mut a, "CREATE TABLE left_side(v int)");
    run(&mut b, "SELECT v FROM other");
    run(&mut b, "INSERT INTO other VALUES (1)");
    run(&mut a, "INSERT INTO left_side VALUES (1)");
    run(&mut a, "COMMIT");
    run(&mut b, "COMMIT");
}

/// PostgreSQL's documented read-only anomaly (README-SSI): the report sees the closed batch but not
/// the receipt that is about to be added to it, so the receipt writer must fail.
#[test]
fn read_only_anomaly_aborts_pivot() {
    let (db, mut receipt, mut close) = pair("CREATE TABLE control(batch int); INSERT INTO control VALUES(1); CREATE TABLE receipt(batch int, amount int)");
    let mut report = db.session("main", SessionOptions::default()).expect("session c");
    run(&mut receipt, BEGIN);
    run(&mut receipt, "SELECT batch FROM control");
    run(&mut close, BEGIN);
    run(&mut close, "UPDATE control SET batch=2");
    run(&mut close, "COMMIT");
    run(&mut report, "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY");
    run(&mut report, "SELECT batch FROM control");
    run(&mut report, "SELECT * FROM receipt WHERE batch=1");
    run(&mut report, "COMMIT");
    let failed = state(&mut receipt, "INSERT INTO receipt VALUES(1,4)")
        .or_else(|| state(&mut receipt, "COMMIT"));
    assert_eq!(failed.as_deref(), Some("40001"));
}

#[test]
fn rollback_and_dropped_session_release_reads() {
    for drop_it in [false, true] {
        let (_db, mut a, mut b) = pair(DOCTORS);
        run(&mut a, BEGIN);
        run(&mut b, BEGIN);
        run(&mut a, "SELECT count(*) FROM doctors WHERE on_call");
        run(&mut b, "SELECT count(*) FROM doctors WHERE on_call");
        run(&mut a, "UPDATE doctors SET on_call=false WHERE id=1");
        run(&mut b, "UPDATE doctors SET on_call=false WHERE id=2");
        if drop_it {
            drop(a);
        } else {
            run(&mut a, "ROLLBACK");
        }
        run(&mut b, "COMMIT");
    }
}

/// A snapshot taken by a statement that reads no table must still pin concurrent SSI history.
#[test]
fn conflict_history_outlives_many_commits_after_an_early_snapshot() {
    let (db, mut a, mut b) = pair("CREATE TABLE x(v int); CREATE TABLE y(v int); CREATE TABLE z(v int); INSERT INTO x VALUES(0); INSERT INTO y VALUES(0)");
    run(&mut a, BEGIN);
    run(&mut a, "SELECT 1");
    run(&mut b, BEGIN);
    run(&mut b, "SELECT v FROM y");
    run(&mut b, "UPDATE x SET v=1");
    run(&mut b, "COMMIT");
    let mut other = db.session("main", SessionOptions::default()).expect("session c");
    for _ in 0..100 {
        run(&mut other, BEGIN);
        run(&mut other, "SELECT v FROM z");
        run(&mut other, "COMMIT");
    }
    let failed = state(&mut a, "SELECT v FROM x")
        .or_else(|| state(&mut a, "UPDATE y SET v=1"))
        .or_else(|| state(&mut a, "COMMIT"));
    assert_eq!(failed.as_deref(), Some("40001"));
}

const DEFERRED: &str = "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE";

fn sum(s: &mut Session) -> i64 {
    let out = s.simple_query("SELECT sum(v) FROM t").expect("sum");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => match rows[0][0] {
            Datum::Int8(v) => v,
            ref d => panic!("{d:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// A session is not `Send`: the reader opens its own on its thread.
fn deferred_sum(db: &Arc<Database>) -> Receiver<i64> {
    let (ready, started) = channel();
    let (tx, rx) = channel();
    let thread_db = Arc::clone(db);
    std::thread::spawn(move || {
        let mut s = thread_db.session("main", SessionOptions::default()).expect("reader");
        run(&mut s, DEFERRED);
        ready.send(s.pid()).expect("reader pid");
        let v = sum(&mut s);
        run(&mut s, "COMMIT");
        tx.send(v).expect("send");
    });
    let pid = started.recv_timeout(Duration::from_secs(30)).expect("reader started");
    let reader = db.engine().sessions().all().into_iter().find(|s| s.id.0 == pid).expect("reader session");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if reader.activity().wait.is_some_and(|w| w.event == "SafeSnapshot") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "reader did not wait for a safe snapshot");
        std::thread::sleep(Duration::from_millis(1));
    }
    rx
}

const T: &str = "CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES(1,1),(2,2)";

#[test]
fn deferrable_waits_for_concurrent_writers() {
    let (db, mut a, _b) = pair(T);
    let db = Arc::new(db);
    run(&mut a, BEGIN);
    run(&mut a, "UPDATE t SET v=10 WHERE id=1");
    let rx = deferred_sum(&db);
    assert!(rx.try_recv().is_err(), "must wait");
    run(&mut a, "COMMIT");
    // The first snapshot was safe, so the writer's later commit stays invisible.
    assert_eq!(rx.recv_timeout(Duration::from_secs(30)).expect("woken"), 3);
}

#[test]
fn deferrable_retries_an_unsafe_snapshot() {
    let (db, mut pivot, mut first) = pair(T);
    let db = Arc::new(db);
    run(&mut pivot, BEGIN);
    run(&mut pivot, "SELECT v FROM t WHERE id=1");
    run(&mut first, BEGIN);
    run(&mut first, "UPDATE t SET v=10 WHERE id=1");
    run(&mut first, "COMMIT");
    let rx = deferred_sum(&db);
    assert!(rx.try_recv().is_err(), "must wait");
    run(&mut pivot, "UPDATE t SET v=20 WHERE id=2");
    run(&mut pivot, "COMMIT");
    assert_eq!(rx.recv_timeout(Duration::from_secs(30)).expect("woken"), 30);
}

#[test]
fn deferrable_wait_is_cancelled_by_statement_timeout() {
    let (_db, mut a, mut b) = pair(T);
    run(&mut a, BEGIN);
    run(&mut a, "UPDATE t SET v=10 WHERE id=1");
    run(&mut b, "SET statement_timeout = 100");
    run(&mut b, DEFERRED);
    assert_eq!(state(&mut b, "SELECT sum(v) FROM t").as_deref(), Some("57014"));
    run(&mut b, "ROLLBACK");
    run(&mut a, "COMMIT");
}

/// PostgreSQL locks the heap page of a row that an index-only scan returns without a visit.
#[test]
fn an_index_only_scan_reads_the_row() {
    let (_db, mut a, mut b) = pair(DOCTORS);
    run(&mut a, "VACUUM ANALYZE doctors");
    for s in [&mut a, &mut b] {
        run(s, "SET enable_seqscan = off; SET enable_bitmapscan = off");
        let shown = s.simple_query("EXPLAIN (COSTS OFF) SELECT id FROM doctors WHERE id = 1").expect("explain");
        assert!(format!("{shown:?}").contains("Index Only Scan"), "{shown:?}");
        run(s, BEGIN);
    }
    run(&mut a, "SELECT id FROM doctors WHERE id = 1");
    run(&mut b, "SELECT id FROM doctors WHERE id = 2");
    run(&mut a, "UPDATE doctors SET on_call = false WHERE id = 2");
    run(&mut b, "UPDATE doctors SET on_call = false WHERE id = 1");
    run(&mut a, "COMMIT");
    assert_eq!(state(&mut b, "COMMIT").as_deref(), Some("40001"));
}

/// PostgreSQL's spec `multiple-row-versions`, cut down: the third transaction replaces a version the
/// first one never read, so it is not a pivot and commits.
#[test]
fn replacing_an_unseen_version_is_no_conflict_with_its_reader() {
    let (db, mut a, mut b) = pair("CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES(1,0),(2,0)");
    let mut c = db.session("main", SessionOptions::default()).expect("session c");
    let mut d = db.session("main", SessionOptions::default()).expect("session d");
    run(&mut a, BEGIN);
    run(&mut a, "SELECT * FROM t WHERE id=1");
    run(&mut b, BEGIN);
    run(&mut b, "UPDATE t SET v=1 WHERE id=1");
    run(&mut b, "COMMIT");
    run(&mut c, BEGIN);
    run(&mut c, "UPDATE t SET v=2 WHERE id=1");
    run(&mut c, "SELECT * FROM t WHERE id=2");
    run(&mut d, BEGIN);
    run(&mut d, "UPDATE t SET v=3 WHERE id=2");
    run(&mut d, "COMMIT");
    run(&mut c, "COMMIT");
}

/// An index-only scan of a GiST index reads every entry here; only what its conditions find counts as read.
#[test]
fn an_index_only_scan_of_gist_reads_what_it_finds() {
    let (_db, mut a, mut b) = pair(
        "CREATE TABLE pts(p point); CREATE INDEX pts_p ON pts USING gist(p); \
         INSERT INTO pts SELECT point(g*10, g*10) FROM generate_series(1, 200) g",
    );
    for s in [&mut a, &mut b] {
        run(s, "SET enable_seqscan = off; SET enable_bitmapscan = off");
        run(s, BEGIN);
    }
    run(&mut a, "SELECT sum(p[0]) FROM pts WHERE p >> point(1500, 1500)");
    run(&mut a, "INSERT INTO pts VALUES (point(3000, 3000))");
    run(&mut b, "SELECT sum(p[0]) FROM pts WHERE p << point(100, 100)");
    run(&mut a, "COMMIT");
    run(&mut b, "INSERT INTO pts VALUES (point(50, 50))");
    run(&mut b, "COMMIT");
}

/// Counting `Heap Fetches` reads no row of a table unchanged since VACUUM: two index-only point lookups
/// conflict with no update of a row neither of them read. PostgreSQL 18.6 commits both.
#[test]
fn explain_analyze_of_an_index_only_scan_reads_only_its_row() {
    let (_db, mut a, mut b) = pair(
        "CREATE TABLE s(id int primary key, v int);
         INSERT INTO s SELECT g, g FROM generate_series(1, 20000) g",
    );
    run(&mut a, "VACUUM ANALYZE s");
    for s in [&mut a, &mut b] {
        run(s, "SET enable_seqscan = off");
        run(s, "SET enable_bitmapscan = off");
        run(s, BEGIN);
    }
    for (s, id) in [(&mut a, 1), (&mut b, 20000)] {
        let sql = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) SELECT id FROM s WHERE id = {id}");
        let results = s.simple_query(&sql).expect("explain");
        let Some(StatementResult::Rows { rows, .. }) = results.last().map(|o| &o.result) else { panic!("no plan") };
        assert!(rows.iter().any(|r| r[0] == Datum::Text("  Heap Fetches: 0".into())), "{rows:?}");
    }
    run(&mut a, "UPDATE s SET v = 0 WHERE id = 7000");
    run(&mut b, "UPDATE s SET v = 0 WHERE id = 14000");
    run(&mut a, "COMMIT");
    run(&mut b, "COMMIT");
}
