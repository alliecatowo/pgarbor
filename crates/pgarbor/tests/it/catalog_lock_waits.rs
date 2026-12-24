//! A schema change that waits for a table lock keeps no unrelated schema change waiting.
use pgarbor::{Database, SessionOptions};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn a_table_lock_wait_does_not_hold_the_catalog() {
    let setup = "CREATE TABLE t(a int PRIMARY KEY, b int); CREATE INDEX ti ON t(b); \
        CREATE MATERIALIZED VIEW m AS SELECT * FROM t; CREATE VIEW v AS SELECT * FROM t; \
        CREATE TABLE r(a int REFERENCES t); CREATE TABLE ch() INHERITS (t); \
        CREATE STATISTICS st ON a, b FROM t; CREATE ROLE owns; CREATE TABLE o(a int); ALTER TABLE o OWNER TO owns; \
        CREATE TABLE pol(a int); CREATE POLICY q ON pol TO owns USING (true)";
    let write = "INSERT INTO t VALUES (1, 1)";
    let exclusive = "LOCK TABLE t IN ACCESS EXCLUSIVE MODE";
    let cases = [
        (write, "CREATE INDEX ON t(a, b)"),
        ("INSERT INTO ch VALUES (2, 2)", "DROP TABLE t CASCADE"),
        (write, "DROP TABLE r"),
        (exclusive, "REFRESH MATERIALIZED VIEW m"),
        (exclusive, "CREATE MATERIALIZED VIEW m2 AS SELECT * FROM v"),
        (exclusive, "CREATE VIEW v2 AS SELECT * FROM t"),
        (exclusive, "CREATE TABLE c (LIKE t)"),
        (exclusive, "COMMENT ON TABLE t IS 'x'"),
        (exclusive, "DROP STATISTICS st"),
        (exclusive, "GRANT SELECT ON t TO PUBLIC"),
        ("SELECT * FROM t", "CREATE POLICY p ON t USING (true)"),
        ("SELECT * FROM o", "DROP OWNED BY owns"),
        ("SELECT * FROM pol", "DROP OWNED BY owns"),
    ];
    for (hold, change) in cases {
        let db = Arc::new(Database::in_memory().expect("database"));
        let mut holder = db.session("main", SessionOptions::default()).expect("holder");
        let mut other = db.session("main", SessionOptions::default()).expect("other");
        holder.simple_query(setup).expect("setup");
        holder.simple_query("BEGIN").expect("begin");
        holder.simple_query(hold).expect("hold");
        let of = Arc::clone(&db);
        let waiter = thread::spawn(move || {
            let mut b = of.session("main", SessionOptions::default()).expect("waiter");
            b.simple_query(change).err()
        });
        let started = Instant::now();
        loop {
            let waiting = other.simple_query("SELECT 1 FROM pg_locks WHERE NOT granted").expect("pg_locks");
            if !format!("{waiting:?}").contains("rows: []") {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{change} did not wait");
            thread::yield_now();
        }
        other.simple_query("SET statement_timeout = '10s'").expect("set");
        other.simple_query("CREATE TABLE unrelated(a int)").expect(change);
        holder.simple_query("COMMIT").expect("commit");
        let error = waiter.join().expect("waiter");
        assert!(error.is_none(), "{change}: {error:?}");
    }
}
