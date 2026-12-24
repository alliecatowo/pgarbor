//! CREATE INDEX CONCURRENTLY and REINDEX CONCURRENTLY while other sessions write the table. Flags,
//! locks and errors are PostgreSQL 18.6's.

use crate::support;

use std::time::{Duration, Instant};

use pgarbor::{Database, Session};
use pgarbor_common::PgError;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// Holding this advisory lock keeps a build inside the index expression `gate(...)`.
const GATE: &str = "CREATE FUNCTION gate(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS \
                    'BEGIN PERFORM pg_advisory_xact_lock_shared(7); RETURN $1; END'";
const AT_THE_GATE: &str = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted";
const WAITS_FOR_TRANSACTION: &str = "SELECT count(*) FROM pg_locks WHERE locktype = 'virtualxid' AND NOT granted";

fn until_one(s: &mut Session, count: &str) {
    let start = Instant::now();
    while rows(s, count) != [[Datum::Int8(1)]] {
        assert!(start.elapsed() < Duration::from_secs(20), "never one: {count}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("not text: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(" ")).collect()
}

/// `name ready valid` of every index of `table`.
fn indexes(s: &mut Session, table: &str) -> Vec<String> {
    let sql = format!(
        "SELECT relname || ' ' || indisready || ' ' || indisvalid FROM pg_index JOIN pg_class ON oid = indexrelid \
         WHERE indrelid = '{table}'::regclass ORDER BY relname"
    );
    text(s, &sql)
}

/// The rows of `table` read through the index `index` on `key` are those of the table.
fn assert_complete(s: &mut Session, table: &str, index: &str, key: &str) {
    let all = format!("SELECT t.* FROM {table} t WHERE {key} > -1000 ORDER BY {key}");
    let read = |s: &mut Session, on: &str, off: &str| {
        execute(s, "SET enable_bitmapscan = off");
        for (setting, value) in [("enable_seqscan", off), ("enable_sort", off), ("enable_indexscan", on)] {
            execute(s, &format!("SET {setting} = {value}"));
        }
        let plan = text(s, &format!("EXPLAIN (COSTS OFF) {all}")).join("\n");
        (plan, rows(s, &all))
    };
    let (plan, from_index) = read(s, "on", "off");
    assert!(plan.contains(&format!("using {index} on {table}")), "{plan}");
    let (plan, from_table) = read(s, "off", "on");
    assert!(plan.contains(&format!("Seq Scan on {table}")), "{plan}");
    assert_eq!(from_index, from_table);
}

/// Run `sql` in another session until `during` returns.
fn beside(db: &Database, sql: &str, during: impl FnOnce()) -> Result<(), PgError> {
    std::thread::scope(|scope| {
        let command = scope.spawn(move || {
            let mut s = session(db, "main");
            // The scope joins this thread before a failure in `during` releases what the command waits for.
            execute(&mut s, "SET statement_timeout = '60s'");
            s.simple_query(sql).map(|_| ())
        });
        during();
        command.join().expect("the session of the command")
    })
}

#[test]
fn the_index_has_the_rows_written_during_the_build() {
    let db = Database::in_memory().expect("create");
    let (mut gate, mut writer) = (session(&db, "main"), session(&db, "main"));
    execute(&mut writer, GATE);
    execute(&mut writer, "CREATE TABLE w (a int, b text)");
    execute(&mut writer, "INSERT INTO w SELECT i, 'old' FROM generate_series(1, 300) i");
    execute(&mut gate, "SELECT pg_advisory_lock(7)");
    let built = beside(&db, "CREATE INDEX CONCURRENTLY w_a ON w (gate(a))", || {
        until_one(&mut gate, AT_THE_GATE);
        execute(&mut writer, "INSERT INTO w VALUES (1000, 'new'), (1001, 'new')");
        execute(&mut writer, "UPDATE w SET a = 1002 WHERE a = 2");
        execute(&mut writer, "UPDATE w SET b = 'changed' WHERE a = 299");
        execute(&mut writer, "DELETE FROM w WHERE a IN (3, 300)");
        assert_eq!(indexes(&mut writer, "w"), ["w_a false false"]);
        let locks = "SELECT DISTINCT mode FROM pg_locks WHERE relation = 'w'::regclass AND mode <> 'AccessShareLock'";
        assert_eq!(text(&mut writer, locks), ["ShareUpdateExclusiveLock"]);
        execute(&mut gate, "SELECT pg_advisory_unlock(7)");
    });
    built.expect("build");
    assert_eq!(indexes(&mut writer, "w"), ["w_a true true"]);
    assert_complete(&mut writer, "w", "w_a", "gate(a)");
    assert_eq!(rows(&mut writer, "SELECT count(*) FROM w"), [[Datum::Int8(300)]]);
    // The session lock is gone.
    assert_eq!(rows(&mut writer, "SELECT count(*) FROM pg_locks WHERE relation = 'w'::regclass"), [[Datum::Int8(0)]]);
}

#[test]
fn writers_maintain_the_index_before_it_is_valid() {
    let db = Database::in_memory().expect("create");
    let [mut first, mut second, mut third, mut reader] = [(); 4].map(|()| session(&db, "main"));
    execute(&mut third, "CREATE TABLE t (a int, b int)");
    execute(&mut third, "INSERT INTO t SELECT i, i FROM generate_series(1, 20) i");
    execute(&mut third, "CREATE TABLE o (a int)");
    execute(&mut first, "BEGIN");
    execute(&mut first, "INSERT INTO t VALUES (100, 100)");
    let built = beside(&db, "CREATE UNIQUE INDEX CONCURRENTLY t_a ON t (a)", || {
        until_one(&mut third, WAITS_FOR_TRANSACTION);
        assert_eq!(indexes(&mut third, "t"), ["t_a false false"]);
        // Not there when the build started to wait, so it does not wait for this one before it reads.
        execute(&mut second, "BEGIN");
        execute(&mut second, "INSERT INTO t VALUES (101, 101)");
        execute(&mut second, "UPDATE t SET a = 201 WHERE a = 1");
        execute(&mut second, "DELETE FROM t WHERE a = 2");
        execute(&mut first, "COMMIT");
        until_one(&mut third, "SELECT count(*) FROM pg_index WHERE indrelid = 't'::regclass AND indisready");

        execute(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ");
        execute(&mut reader, "SELECT * FROM o");
        execute(&mut third, "INSERT INTO t VALUES (102, 102)");
        execute(&mut third, "UPDATE t SET a = 103 WHERE a = 3");
        let e = third.simple_query("INSERT INTO t VALUES (102, 0)").expect_err("duplicate");
        assert_eq!(e.message, "duplicate key value violates unique constraint \"t_a\"");
        assert_eq!(e.detail.as_deref(), Some("Key (a)=(102) already exists."));
        execute(&mut third, "INSERT INTO t VALUES (102, 0) ON CONFLICT DO NOTHING");
        let e = third.simple_query("INSERT INTO t VALUES (102, 0) ON CONFLICT (a) DO NOTHING").expect_err("not valid");
        assert_eq!(e.sqlstate.code(), "42P10");
        execute(&mut second, "COMMIT");

        let pid = match rows(&mut reader, "SELECT pg_backend_pid()").as_slice() {
            [row] => match row.as_slice() {
                [Datum::Int4(pid)] => *pid,
                other => panic!("pid: {other:?}"),
            },
            other => panic!("pid: {other:?}"),
        };
        until_one(&mut third, &format!("SELECT count(*) FROM pg_stat_activity WHERE {pid} = ANY (pg_blocking_pids(pid))"));
        assert_eq!(indexes(&mut third, "t"), ["t_a true false"]);
        // The check has added what the second session wrote.
        for taken in [101, 201] {
            let e = third.simple_query(&format!("INSERT INTO t VALUES ({taken}, 0)")).expect_err("duplicate");
            assert_eq!(e.sqlstate.code(), "23505");
        }
        execute(&mut third, "INSERT INTO t VALUES (1, 1), (2, 2)");
        execute(&mut third, "DELETE FROM t WHERE a = 4");
        execute(&mut reader, "COMMIT");
    });
    built.expect("build");
    assert_eq!(indexes(&mut third, "t"), ["t_a true true"]);
    assert_complete(&mut third, "t", "t_a", "a");
    // 20 rows, then 100 to 102, 1 and 2 again, without 2 and 4.
    assert_eq!(rows(&mut third, "SELECT count(*) FROM t"), [[Datum::Int8(23)]]);
}

#[test]
fn a_duplicate_written_during_the_build_leaves_an_invalid_index() {
    let db = Database::in_memory().expect("create");
    let (mut gate, mut writer) = (session(&db, "main"), session(&db, "main"));
    execute(&mut writer, GATE);
    execute(&mut writer, "CREATE TABLE d (a int, b int)");
    execute(&mut writer, "INSERT INTO d VALUES (1, 1), (2, 2)");
    execute(&mut gate, "SELECT pg_advisory_lock(7)");
    let built = beside(&db, "CREATE UNIQUE INDEX CONCURRENTLY d_a ON d (gate(a))", || {
        until_one(&mut gate, AT_THE_GATE);
        execute(&mut writer, "INSERT INTO d VALUES (1, 3)");
        execute(&mut gate, "SELECT pg_advisory_unlock(7)");
    });
    let e = built.expect_err("duplicate");
    assert_eq!(e.sqlstate.code(), "23505");
    assert_eq!(e.message, "duplicate key value violates unique constraint \"d_a\"");
    assert_eq!(e.detail.as_deref(), Some("Key (public.gate(a))=(1) already exists."));
    assert_eq!(indexes(&mut writer, "d"), ["d_a true false"]);
    assert_eq!(rows(&mut writer, "SELECT count(*) FROM pg_locks WHERE relation = 'd'::regclass"), [[Datum::Int8(0)]]);
    // It goes on refusing duplicates of the rows it has.
    let e = writer.simple_query("INSERT INTO d VALUES (2, 4)").expect_err("duplicate");
    assert_eq!(e.message, "duplicate key value violates unique constraint \"d_a\"");
    execute(&mut writer, "DELETE FROM d WHERE b = 3");
    execute(&mut writer, "REINDEX INDEX CONCURRENTLY d_a");
    assert_eq!(indexes(&mut writer, "d"), ["d_a true true"]);
    assert_complete(&mut writer, "d", "d_a", "gate(a)");
}

#[test]
fn a_rebuild_has_the_rows_written_meanwhile() {
    let db = Database::in_memory().expect("create");
    let (mut other, mut writer) = (session(&db, "main"), session(&db, "main"));
    execute(&mut writer, GATE);
    execute(&mut writer, "CREATE TABLE z (a int PRIMARY KEY, b int, UNIQUE (b) DEFERRABLE INITIALLY DEFERRED)");
    execute(&mut writer, "INSERT INTO z SELECT i, i FROM generate_series(1, 50) i");
    execute(&mut writer, "CREATE INDEX z_gate ON z (gate(b))");
    execute(&mut writer, "CREATE INDEX z_gin ON z USING gin ((ARRAY[a, b]))");
    execute(&mut writer, "BEGIN");
    execute(&mut writer, "UPDATE z SET b = b + 1");
    let rebuilt = beside(&db, "REINDEX TABLE CONCURRENTLY z", || {
        until_one(&mut other, WAITS_FOR_TRANSACTION);
        assert_eq!(
            indexes(&mut other, "z"),
            [
                "z_b_key true true",
                "z_b_key_ccnew false false",
                "z_gate true true",
                "z_gate_ccnew false false",
                "z_gin true true",
                "z_gin_ccnew false false",
                "z_pkey true true",
                "z_pkey_ccnew false false",
            ]
        );
        execute(&mut other, "BEGIN");
        execute(&mut other, "INSERT INTO z VALUES (100, 100)");
        execute(&mut other, "UPDATE z SET a = 0 WHERE a = 100");
        execute(&mut writer, "COMMIT");
        until_one(&mut writer, "SELECT count(*) FROM pg_index WHERE indexrelid = 'z_pkey_ccnew'::regclass AND indisready");
        execute(&mut writer, "UPDATE z SET b = b - 1 WHERE a > 0");
        execute(&mut writer, "DELETE FROM z WHERE a = 7");
        execute(&mut other, "COMMIT");
    });
    rebuilt.expect("rebuild");
    assert_eq!(indexes(&mut writer, "z"), ["z_b_key true true", "z_gate true true", "z_gin true true", "z_pkey true true"]);
    assert_complete(&mut writer, "z", "z_pkey", "a");
    assert_complete(&mut writer, "z", "z_b_key", "b");
    assert_complete(&mut writer, "z", "z_gate", "gate(b)");
    for setting in ["enable_seqscan = off", "enable_indexscan = off", "enable_bitmapscan = on"] {
        execute(&mut writer, &format!("SET {setting}"));
    }
    let of = |element: i32| format!("SELECT a, b FROM z WHERE ARRAY[a, b] @> ARRAY[{element}]");
    assert_eq!(rows(&mut writer, &of(100)), [[Datum::Int4(0), Datum::Int4(100)]]);
    assert_eq!(rows(&mut writer, &of(8)), [[Datum::Int4(8), Datum::Int4(8)]]);
    assert_eq!(rows(&mut writer, &of(7)), Vec::<Vec<Datum>>::new());
    assert_eq!(rows(&mut writer, "SELECT count(*) FROM z"), [[Datum::Int8(50)]]);
    let e = writer.simple_query("INSERT INTO z VALUES (200, 100)").expect_err("duplicate");
    assert_eq!(e.message, "duplicate key value violates unique constraint \"z_b_key\"");
}

#[test]
fn catalog_changes_of_other_sessions_do_not_stop_a_build() {
    let db = Database::in_memory().expect("create");
    let mut other = session(&db, "main");
    execute(&mut other, "CREATE TABLE w (a int); INSERT INTO w SELECT generate_series(1, 300)");
    for sql in [
        "CREATE INDEX CONCURRENTLY w_a ON w (a)",
        "REINDEX INDEX CONCURRENTLY w_a",
        "REINDEX TABLE CONCURRENTLY w",
    ] {
        let built = beside(&db, sql, || {
            for _ in 0..60 {
                execute(&mut other, "CREATE TABLE passing (a int); DROP TABLE passing");
            }
        });
        built.expect(sql);
        assert_eq!(indexes(&mut other, "w"), ["w_a true true"], "{sql}");
        assert_complete(&mut other, "w", "w_a", "a");
    }
}

/// Integers that are equal when their absolute values are, which only the comparison function knows.
const ABS_CLASS: &str = "CREATE FUNCTION abs_cmp(int, int) RETURNS int IMMUTABLE LANGUAGE sql AS \
                         'SELECT btint4cmp(abs($1), abs($2))'; \
                         CREATE OPERATOR CLASS abs_ops FOR TYPE int4 USING btree AS \
                         OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, \
                         FUNCTION 1 abs_cmp(int, int)";

#[test]
fn equal_keys_written_during_the_build_are_found_in_one_batch() {
    for (key, values) in [("gate(a)", "(1000), (1000)"), ("gate(a) abs_ops", "(1000), (-1000)")] {
        let db = Database::in_memory().expect("create");
        let (mut gate, mut writer) = (session(&db, "main"), session(&db, "main"));
        execute(&mut writer, GATE);
        execute(&mut writer, ABS_CLASS);
        execute(&mut writer, "CREATE TABLE w (a int)");
        execute(&mut writer, "INSERT INTO w SELECT generate_series(1, 300)");
        execute(&mut gate, "SELECT pg_advisory_lock(7)");
        let sql = format!("CREATE UNIQUE INDEX CONCURRENTLY w_a ON w ({key})");
        let built = beside(&db, &sql, || {
            until_one(&mut gate, AT_THE_GATE);
            execute(&mut writer, &format!("INSERT INTO w VALUES {values}"));
            assert_eq!(indexes(&mut writer, "w"), ["w_a false false"]);
            execute(&mut gate, "SELECT pg_advisory_unlock(7)");
        });
        let e = built.expect_err("two rows with one key");
        assert_eq!(e.sqlstate.code(), "23505", "{key}");
        assert_eq!(e.message, "duplicate key value violates unique constraint \"w_a\"");
        assert_eq!(indexes(&mut writer, "w"), ["w_a true false"]);
    }
}

#[test]
fn a_key_the_validation_adds_is_taken_before_it_commits() {
    let db = Database::in_memory().expect("create");
    let (mut gate, mut writer) = (session(&db, "main"), session(&db, "main"));
    execute(&mut writer, ABS_CLASS);
    // The build stops at the row it has, the validation at the last row it adds.
    execute(
        &mut writer,
        "CREATE FUNCTION gate_at(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS \
         'BEGIN IF $1 > 0 THEN PERFORM pg_advisory_xact_lock_shared($1); END IF; RETURN 0; END'",
    );
    execute(&mut writer, "CREATE TABLE c (a int, g int)");
    execute(&mut writer, "INSERT INTO c VALUES (1000, 7)");
    execute(&mut gate, "SELECT pg_advisory_lock(7), pg_advisory_lock(8)");
    let built = beside(&db, "CREATE UNIQUE INDEX CONCURRENTLY c_a ON c (a abs_ops, gate_at(g))", || {
        until_one(&mut gate, AT_THE_GATE);
        execute(&mut writer, "INSERT INTO c VALUES (5, 0), (6, 8)");
        execute(&mut gate, "SELECT pg_advisory_unlock(7)");
        until_one(&mut gate, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND objid = 8");
        execute(&mut writer, "SET statement_timeout = '1s'");
        // The equal key waits for the validation, which is about to commit its entry.
        let waited = writer.simple_query("INSERT INTO c VALUES (-5, 0)").map(|_| ()).map_err(|e| e.sqlstate.code().to_string());
        execute(&mut gate, "SELECT pg_advisory_unlock(8)");
        assert_eq!(waited, Err("57014".into()));
    });
    built.expect("build");
    execute(&mut writer, "RESET statement_timeout");
    let taken = writer.simple_query("INSERT INTO c VALUES (-5, 0)").map(|_| ()).expect_err("duplicate");
    assert_eq!(taken.sqlstate.code(), "23505");
}
