//! A query of an inheritance parent that waits for a child reads the children the parent had before the wait
//! (PG `find_all_inheritors` lists them before it locks them).
use pgarbor::{Database, SessionOptions};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn members_are_those_listed_before_the_wait() {
    // What the holder does, then what PostgreSQL 18.7 answers the waiting query and the one after it.
    let cases = [
        ("ALTER TABLE c1 NO INHERIT p", "Int8(11)", "Int8(1)"),
        ("ALTER TABLE c1 NO INHERIT p; ALTER TABLE c2 INHERIT p", "Int8(11)", "Int8(101)"),
        ("DROP TABLE c1", "Int8(1)", "Int8(1)"),
        ("ALTER TABLE c1 NO INHERIT p; ALTER TABLE c1 ALTER a TYPE float", "42611", "Int8(1)"),
    ];
    for (change, waited, after) in cases {
        let db = Arc::new(Database::in_memory().expect("database"));
        let mut holder = db.session("main", SessionOptions::default()).expect("holder");
        let mut other = db.session("main", SessionOptions::default()).expect("other");
        holder
            .simple_query(
                "CREATE TABLE p(a int); INSERT INTO p VALUES (1); CREATE TABLE c1() INHERITS (p); \
                 INSERT INTO c1 VALUES (10); CREATE TABLE c2(a int); INSERT INTO c2 VALUES (100)",
            )
            .expect("setup");
        holder.simple_query("BEGIN").expect("begin");
        holder.simple_query(change).expect(change);
        let of = Arc::clone(&db);
        let waiter = thread::spawn(move || {
            let mut b = of.session("main", SessionOptions::default()).expect("waiter");
            let mut ask = || match b.simple_query("SELECT sum(a) FROM p") {
                Ok(result) => format!("{result:?}"),
                Err(e) => e.sqlstate.code().to_string(),
            };
            (ask(), ask())
        });
        let started = Instant::now();
        loop {
            let waiting = other.simple_query("SELECT 1 FROM pg_locks WHERE NOT granted").expect("pg_locks");
            if !format!("{waiting:?}").contains("rows: []") {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{change}: did not wait");
            thread::yield_now();
        }
        holder.simple_query("COMMIT").expect("commit");
        let (first, second) = waiter.join().expect("waiter");
        assert!(first.contains(waited), "{change}: {first}");
        assert!(second.contains(after), "{change}: {second}");
    }
}
