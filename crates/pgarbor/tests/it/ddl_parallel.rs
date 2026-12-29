//! Transactions that create, empty and drop different objects do not wait for each other
//! (contracts/amendments/catalog-parallel-ddl.md). PostgreSQL 18.6 runs these the same way.
use pgarbor::{Database, SessionOptions};

#[test]
fn two_open_transactions_change_different_objects() {
    let (db, mut a) = crate::support::open_main();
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

/// Regression for #188: two transactions doing `BEGIN; CREATE TABLE ...; CREATE TYPE ... AS (...);`
/// (and plain enums) both stay on `ForShare` on `cat:version` and commit without a `40P01` deadlock.
#[test]
fn concurrent_create_table_and_plain_types_commit_without_deadlock() {
    let db = std::sync::Arc::new(Database::in_memory().expect("database"));
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let mut b = db.session("main", SessionOptions::default()).expect("session b");
    b.simple_query("SET lock_timeout = '5s'").expect("lock_timeout");

    a.simple_query("BEGIN").expect("begin a");
    b.simple_query("BEGIN").expect("begin b");
    a.simple_query("CREATE TABLE price_a(id int PRIMARY KEY, amount numeric)").expect("table a");
    b.simple_query("CREATE TABLE price_b(id int PRIMARY KEY, amount numeric)").expect("table b");
    a.simple_query("CREATE TYPE price_input_a AS (amount numeric, label text)").expect("composite a");
    b.simple_query("CREATE TYPE price_input_b AS (amount numeric, label text)").expect("composite b");
    a.simple_query("CREATE TYPE mood_a AS ENUM ('ok', 'great')").expect("enum a");
    b.simple_query("CREATE TYPE mood_b AS ENUM ('ok', 'great')").expect("enum b");
    a.simple_query("COMMIT").expect("commit a");
    b.simple_query("COMMIT").expect("commit b");

    a.simple_query("SELECT (1.5, 'x')::price_input_a, 'ok'::mood_a, (2.5, 'y')::price_input_b, 'great'::mood_b")
        .expect("both sessions' types visible");

    // True 2-thread concurrency with barrier to ensure overlapping statements never deadlock.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = ["t1", "t2"]
        .into_iter()
        .map(|suffix| {
            let db = std::sync::Arc::clone(&db);
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut s = db.session("main", SessionOptions::default()).expect("session");
                s.simple_query("BEGIN").expect("begin");
                s.simple_query(&format!("CREATE TABLE thr_{suffix}(id int)")).expect("create table");
                barrier.wait();
                s.simple_query(&format!("CREATE TYPE thr_comp_{suffix} AS (n int, v text)")).expect("create composite");
                barrier.wait();
                s.simple_query(&format!("CREATE TYPE thr_enum_{suffix} AS ENUM ('a', 'b')")).expect("create enum");
                barrier.wait();
                s.simple_query("COMMIT").expect("commit");
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread finished without deadlock");
    }
    a.simple_query("SELECT (1, 'a')::thr_comp_t1, (2, 'b')::thr_comp_t2, 'a'::thr_enum_t1, 'b'::thr_enum_t2")
        .expect("threaded types visible");
}

/// Regression for C-P1-1: when a publication exists, temp tables cannot belong to publications, so
/// `CREATE TEMP TABLE t1(f1 int); DROP TABLE t1;` stays on `ForShare` and never upgrades
/// `ForShare -> ForUpdate` into a `40P01` deadlock against concurrent DDL.
#[test]
fn concurrent_temp_table_create_drop_with_publication_no_deadlock() {
    let db = std::sync::Arc::new(Database::in_memory().expect("database"));
    let mut setup = db.session("main", SessionOptions::default()).expect("setup session");
    setup.simple_query("CREATE TABLE pub_base(id int)").expect("pub_base");
    setup.simple_query("CREATE PUBLICATION p_all FOR ALL TABLES").expect("publication");

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let db_a = std::sync::Arc::clone(&db);
    let b_a = std::sync::Arc::clone(&barrier);
    let thread_a = std::thread::spawn(move || {
        let mut s = db_a.session("main", SessionOptions::default()).expect("session a");
        s.simple_query("SET lock_timeout = '10s'").expect("lock_timeout a");
        for i in 0..20 {
            s.simple_query("BEGIN").expect("begin a");
            s.simple_query("CREATE TEMP TABLE t1(f1 int)").expect("create temp a");
            if i == 0 {
                b_a.wait();
            }
            s.simple_query("DROP TABLE t1").expect("drop temp a");
            s.simple_query("COMMIT").expect("commit a");
        }
    });

    let db_b = std::sync::Arc::clone(&db);
    let b_b = std::sync::Arc::clone(&barrier);
    let thread_b = std::thread::spawn(move || {
        let mut s = db_b.session("main", SessionOptions::default()).expect("session b");
        s.simple_query("SET lock_timeout = '10s'").expect("lock_timeout b");
        for i in 0..20 {
            s.simple_query("BEGIN").expect("begin b");
            s.simple_query("CREATE TEMP TABLE t1(f1 int)").expect("create temp b");
            if i == 0 {
                b_b.wait();
            }
            s.simple_query("DROP TABLE t1").expect("drop temp b");
            s.simple_query("COMMIT").expect("commit b");
        }
    });

    thread_a.join().expect("thread a finished without deadlock");
    thread_b.join().expect("thread b finished without deadlock");
}
