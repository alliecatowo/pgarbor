#![allow(dead_code, reason = "Shared integration test helpers; each test binary uses a subset of this module")]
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

/// Opens a fresh in-memory database and connects a session on `main`.
pub fn open_main() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let s = session(&db, "main");
    (db, s)
}

/// Opens a fresh in-memory database, connects a session on `main`, and runs `statements`.
pub fn open_with(statements: &[&str]) -> (Database, Session) {
    let (db, mut s) = open_main();
    execute_all(&mut s, statements);
    (db, s)
}

/// Connects a default session on `main`.
pub fn main_session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

/// Connects a session on `main` as `user`.
pub fn user_session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

/// Connects a session on `main` to `database`.
pub fn db_session(db: &Database, database: &str) -> Session {
    let options = SessionOptions { database: database.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

/// Runs each SQL statement in `statements` with [`execute`].
pub fn execute_all(s: &mut Session, statements: &[&str]) {
    for sql in statements {
        execute(s, sql);
    }
}

/// Runs `sql` and returns the rows of its last result statement, panicking with SQLSTATE on error.
pub fn rows_last(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

/// Runs `sql` and joins the first column of each row as text (or `"NULL"`) separated by spaces.
pub fn rows_as_str(s: &mut Session, sql: &str) -> String {
    rows_last(s, sql)
        .iter()
        .map(|r| r[0].as_str().unwrap_or("NULL").to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs `sql` against a fresh in-memory database and returns the rows of its first statement.
pub fn rows_in_memory(sql: &str) -> Vec<Vec<Datum>> {
    let (_db, mut s) = open_main();
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    match &out[0].result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

/// Returns the first cell of the first row returned by `sql`.
pub fn first_datum(s: &mut Session, sql: &str) -> Datum {
    rows(s, sql).remove(0).remove(0)
}

/// Runs `sql` against a fresh in-memory database and returns the first cell of the first row.
pub fn first_datum_in_memory(sql: &str) -> Datum {
    rows_in_memory(sql).remove(0).remove(0)
}

/// Wraps `s` in `Datum::Text`.
pub fn text_datum(s: &str) -> Datum {
    Datum::Text(s.into())
}

/// Returns the first cell of the first row as `String`, panicking if it is not `Datum::Text`.
pub fn text_cell(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).into_iter().next().and_then(|row| row.into_iter().next()) {
        Some(Datum::Text(t)) => t,
        other => panic!("expected text, got {other:?}: {sql}"),
    }
}

/// Returns each single-text-column row joined by single spaces.
pub fn text_col_words(s: &mut Session, query: &str) -> String {
    rows(s, query)
        .iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(word)] => word.as_str(),
            other => panic!("expected one text column from {query}: {other:?}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns each row formatted as space-separated text cells.
pub fn text_rows_space(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("not text: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(" ")).collect()
}

/// Returns the first cell of the first row as `i64` (accepting `Int8` or `Int4`, `0` when empty).
pub fn count_i64(s: &mut Session, sql: &str) -> i64 {
    match rows(s, sql).first().and_then(|r| r.first()) {
        Some(Datum::Int8(n)) => *n,
        Some(Datum::Int4(n)) => i64::from(*n),
        None => 0,
        other => panic!("expected count, got {other:?}: {sql}"),
    }
}

/// Returns all flattened `Datum::Text` cells from `sql` (panicking on non-text).
pub fn explain_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => panic!("expected text line for {sql}: {other:?}"),
        })
        .collect()
}

/// Returns all flattened cells from `sql`, formatting non-text cells with `{other:?}`.
pub fn explain_lines_lossy(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .flatten()
        .map(|d| match d {
            Datum::Text(t) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

/// Runs `sql` and joins all flattened `Datum::Text` lines with `\n`.
pub fn explain_text(s: &mut Session, sql: &str) -> String {
    explain_lines(s, sql).join("\n")
}

/// Runs `sql` and joins all flattened lines (with Debug fallback) with `\n`.
pub fn explain_text_lossy(s: &mut Session, sql: &str) -> String {
    explain_lines_lossy(s, sql).join("\n")
}

/// Runs `sql` and collects the first column of each row as text (panicking on non-text).
pub fn explain_first_col(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.clone(),
            other => panic!("expected plan line for {sql}: {other:?}"),
        })
        .collect()
}

/// Runs `sql` and collects the first column of each row (with Debug fallback).
pub fn explain_first_col_lossy(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// Runs `sql` and joins the first column of each row (with Debug fallback) with `\n`.
pub fn explain_first_col_text(s: &mut Session, sql: &str) -> String {
    explain_first_col_lossy(s, sql).join("\n")
}

/// Runs `EXPLAIN (COSTS OFF) {sql}` and returns its lines.
pub fn plan_lines(s: &mut Session, sql: &str) -> Vec<String> {
    explain_first_col_lossy(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
}

/// Runs `EXPLAIN (COSTS OFF) {sql}` and joins its lines with `\n`.
pub fn plan_text(s: &mut Session, sql: &str) -> String {
    plan_lines(s, sql).join("\n")
}

/// Runs `EXPLAIN (COSTS OFF) {sql}` and joins its left-trimmed lines with `\n`.
pub fn plan_lines_trimmed(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.trim_start().to_string(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs `EXPLAIN (COSTS OFF) {sql}` and returns its trimmed lines.
pub fn plan_lines_trim(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|row| match row.first() {
            Some(Datum::Text(line)) => line.trim().to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// Connects to `database` on `main` using `Database::connect`.
pub fn db_connect(db: &Database, database: &str) -> Session {
    let opts = SessionOptions { database: database.to_string(), ..SessionOptions::default() };
    db.connect(Some("main"), opts).expect("connect")
}

/// Expects `sql` to fail and returns `(sqlstate, message)`.
pub fn error_pair(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

/// Expects `sql` to fail and returns the raw [`pgarbor_common::PgError`].
pub fn error_pg(s: &mut Session, sql: &str) -> pgarbor_common::PgError {
    s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"))
}

/// Expects `sql` to fail and returns its SQLSTATE code.
pub fn error_code(s: &mut Session, sql: &str) -> String {
    s.simple_query(sql).expect_err(sql).sqlstate.code().to_string()
}

/// Runs `sql` and returns its SQLSTATE code if it failed.
pub fn error_opt_code(s: &mut Session, sql: &str) -> Option<String> {
    s.simple_query(sql).err().map(|e| e.sqlstate.code().to_string())
}

/// Expects `sql` to fail and returns `"SQLSTATE message"`.
pub fn error_text(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

/// Asserts that `sql` fails with the exact `(code, message)`.
pub fn assert_fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, message), "{sql}");
}

/// Asserts that `sql` fails with SQLSTATE `42501` and exact `message`.
pub fn assert_denied(s: &mut Session, sql: &str, message: &str) {
    assert_fails(s, sql, "42501", message);
}

/// Runs `sql` in a fresh in-memory database and returns its error SQLSTATE code.
pub fn sqlstate_in_memory(sql: &str) -> String {
    let (_db, mut s) = open_main();
    error_code(&mut s, sql)
}

/// Asserts that `sql` returns the same Debug-formatted rows as `values`.
pub fn assert_rows_eq(s: &mut Session, sql: &str, values: &str) {
    let expected = format!("{:?}", rows(s, values));
    assert_eq!(format!("{:?}", rows(s, sql)), expected, "{sql}");
}

/// Enables parallel query plans for small tables in the current session.
pub fn enable_parallel(s: &mut Session) {
    for setting in [
        "parallel_setup_cost = 0",
        "parallel_tuple_cost = 0",
        "min_parallel_table_scan_size = 0",
        "max_parallel_workers_per_gather = 4",
    ] {
        execute(s, &format!("SET {setting}"));
    }
}
