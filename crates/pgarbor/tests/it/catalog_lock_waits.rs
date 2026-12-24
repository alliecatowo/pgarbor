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

/// The other way round: a transaction block that changed the catalog goes on to a table that a waiting
/// statement wants too. PostgreSQL has no catalog lock and neither waits for the other; here the statement
/// waits for the block, which must not be a deadlock.
#[test]
fn a_catalog_lock_wait_does_not_hold_table_locks() {
    let setup = "CREATE TABLE t(a int, b int); CREATE TABLE u(a int); \
        CREATE MATERIALIZED VIEW m AS SELECT a FROM t; CREATE TYPE ty AS ENUM ('x'); \
        CREATE TABLE tt(a int, e ty)";
    let cases = [
        ("COMMENT ON TABLE t IS 'x'", "COMMENT ON TABLE t IS 'y'"),
        ("COMMENT ON COLUMN t.a IS 'x'", "CREATE INDEX ON t(a)"),
        ("GRANT SELECT ON t TO PUBLIC", "ALTER TABLE t ADD c int"),
        ("GRANT SELECT ON t TO PUBLIC", "TRUNCATE t"),
        ("CREATE VIEW w AS SELECT * FROM t", "ALTER TABLE t ADD c int"),
        (
            "CREATE FUNCTION f() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM u; END",
            "DROP TABLE u CASCADE",
        ),
        ("DROP TYPE ty CASCADE", "ALTER TABLE tt ADD c int"),
        ("REFRESH MATERIALIZED VIEW m", "ALTER TABLE t ADD c int"),
    ];
    for (waits, then) in cases {
        let db = Arc::new(Database::in_memory().expect("database"));
        let mut holder = db.session("main", SessionOptions::default()).expect("holder");
        let mut other = db.session("main", SessionOptions::default()).expect("other");
        holder.simple_query(setup).expect("setup");
        holder.simple_query("BEGIN").expect("begin");
        holder.simple_query("CREATE TABLE zz(x int)").expect("hold");
        let of = Arc::clone(&db);
        let waiter = thread::spawn(move || {
            let mut b = of.session("main", SessionOptions::default()).expect("waiter");
            b.simple_query(waits).err()
        });
        let started = Instant::now();
        loop {
            let waiting = other.simple_query("SELECT 1 FROM pg_locks WHERE NOT granted").expect("pg_locks");
            if !format!("{waiting:?}").contains("rows: []") {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{waits} did not wait");
            thread::yield_now();
        }
        holder.simple_query(then).expect(then);
        holder.simple_query("COMMIT").expect("commit");
        let error = waiter.join().expect("waiter");
        // The function's table may be gone when its turn comes.
        let gone = error.as_ref().is_some_and(|e| waits.starts_with("CREATE FUNCTION") && e.sqlstate.code() == "42P01");
        assert!(error.is_none() || gone, "{waits} | {then}: {error:?}");
    }
}
