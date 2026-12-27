//! `pg_backend_memory_contexts` and `pg_log_backend_memory_contexts`.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;
use std::sync::{Arc, Mutex};

#[test]
fn held_memory_is_listed_and_logged_by_the_session_that_holds_it() {
    let db = Database::in_memory().expect("create");
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    db.on_server_log(move |m| sink.lock().unwrap().push(m.to_string()));
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    execute(&mut a, "PREPARE p AS SELECT 'something to hold'");
    assert_eq!(
        rows(&mut a, "SELECT name, level, total_bytes > 0 FROM pg_backend_memory_contexts WHERE name = 'CachedPlanSource'"),
        vec![vec![Datum::text("CachedPlanSource"), Datum::Int4(2), Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut a, "SELECT name, path FROM pg_backend_memory_contexts WHERE level = 1").len(),
        1
    );
    let pid = rows(&mut a, "SELECT pg_backend_pid()")[0][0].clone();
    let Datum::Int4(pid) = pid else { panic!("a pid") };
    execute(&mut b, &format!("SELECT pg_log_backend_memory_contexts({pid})"));
    assert!(log.lock().unwrap().is_empty(), "the target logs, not the caller");
    execute(&mut a, "SELECT 1");
    let logged = log.lock().unwrap().join("\n");
    assert!(logged.starts_with(&format!("LOG:  logging memory contexts of PID {pid}")), "{logged}");
    assert!(logged.contains("CachedPlanSource: PREPARE p") || logged.contains("CachedPlanSource: "), "{logged}");
    assert_eq!(rows(&mut b, "SELECT pg_log_backend_memory_contexts(999999)"), vec![vec![Datum::Bool(false)]]);
}
