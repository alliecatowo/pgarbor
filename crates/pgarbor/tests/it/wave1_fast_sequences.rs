//! Fast deferred sequence ceiling persistence (issue #138).
use pgarbor::{Database, OpenOptions, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;
use std::time::{SystemTime, UNIX_EPOCH};

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let out = s
        .simple_query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows for {sql}: {other:?}"),
    }
}

fn exec(s: &mut Session, sql: &str) {
    s.simple_query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

fn temp_db_path(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("pgarbor-fast-seq-{label}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("db.pga");
    (dir, path)
}

#[test]
fn bulk_serial_insert_uses_single_commit_and_matches_pg18_log_cnt() {
    let (dir, path) = temp_db_path("bulk");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    exec(&mut s, "CREATE TABLE t (id serial, x int)");

    let before = db.engine().container().commit_seq().0;
    let started = std::time::Instant::now();
    exec(&mut s, "INSERT INTO t(x) SELECT g FROM generate_series(1, 50000) g");
    let elapsed = started.elapsed();
    let after = db.engine().container().commit_seq().0;

    assert_eq!(after - before, 1, "50k-row serial INSERT should commit once (elapsed: {elapsed:?})");
    assert_eq!(
        rows(&mut s, "SELECT last_value, log_cnt, is_called FROM t_id_seq"),
        vec![vec![Datum::Int8(50_000), Datum::Int8(28), Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*), min(id), max(id) FROM t"),
        vec![vec![Datum::Int8(50_000), Datum::Int4(1), Datum::Int4(50_000)]]
    );

    // Crash reopen (drop without close()) skips past the flushed ceiling (50000 + 28 = 50028).
    drop(s);
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(
        rows(&mut s, "SELECT nextval('t_id_seq')"),
        vec![vec![Datum::Int8(50_029)]]
    );
    db.close().expect("close");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standalone_nextval_crash_reopen_never_duplicates() {
    let (dir, path) = temp_db_path("standalone");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    exec(&mut s, "CREATE SEQUENCE s");
    for want in 1..=3 {
        assert_eq!(rows(&mut s, "SELECT nextval('s')"), vec![vec![Datum::Int8(want)]]);
    }
    drop(s);
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(rows(&mut s, "SELECT nextval('s')"), vec![vec![Datum::Int8(34)]]);
    db.close().expect("close");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn setval_restart_and_drop_interplay() {
    let (dir, path) = temp_db_path("interplay");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    exec(&mut s, "CREATE SEQUENCE s1");
    exec(&mut s, "CREATE SEQUENCE s2");
    exec(&mut s, "CREATE SEQUENCE s3");

    // setval on s2 flushes s1's pending ceiling from an uncommitted transaction.
    exec(&mut s, "BEGIN");
    assert_eq!(rows(&mut s, "SELECT nextval('s1')"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT setval('s2', 100)"), vec![vec![Datum::Int8(100)]]);
    exec(&mut s, "ROLLBACK");

    // RESTART and DROP in the same txn as nextval override pending ceilings.
    exec(&mut s, "BEGIN");
    assert_eq!(rows(&mut s, "SELECT nextval('s1')"), vec![vec![Datum::Int8(2)]]);
    exec(&mut s, "ALTER SEQUENCE s1 RESTART WITH 500");
    assert_eq!(rows(&mut s, "SELECT nextval('s3')"), vec![vec![Datum::Int8(1)]]);
    exec(&mut s, "DROP SEQUENCE s3");
    exec(&mut s, "COMMIT");

    assert_eq!(rows(&mut s, "SELECT nextval('s1')"), vec![vec![Datum::Int8(500)]]);
    assert_eq!(rows(&mut s, "SELECT nextval('s2')"), vec![vec![Datum::Int8(101)]]);
    assert!(s.simple_query("SELECT nextval('s3')").is_err());

    // Clean close keeps exact visible value and log_cnt.
    drop(s);
    db.close().expect("close");
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(
        rows(&mut s, "SELECT last_value, log_cnt, is_called FROM s1"),
        vec![vec![Datum::Int8(500), Datum::Int8(32), Datum::Bool(true)]]
    );
    assert_eq!(rows(&mut s, "SELECT nextval('s1')"), vec![vec![Datum::Int8(501)]]);
    db.close().expect("close");
    let _ = std::fs::remove_dir_all(&dir);
}
