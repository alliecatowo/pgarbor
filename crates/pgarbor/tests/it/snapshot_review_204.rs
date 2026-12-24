//! What a transaction with an older snapshot sees of later commits. Expected results are PostgreSQL 18.6's.

use crate::support;

use std::time::{Duration, Instant};

use pgarbor::{Database, Session};
use pgarbor_common::SqlState;
use pgarbor_types::Datum;
use support::{execute, rows, session};

const RR: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ";

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("not text: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(" ")).collect()
}

/// Wait until some session waits for a lock. False after a while, so that the caller can end the others.
fn someone_waits(s: &mut Session) -> bool {
    let start = Instant::now();
    while rows(s, "SELECT count(*) FROM pg_locks WHERE NOT granted") == [[Datum::Int8(0)]] {
        if start.elapsed() >= Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

#[test]
fn a_privilege_revoked_while_lock_table_waits_is_refused() {
    let db = Database::in_memory().expect("create");
    let mut owner = session(&db, "main");
    let mut watcher = session(&db, "main");
    execute(&mut owner, "CREATE TABLE t (a int)");
    execute(&mut owner, "CREATE ROLE r");
    execute(&mut owner, "GRANT SELECT ON t TO r");
    execute(&mut owner, "BEGIN");
    execute(&mut owner, "LOCK TABLE t");
    execute(&mut owner, "REVOKE SELECT ON t FROM r");
    std::thread::scope(|scope| {
        let db = &db;
        let lock = scope.spawn(move || {
            let mut reader = session(db, "main");
            execute(&mut reader, "SET ROLE r");
            execute(&mut reader, "BEGIN");
            reader.simple_query("LOCK TABLE t IN ACCESS SHARE MODE").map(|_| ()).map_err(|e| (e.sqlstate, e.message))
        });
        let waited = someone_waits(&mut watcher);
        execute(&mut owner, "COMMIT");
        assert!(waited, "LOCK TABLE did not wait");
        let error = lock.join().expect("lock thread").expect_err("revoked");
        assert_eq!(error, (SqlState::INSUFFICIENT_PRIVILEGE, "permission denied for table t".into()));
    });
}
