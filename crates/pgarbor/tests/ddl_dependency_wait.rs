//! A statement that waited while another transaction dropped an object it refers to (PG `pg_depend.c`).
use pgarbor::{Database, SessionOptions};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn a_reference_dropped_during_the_wait_is_reported() {
    let cases = [
        ("DROP SCHEMA s", "CREATE FUNCTION s.g() RETURNS int LANGUAGE sql RETURN 1", "schema"),
        ("DROP TYPE e", "CREATE TABLE t(a e)", "type"),
        ("DROP DOMAIN d", "CREATE DOMAIN dd AS d", "type"),
        ("DROP FUNCTION f()", "CREATE FUNCTION g() RETURNS int LANGUAGE sql RETURN f() + 1", "function"),
        ("DROP FOREIGN DATA WRAPPER w", "CREATE SERVER srv FOREIGN DATA WRAPPER w", "foreign-data wrapper"),
    ];
    for (drop, create, what) in cases {
        let db = Database::in_memory().expect("database");
        let mut a = db.session("main", SessionOptions::default()).expect("session a");
        let mut watch = db.session("main", SessionOptions::default()).expect("session c");
        a.simple_query(
            "CREATE SCHEMA s; CREATE TYPE e AS ENUM ('x'); CREATE DOMAIN d AS int; \
             CREATE FUNCTION f() RETURNS int LANGUAGE sql RETURN 1; CREATE FOREIGN DATA WRAPPER w",
        )
        .expect("setup");
        a.simple_query("BEGIN").expect("begin");
        a.simple_query(drop).expect("drop");
        let db = Arc::new(db);
        let of = Arc::clone(&db);
        let waiter = thread::spawn(move || {
            let mut b = of.session("main", SessionOptions::default()).expect("session b");
            b.simple_query(create).err()
        });
        let started = Instant::now();
        loop {
            let waiting = watch.simple_query("SELECT 1 FROM pg_locks WHERE NOT granted").expect("pg_locks");
            if !format!("{waiting:?}").contains("rows: []") {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{create} did not wait");
            thread::yield_now();
        }
        a.simple_query("COMMIT").expect("commit");
        let error = waiter.join().expect("waiter").expect("an error");
        assert_eq!(error.sqlstate.code(), "42704", "{create}");
        assert_eq!(error.message, format!("referenced {what} was concurrently dropped"), "{create}");
    }
}
