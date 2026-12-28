//! A constraint added to stored rows and the writers beside it: each waits for the other, at PostgreSQL 18.7's
//! table locks, so no row that the constraint rejects is stored.
use crate::support::{execute, seen, session};
use pgarbor::{Database, Session};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Run `held` in an open transaction of a second session and `meanwhile` in a third, which commits each
/// statement. Then run `statement` in `s`, and commit the second
/// session once the statement waits for a lock or, needing none that conflicts, has ended. Returns whether it
/// waited, and its error if any.
fn beside(db: &Database, s: &mut Session, held: &[&str], meanwhile: &[&str], statement: &str) -> (bool, Option<String>) {
    let (ready, started) = mpsc::channel();
    let ended = AtomicBool::new(false);
    execute(s, "SET statement_timeout = '60s'");
    std::thread::scope(|scope| {
        let ended = &ended;
        let holder = scope.spawn(move || {
            let mut other = session(db, "main");
            let mut watcher = session(db, "main");
            execute(&mut other, "BEGIN");
            held.iter().for_each(|sql| {
                execute(&mut other, sql);
            });
            let mut third = session(db, "main");
            meanwhile.iter().for_each(|sql| {
                execute(&mut third, sql);
            });
            ready.send(()).expect("the test thread");
            let start = Instant::now();
            let mut waited = false;
            while !waited && !ended.load(Ordering::SeqCst) {
                assert!(start.elapsed() < Duration::from_secs(30), "neither waited nor ended: {statement}");
                std::thread::sleep(Duration::from_millis(2));
                waited = seen(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") != "0";
            }
            execute(&mut other, "COMMIT");
            waited
        });
        started.recv().expect("the second session");
        let error = s.simple_query(statement).err().map(|e| e.message.clone());
        ended.store(true, Ordering::SeqCst);
        (holder.join().expect("the second session"), error)
    })
}

fn database(setup: &[&str]) -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    setup.iter().for_each(|sql| {
        execute(&mut s, sql);
    });
    (db, s)
}

const DOMAIN_TABLES: &[&str] = &[
    "CREATE DOMAIN d AS int",
    "CREATE DOMAIN e AS d",
    "ALTER DOMAIN d ADD CONSTRAINT old CHECK (VALUE > -100) NOT VALID",
    "CREATE TABLE plain (v d)",
    "CREATE TABLE deeper (v e)",
    "CREATE TABLE parts (k int, v d) PARTITION BY RANGE (k)",
    "CREATE TABLE part PARTITION OF parts FOR VALUES FROM (0) TO (10)",
];

/// Each form that checks stored values, a value it rejects, and its error.
const FORMS: &[(&str, &str, &str)] = &[
    ("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0)", "-5", "violate the new constraint"),
    ("ALTER DOMAIN d SET NOT NULL", "NULL", "contains null values"),
    ("ALTER DOMAIN d ADD CONSTRAINT n NOT NULL", "NULL", "contains null values"),
    ("ALTER DOMAIN d VALIDATE CONSTRAINT old", "-500", "violate the new constraint"),
];

/// The writers: the table they name and the table the row is stored in.
const WRITERS: &[(&str, &str)] =
    &[("plain (v)", "plain"), ("deeper (v)", "deeper"), ("parts (k, v)", "parts"), ("part (k, v)", "part")];

fn insert(target: &str, value: &str) -> String {
    let key = if target.contains("k,") { "1, " } else { "" };
    format!("INSERT INTO {target} VALUES ({key}{value})")
}

/// A database in which a row that `VALIDATE` rejects can still be written: the constraint is added after it.
fn domain_database(form: &str) -> (Database, Session) {
    let (db, mut s) = database(DOMAIN_TABLES);
    if form.contains("VALIDATE") {
        execute(&mut s, "ALTER DOMAIN d DROP CONSTRAINT old");
    }
    (db, s)
}

#[test]
fn a_domain_constraint_waits_for_the_writers_and_sees_their_rows() {
    for &(form, value, message) in FORMS {
        for &(target, _) in WRITERS {
            for before in [&[][..], &["BEGIN"], &["BEGIN", "CREATE TABLE mine ()"]] {
                // PGArbor lets one transaction at a time change the catalog: the NOT VALID below cannot
                // commit beside a `VALIDATE` whose transaction already did.
                if form.contains("VALIDATE") && before.len() > 1 {
                    continue;
                }
                let (db, mut s) = domain_database(form);
                let row = insert(target, value);
                // NOT VALID takes no lock: it comes after the row is written and before it is committed.
                let meanwhile: &[&str] = match form.contains("VALIDATE") {
                    true => &["ALTER DOMAIN d ADD CONSTRAINT old CHECK (VALUE > -100) NOT VALID"],
                    false => &[],
                };
                before.iter().for_each(|sql| {
                    execute(&mut s, sql);
                });
                let (waited, error) = beside(&db, &mut s, &[&row], meanwhile, form);
                assert!(waited, "{form} beside {row}: no wait ({error:?})");
                let error = error.unwrap_or_default();
                assert!(error.contains(message), "{form} beside {row} after {before:?}: {error:?}");
            }
        }
    }
}

#[test]
fn a_writer_waits_for_a_domain_constraint_and_obeys_it() {
    for &(form, value, _) in &FORMS[..3] {
        for &(target, _) in WRITERS {
            let (db, mut s) = domain_database(form);
            let row = insert(target, value);
            let (waited, error) = beside(&db, &mut s, &[form], &[], &row);
            assert!(waited, "{row} beside {form}: no wait");
            let error = error.unwrap_or_default();
            // A row that is routed was checked against the domain before its partition was locked: PostgreSQL
            // stores it too.
            match target.starts_with("parts") {
                true => assert_eq!(error, "", "{row} after {form}"),
                false => assert!(error.contains("violates") || error.contains("does not allow null"), "{row} after {form}: {error:?}"),
            }
        }
    }
}

#[test]
fn statements_that_check_no_stored_value_do_not_wait() {
    for form in [
        "ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) NOT VALID",
        "ALTER DOMAIN d DROP CONSTRAINT old",
        "ALTER DOMAIN d DROP NOT NULL",
        "ALTER DOMAIN d SET DEFAULT 1",
    ] {
        let (db, mut s) = database(DOMAIN_TABLES);
        assert_eq!(beside(&db, &mut s, &["INSERT INTO plain VALUES (1)"], &[], form), (false, None), "{form}");
    }
}

#[test]
fn a_transaction_snapshot_does_not_hide_rows_from_a_domain_constraint() {
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        let (db, mut s) = database(DOMAIN_TABLES);
        execute(&mut s, &format!("BEGIN ISOLATION LEVEL {level}"));
        execute(&mut s, "SELECT count(*) FROM plain");
        execute(&mut session(&db, "main"), "INSERT INTO plain VALUES (-5)");
        let error = s.simple_query("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0)").err().map(|e| e.message.clone());
        assert!(error.as_deref().is_some_and(|m| m.contains("violate the new constraint")), "{level}: {error:?}");
    }
}

#[test]
fn an_index_of_a_partitioned_table_waits_for_writers_of_a_partition() {
    let (db, mut s) = database(DOMAIN_TABLES);
    execute(&mut s, "INSERT INTO parts VALUES (1, 1)");
    let held = ["INSERT INTO part VALUES (1, 2)"];
    let (waited, error) = beside(&db, &mut s, &held, &[], "CREATE UNIQUE INDEX ON parts (k)");
    assert!(waited);
    assert!(error.as_deref().is_some_and(|m| m.contains("could not create unique index")), "{error:?}");
}

/// The table locks that each statement holds, as `pg_locks` of PostgreSQL 18.7 shows them.
#[test]
fn schema_changes_hold_the_locks_of_postgresql() {
    let (_db, mut s) = database(DOMAIN_TABLES);
    for sql in [
        "CREATE TABLE a (x int)",
        "CREATE TABLE q (k int) PARTITION BY RANGE (k)",
        "CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10)",
        "CREATE VIEW w AS SELECT x FROM a",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN new; END'",
        "CREATE TRIGGER t BEFORE INSERT ON q FOR EACH ROW EXECUTE FUNCTION f()",
        "CREATE TRIGGER st BEFORE INSERT ON q FOR EACH STATEMENT EXECUTE FUNCTION f()",
        "CREATE POLICY p ON a USING (true)",
        "CREATE STATISTICS st ON k, v FROM parts",
        "CREATE PUBLICATION pub",
    ] {
        execute(&mut s, sql);
    }
    let cases = [
        ("ALTER DOMAIN d SET NOT NULL", "deeper ShareLock,part ShareLock,plain ShareLock"),
        ("CREATE POLICY p2 ON a USING (true)", "a AccessExclusiveLock"),
        ("ALTER POLICY p ON a USING (false)", "a AccessExclusiveLock"),
        ("ALTER POLICY p ON a RENAME TO p9", "a AccessExclusiveLock"),
        ("DROP POLICY p ON a", "a AccessExclusiveLock"),
        ("CREATE TRIGGER t2 BEFORE UPDATE ON q FOR EACH ROW EXECUTE FUNCTION f()", "q ShareRowExclusiveLock,q1 ShareRowExclusiveLock"),
        ("ALTER TRIGGER t ON q RENAME TO t9", "q AccessExclusiveLock,q1 AccessExclusiveLock"),
        ("DROP TRIGGER t ON q", "q AccessExclusiveLock,q1 AccessExclusiveLock"),
        ("ALTER TRIGGER st ON q RENAME TO st9", "q AccessExclusiveLock,q1 AccessExclusiveLock"),
        ("DROP TRIGGER st ON q", "q AccessExclusiveLock"),
        ("DROP FUNCTION f() CASCADE", "q AccessExclusiveLock,q1 AccessExclusiveLock"),
        ("CREATE INDEX ON q (k)", "q ShareLock,q1 ShareLock"),
        ("CREATE INDEX ON ONLY q (k)", "q ShareLock"),
        ("CREATE OR REPLACE VIEW w AS SELECT x FROM a WHERE x > 0", "w AccessExclusiveLock"),
        ("CREATE STATISTICS st2 ON x, (x + 1) FROM a", "a ShareUpdateExclusiveLock"),
        ("DROP STATISTICS st", "parts ShareUpdateExclusiveLock"),
        ("ALTER PUBLICATION pub ADD TABLE a", "a ShareUpdateExclusiveLock"),
        ("DROP DOMAIN d CASCADE", "deeper AccessExclusiveLock,part AccessExclusiveLock,parts AccessExclusiveLock,plain AccessExclusiveLock"),
    ];
    for (statement, expected) in cases {
        execute(&mut s, "BEGIN");
        execute(&mut s, statement);
        let held = seen(
            &mut s,
            "SELECT string_agg(relation::regclass::text || ' ' || mode, ',' ORDER BY relation::regclass::text, mode)
             FROM pg_locks JOIN pg_class c ON c.oid = relation
             WHERE pid = pg_backend_pid() AND c.relkind IN ('r', 'p', 'v') AND mode <> 'AccessShareLock'
             AND c.relnamespace = 'public'::regnamespace",
        );
        execute(&mut s, "ROLLBACK");
        assert_eq!(held, expected, "{statement}");
    }
}

/// A partition gets something while a row routed to it waits for its lock: the row obeys it (PG
/// `ExecInitPartitionInfo` opens the partition as it is defined by then).
#[test]
fn a_routed_row_obeys_what_its_partition_got_meanwhile() {
    let cases = [
        ("ALTER TABLE part ADD CHECK (v > 0)", "(1, -5)", Some("violates check constraint"), ""),
        ("ALTER TABLE part ALTER v SET NOT NULL", "(1, NULL)", Some("violates not-null constraint"), ""),
        ("ALTER TABLE part ADD FOREIGN KEY (v) REFERENCES ref", "(1, 3)", Some("violates foreign key"), ""),
        ("CREATE UNIQUE INDEX ON part (v)", "(1, 3), (2, 3)", Some("duplicate key value"), ""),
        ("CREATE TRIGGER t BEFORE INSERT ON part FOR EACH ROW EXECUTE FUNCTION neg()", "(1, 3)", None, "-3"),
    ];
    for (change, row, message, stored) in cases {
        for level in ["READ COMMITTED", "REPEATABLE READ"] {
            let (db, mut s) = database(&[
                "CREATE TABLE parts (k int, v int) PARTITION BY RANGE (k)",
                "CREATE TABLE part PARTITION OF parts FOR VALUES FROM (0) TO (10)",
                "CREATE TABLE ref (x int PRIMARY KEY)",
                "CREATE FUNCTION neg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN new.v := -new.v; RETURN new; END'",
            ]);
            execute(&mut s, &format!("SET default_transaction_isolation = '{level}'"));
            let (waited, error) = beside(&db, &mut s, &[change], &[], &format!("INSERT INTO parts VALUES {row}"));
            assert!(waited, "{change}");
            match message {
                Some(message) => {
                    assert!(error.as_deref().is_some_and(|m| m.contains(message)), "{level} {change}: {error:?}");
                }
                None => {
                    assert_eq!(error, None, "{level} {change}");
                    assert_eq!(seen(&mut s, "SELECT v FROM parts"), stored, "{level} {change}");
                }
            }
        }
    }
}

/// A statement that changes a sequence and draws from it is started again: the values drawn before the change
/// are kept, those drawn from the changed sequence are drawn anew, as the change is made anew.
#[test]
fn a_statement_run_again_draws_from_the_sequence_it_changes() {
    for before in ["", "ALTER SEQUENCE s RESTART WITH 50"] {
        let (db, mut s) = database(&[
            "CREATE SEQUENCE s",
            "CREATE TABLE out (n serial, v bigint)",
            "CREATE TABLE other (n serial)",
        ]);
        execute(&mut s, "BEGIN");
        if !before.is_empty() {
            execute(&mut s, before);
        }
        // The statement has written a row when it waits for the sequence of `other`.
        let statement = "DO $$BEGIN
            INSERT INTO out (v) VALUES (nextval('s'));
            ALTER SEQUENCE s RESTART WITH 100;
            INSERT INTO out (v) VALUES (nextval('s'));
            WITH w AS (INSERT INTO out (v) VALUES (0) RETURNING n)
                INSERT INTO out (v) SELECT nextval('other_n_seq') FROM w;
            INSERT INTO out (v) VALUES (nextval('s'));
        END$$";
        let (waited, error) = beside(&db, &mut s, &["TRUNCATE other RESTART IDENTITY"], &[], statement);
        assert!(waited);
        assert_eq!(error, None);
        execute(&mut s, "INSERT INTO out (v) VALUES (nextval('s'))");
        let drawn = seen(&mut s, "SELECT string_agg(v::text, ',' ORDER BY n) FROM out");
        let first = if before.is_empty() { "1" } else { "50" };
        assert_eq!(drawn, format!("{first},100,0,1,101,102"), "{before}");
    }
}

/// The statement has committed when the lock that an abandoned attempt released cannot be taken back.
#[test]
fn a_committed_statement_does_not_fail_for_an_advisory_lock() {
    let (db, mut s) = database(&[
        "CREATE TABLE flag (on_ boolean)",
        "INSERT INTO flag VALUES (true)",
        "CREATE TABLE out (v bigint)",
        "CREATE TABLE other (n serial)",
        // Run again after the procedure's commit, the statement reads the flag as cleared and does not give the
        // lock back.
        "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$BEGIN
            INSERT INTO out VALUES (0);
            COMMIT;
            INSERT INTO out SELECT nextval('other_n_seq')
                FROM (SELECT CASE WHEN on_ THEN pg_advisory_unlock(7) END AS released FROM flag) f
                WHERE released IS DISTINCT FROM false;
        END$$",
        "SELECT pg_advisory_lock(7)",
    ]);
    execute(&mut s, "SET lock_timeout = '200ms'");
    let (ready, started) = mpsc::channel();
    let (done, ended) = mpsc::channel::<()>();
    let result = std::thread::scope(|scope| {
        let db = &db;
        let holder = scope.spawn(move || {
            let mut other = session(db, "main");
            let mut watcher = session(db, "main");
            execute(&mut other, "BEGIN");
            execute(&mut other, "UPDATE flag SET on_ = false");
            execute(&mut other, "TRUNCATE other RESTART IDENTITY");
            ready.send(()).expect("the test thread");
            let start = Instant::now();
            while seen(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") == "0" {
                assert!(start.elapsed() < Duration::from_secs(20), "no wait");
                std::thread::sleep(Duration::from_millis(1));
            }
            execute(&mut other, "SELECT pg_advisory_lock(7)");
            execute(&mut other, "COMMIT");
            // Held until the statement has ended.
            ended.recv().ok();
        });
        started.recv().expect("the second session");
        let result = s.simple_query("CALL p()");
        drop(done);
        holder.join().expect("the second session");
        result.map(|_| ()).map_err(|e| e.message.clone())
    });
    assert_eq!(result, Ok(()));
    assert_eq!(seen(&mut s, "SELECT count(*) FROM out"), "2");
}

/// PG `find_composite_type_dependencies`: a value inside another one cannot be checked, so the change is
/// refused, however the domain got in there.
#[test]
fn a_domain_held_inside_another_value_refuses_a_checking_change() {
    for (container, column) in [
        ("CREATE TABLE inner_t (v d); CREATE TABLE u (r inner_t)", "u.r"),
        ("CREATE TABLE inner_t (v d); CREATE VIEW w AS SELECT v FROM inner_t; CREATE TABLE u (r w[])", "u.r"),
        ("CREATE DOMAIN list AS d[]; CREATE TABLE u (r list)", "u.r"),
        ("CREATE TYPE pair AS (a d); CREATE TABLE u (r pair)", "u.r"),
    ] {
        let (_db, mut s) = database(&["CREATE DOMAIN d AS int", container]);
        let error = s.simple_query("ALTER DOMAIN d ADD CHECK (VALUE > 0)").expect_err(container);
        assert_eq!(error.message, format!("cannot alter type \"d\" because column \"{column}\" uses it"), "{container}");
    }
}

/// PostgreSQL refuses a statement in a read-only transaction before it locks anything, so who holds the
/// tables makes no difference.
#[test]
fn a_read_only_transaction_is_refused_before_any_lock() {
    let (db, mut s) = database(&[
        "CREATE TABLE t (i int, j int)",
        "CREATE TABLE ref (k int PRIMARY KEY)",
        "CREATE TABLE fkt (k int)",
        "ALTER TABLE fkt ADD CONSTRAINT fk FOREIGN KEY (k) REFERENCES ref NOT VALID",
        "CREATE VIEW v AS SELECT i FROM t",
        "CREATE STATISTICS st0 ON i, j FROM t",
        "CREATE PUBLICATION pub0 FOR TABLE t",
        "CREATE POLICY p0 ON t USING (true)",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN new; END'",
        "CREATE TRIGGER tr0 BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tf()",
        "CREATE FUNCTION f(int) RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT true'",
        "CREATE DOMAIN d AS int CONSTRAINT c0 CHECK (VALUE > -100)",
        "CREATE DOMAIN d2 AS int",
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.u (x int)",
        "CREATE TYPE e AS ENUM ('a')",
        "CREATE TABLE pt (i int) PARTITION BY RANGE (i)",
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE typed (a d, b d2, c e, z int CHECK (f(z)))",
        "CREATE TABLE ser (n serial)",
        "CREATE TYPE ct AS (a int)",
        "CREATE TABLE of_ct OF ct",
        "CREATE OPERATOR FAMILY fam USING btree",
        "CREATE FOREIGN DATA WRAPPER w",
        "CREATE SERVER srv FOREIGN DATA WRAPPER w",
    ]);
    let mut holder = session(&db, "main");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "LOCK TABLE t, v, ref, fkt, pt1, typed, sc.u, ser, of_ct IN ACCESS EXCLUSIVE MODE");
    execute(&mut s, "SET lock_timeout = '200ms'");

    let mut wrong = Vec::new();
    for (command, statement) in [
        ("CREATE STATISTICS", "CREATE STATISTICS st ON i, j FROM t"),
        ("ALTER STATISTICS", "ALTER STATISTICS st0 SET STATISTICS 10"),
        ("DROP STATISTICS", "DROP STATISTICS st0"),
        ("CREATE PUBLICATION", "CREATE PUBLICATION pub FOR TABLE t"),
        ("ALTER PUBLICATION", "ALTER PUBLICATION pub0 SET TABLE t"),
        ("ALTER PUBLICATION", "ALTER PUBLICATION pub0 SET (publish = 'insert')"),
        ("DROP PUBLICATION", "DROP PUBLICATION pub0"),
        ("CREATE POLICY", "CREATE POLICY p ON t USING (true)"),
        ("ALTER POLICY", "ALTER POLICY p0 ON t USING (false)"),
        ("DROP POLICY", "DROP POLICY p0 ON t"),
        ("CREATE TRIGGER", "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tf()"),
        ("ALTER TRIGGER", "ALTER TRIGGER tr0 ON t RENAME TO tr1"),
        ("ALTER TABLE", "ALTER TABLE t DISABLE TRIGGER tr0"),
        ("DROP TRIGGER", "DROP TRIGGER tr0 ON t"),
        ("CREATE VIEW", "CREATE VIEW v2 AS SELECT i FROM t"),
        ("CREATE VIEW", "CREATE OR REPLACE VIEW v AS SELECT i FROM t"),
        ("DROP VIEW", "DROP VIEW v"),
        ("CREATE INDEX", "CREATE INDEX ON pt (i)"),
        ("ALTER DOMAIN", "ALTER DOMAIN d ADD CHECK (VALUE > 0)"),
        ("ALTER DOMAIN", "ALTER DOMAIN d SET NOT NULL"),
        ("ALTER DOMAIN", "ALTER DOMAIN d VALIDATE CONSTRAINT c0"),
        ("DROP DOMAIN", "DROP DOMAIN d CASCADE"),
        ("DROP DOMAIN", "DROP DOMAIN d2 CASCADE"),
        ("DROP TYPE", "DROP TYPE e CASCADE"),
        ("DROP FUNCTION", "DROP FUNCTION f(int) CASCADE"),
        ("DROP FUNCTION", "DROP FUNCTION tf() CASCADE"),
        ("DROP SCHEMA", "DROP SCHEMA sc CASCADE"),
        ("DROP TABLE", "DROP TABLE t CASCADE"),
        ("ALTER TABLE", "ALTER TABLE fkt VALIDATE CONSTRAINT fk"),
        ("TRUNCATE TABLE", "TRUNCATE ser RESTART IDENTITY"),
        ("ALTER TYPE", "ALTER TYPE ct ADD ATTRIBUTE b int CASCADE"),
        ("ALTER TABLE", "ALTER TABLE pt DETACH PARTITION pt1"),
        ("ALTER TABLE", "ALTER TABLE t SET TABLESPACE pg_default"),
        ("CREATE OPERATOR FAMILY", "CREATE OPERATOR FAMILY fam2 USING btree"),
        ("ALTER OPERATOR FAMILY", "ALTER OPERATOR FAMILY fam USING btree ADD OPERATOR 1 < (int4, int2)"),
        ("IMPORT FOREIGN SCHEMA", "IMPORT FOREIGN SCHEMA x FROM SERVER srv INTO sc"),
        // Commands that PostgreSQL does not run inside a transaction block say first that they write.
        ("CREATE DATABASE", "CREATE DATABASE other"),
        ("DROP DATABASE", "DROP DATABASE IF EXISTS other"),
        ("CREATE TABLESPACE", "CREATE TABLESPACE ts LOCATION '/nonexistent'"),
        ("DROP TABLESPACE", "DROP TABLESPACE IF EXISTS ts"),
    ] {
        execute(&mut s, "BEGIN READ ONLY");
        let expected = format!("25006 cannot execute {command} in a read-only transaction");
        let got = s.simple_query(statement).err().map(|e| format!("{} {}", e.sqlstate.code(), e.message));
        if got.as_deref() != Some(expected.as_str()) {
            wrong.push(format!("{statement}: {got:?}"));
        }
        execute(&mut s, "ROLLBACK");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
