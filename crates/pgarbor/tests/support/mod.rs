#![allow(dead_code)]
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

/// Polls until some session waits for a lock. False after 20 s, so the caller can still end the other sessions.
/// Unlike a fixed sleep, this does not depend on how fast the waiter starts on a loaded machine.
pub fn until_someone_waits(watcher: &mut Session) -> bool {
    let start = std::time::Instant::now();
    while rows(watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") == [[Datum::Int8(0)]] {
        if start.elapsed() >= std::time::Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

pub fn session(db: &Database, branch: &str) -> Session {
    db.session(branch, SessionOptions::default()).expect("connect SQL session")
}

pub fn execute(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("SQL {sql:?} failed: {e:?}"));
}

pub fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let output = s.simple_query(sql).unwrap_or_else(|e| panic!("SQL {sql:?} failed: {e:?}"));
    assert_eq!(output.len(), 1, "one result required for {sql}");
    match output.into_iter().next().expect("one output").result {
        StatementResult::Rows { rows, .. } => rows,
        other => panic!("expected rows for {sql}: {other:?}"),
    }
}

pub fn ids(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT id FROM t ORDER BY id")
}

pub fn expected_ids(values: &[i32]) -> Vec<Vec<Datum>> {
    values.iter().map(|&n| vec![Datum::Int4(n)]).collect()
}

pub fn seed(s: &mut Session) {
    execute(s, "CREATE TABLE t(id int primary key)");
    execute(s, "INSERT INTO t VALUES (1),(2)");
}

/// What `sql` shows: its rows as `a|b; c|d`, nothing for a command, or `SQLSTATE message` when it fails.
pub fn seen(s: &mut Session, sql: &str) -> String {
    let output = match s.simple_query(sql) {
        Ok(output) => output,
        Err(e) => return format!("{} {}", e.sqlstate.code(), e.message),
    };
    let cell = |d: &Datum| match d {
        Datum::Null => "NULL".to_string(),
        Datum::Bool(b) => if *b { "t" } else { "f" }.to_string(),
        Datum::Int4(n) => n.to_string(),
        Datum::Int8(n) => n.to_string(),
        Datum::Text(t) => t.to_string(),
        other => format!("{other:?}"),
    };
    let row = |r: &Vec<Datum>| r.iter().map(cell).collect::<Vec<_>>().join("|");
    output
        .iter()
        .filter_map(|o| match &o.result {
            StatementResult::Rows { rows, .. } => Some(rows.iter().map(row).collect::<Vec<_>>().join("; ")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs `statements` in a session of its own, `then` once that session waits for a lock, and returns what
/// each statement showed ([`seen`]).
pub fn while_waiting(db: &Database, statements: &[&str], then: impl FnOnce()) -> Vec<String> {
    while_waiting_at_most(db, "60s", statements, then)
}

/// [`while_waiting`] whose session gives up a lock after `limit`: a failure of `then`, which leaves the lock
/// held by its caller, would otherwise never be reported, as the scope joins that session first.
pub fn while_waiting_at_most(db: &Database, limit: &str, statements: &[&str], then: impl FnOnce()) -> Vec<String> {
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let mut s = session(db, "main");
            execute(&mut s, &format!("SET lock_timeout = '{limit}'"));
            statements.iter().map(|sql| seen(&mut s, sql)).collect()
        });
        let mut observer = session(db, "main");
        let started = std::time::Instant::now();
        while seen(&mut observer, "SELECT count(*) FROM pg_locks WHERE NOT granted") == "0" {
            assert!(!waiting.is_finished() && started.elapsed().as_secs() < 30, "{statements:?} did not wait");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        then();
        waiting.join().expect("waiting session")
    })
}

/// A throw-away database set up as the PostgreSQL that the recorded values come from: with autovacuum
/// off, CREATE INDEX and the like leave a table's estimates alone.
pub fn autovacuum_off() -> pgarbor::Database {
    let settings = vec![("autovacuum".to_string(), "off".to_string())];
    let opts = pgarbor::OpenOptions { settings, ..pgarbor::OpenOptions::in_memory() };
    pgarbor::Database::create("memory.pga", opts).expect("database")
}
