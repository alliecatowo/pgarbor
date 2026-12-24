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
        let error = s.simple_query(statement).err().map(|e| e.message);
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
        let error = s.simple_query("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0)").err().map(|e| e.message);
        assert!(error.as_deref().is_some_and(|m| m.contains("violate the new constraint")), "{level}: {error:?}");
    }
}
