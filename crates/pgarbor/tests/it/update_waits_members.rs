//! An UPDATE of a partitioned table or an inheritance parent that waits for a row runs its assignments as
//! often as PostgreSQL does: over the version it read and again over the one the holder left.
use pgarbor::{Database, SessionOptions};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn assignments_run_again_after_a_wait_on_a_member_row() {
    let partitioned = "CREATE TABLE t(id int, a int) PARTITION BY RANGE (a); \
        CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (20); \
        CREATE TABLE t2 PARTITION OF t FOR VALUES FROM (20) TO (200); \
        INSERT INTO t VALUES (1, 10)";
    let inherited = "CREATE TABLE t(id int, a int); CREATE TABLE tc(z int) INHERITS (t); \
        INSERT INTO tc VALUES (1, 10, 0)";
    // Setup, the holder's change and end, then the calls PostgreSQL makes and the row or SQLSTATE.
    let cases = [
        (partitioned, "a = a + 1", "COMMIT", 2, "1|12"),
        (partitioned, "a = a + 1", "ROLLBACK", 1, "1|11"),
        (partitioned, "a = 25", "COMMIT", 1, "40001"),
        (inherited, "a = a + 1", "COMMIT", 2, "1|12"),
        (inherited, "a = a + 1", "ROLLBACK", 1, "1|11"),
    ];
    for (setup, held, end, calls, expected) in cases {
        let db = Arc::new(Database::in_memory().expect("database"));
        let mut holder = db.session("main", SessionOptions::default()).expect("holder");
        let mut other = db.session("main", SessionOptions::default()).expect("other");
        holder.simple_query(setup).expect("setup");
        holder
            .simple_query(
                "CREATE SEQUENCE calls; CREATE FUNCTION vf(x int) RETURNS int LANGUAGE plpgsql AS \
                 $$ BEGIN PERFORM nextval('calls'); RETURN x; END $$",
            )
            .expect("function");
        holder.simple_query("BEGIN").expect("begin");
        holder.simple_query(&format!("UPDATE t SET {held} WHERE id = 1")).expect("hold");
        let of = Arc::clone(&db);
        let waiter = thread::spawn(move || {
            let mut b = of.session("main", SessionOptions::default()).expect("waiter");
            match b.simple_query("UPDATE t SET a = vf(a) + 1 WHERE id = 1 RETURNING id::text || '|' || a::text") {
                Ok(result) => format!("{result:?}"),
                Err(e) => e.sqlstate.code().to_string(),
            }
        });
        let started = Instant::now();
        loop {
            let waiting = other.simple_query("SELECT 1 FROM pg_locks WHERE NOT granted").expect("pg_locks");
            if !format!("{waiting:?}").contains("rows: []") {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{held}: did not wait");
            thread::yield_now();
        }
        holder.simple_query(end).expect(end);
        let result = waiter.join().expect("waiter");
        assert!(result.contains(expected), "{setup} | {held} {end}: {result}");
        let made = other.simple_query("SELECT last_value FROM calls").expect("calls");
        assert!(format!("{made:?}").contains(&format!("Int8({calls})")), "{setup} | {held} {end}: {made:?}");
    }
}
