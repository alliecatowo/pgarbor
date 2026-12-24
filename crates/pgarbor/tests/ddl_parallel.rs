//! Transactions that create, empty and drop different objects do not wait for each other
//! (contracts/amendments/catalog-parallel-ddl.md). PostgreSQL 18.6 runs these the same way.
use pgarbor::{Database, SessionOptions};

#[test]
fn two_open_transactions_change_different_objects() {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let mut b = db.session("main", SessionOptions::default()).expect("session b");
    // A wait would be a deadlock of this one thread: fail instead.
    b.simple_query("SET lock_timeout = '5s'").expect("lock_timeout");
    a.simple_query("CREATE TABLE old_a(i int); CREATE TABLE old_b(i int)").expect("setup");

    a.simple_query("BEGIN").expect("begin a");
    b.simple_query("BEGIN").expect("begin b");
    a.simple_query("CREATE TABLE a(i int PRIMARY KEY, j serial)").expect("create a");
    b.simple_query("CREATE TABLE b(i int PRIMARY KEY, j serial)").expect("create b");
    a.simple_query("TRUNCATE old_a; CREATE INDEX ON old_a(i)").expect("a's table");
    b.simple_query("TRUNCATE old_b; CREATE INDEX ON old_b(i)").expect("b's table");
    a.simple_query("ALTER TABLE a ADD COLUMN k int; DROP TABLE old_a").expect("alter a");
    b.simple_query("ALTER TABLE b ADD COLUMN k int; DROP TABLE old_b").expect("alter b");
    a.simple_query("COMMIT").expect("commit a");
    b.simple_query("INSERT INTO a(i) VALUES (1); INSERT INTO b(i) VALUES (1)").expect("b sees both");
    b.simple_query("COMMIT").expect("commit b");

    // Both commits are in the catalog every session reads.
    a.simple_query("SELECT a.k, b.k FROM a, b").expect("a sees both");
    for gone in ["SELECT * FROM old_a", "SELECT * FROM old_b"] {
        let error = a.simple_query(gone).expect_err(gone);
        assert_eq!(error.sqlstate.code(), "42P01", "{gone}");
    }
}

/// PostgreSQL 18.6: a `CREATE` that waits for a transaction creating a relation of the same name fails on
/// `pg_class_relname_nsp_index`, whether the name is a sequence's, chosen by `serial` or given.
#[test]
fn a_sequence_or_index_name_taken_while_waiting_is_a_unique_violation() {
    let cases = [
        ("CREATE TABLE x(c serial)", "CREATE TABLE x_c_seq(i int)"),
        ("CREATE TABLE y(i serial)", "CREATE SEQUENCE y_i_seq"),
        ("CREATE SEQUENCE z_i_seq", "CREATE TABLE z_i_seq(i serial)"),
        ("CREATE TABLE t(i int PRIMARY KEY)", "CREATE TABLE t_pkey(i int)"),
        ("CREATE SEQUENCE s", "CREATE TABLE s(i int)"),
        ("CREATE SEQUENCE v", "CREATE VIEW v AS SELECT 1 AS a"),
        ("CREATE TABLE u(i int)", "CREATE SEQUENCE u"),
    ];
    for (first, second) in cases {
        let db = std::sync::Arc::new(Database::in_memory().expect("database"));
        let mut a = db.session("main", SessionOptions::default()).expect("session a");
        let mut watch = db.session("main", SessionOptions::default()).expect("session c");
        a.simple_query("BEGIN").expect("begin");
        a.simple_query(first).expect(first);
        let of = std::sync::Arc::clone(&db);
        let waiter = std::thread::spawn(move || {
            let mut b = of.session("main", SessionOptions::default()).expect("session b");
            b.simple_query(second).err()
        });
        let started = std::time::Instant::now();
        while format!("{:?}", watch.simple_query("SELECT 1 FROM pg_locks WHERE NOT granted").expect("pg_locks")).contains("rows: []") {
            assert!(!waiter.is_finished() && started.elapsed() < std::time::Duration::from_secs(30), "{second} did not wait");
            std::thread::yield_now();
        }
        a.simple_query("COMMIT").expect("commit");
        let error = waiter.join().expect("waiter").expect(second);
        assert_eq!(error.sqlstate.code(), "23505", "{second}: {}", error.message);
        assert_eq!(error.message, "duplicate key value violates unique constraint \"pg_class_relname_nsp_index\"", "{second}");
    }
}
