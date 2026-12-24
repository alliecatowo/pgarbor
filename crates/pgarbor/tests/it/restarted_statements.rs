//! A READ COMMITTED statement that waited for a lock while others changed the catalog is run again. The attempt
//! given up leaves nothing behind: PostgreSQL, which does not run it again, does everything once.
use crate::support::{execute, seen, session};
use pgarbor::{Database, PgError, Session};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Run `statement` in `a` while another session has run `change` and not committed: `a` waits for its lock
/// wherever it first needs it, and finds the catalog changed. Returns the statement's notices.
fn run_across_a_change(db: &Database, a: &mut Session, change: &str, statement: &str) -> Vec<String> {
    let (locked, ready) = std::sync::mpsc::channel();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let done = &done;
        scope.spawn(move || {
            let mut b = session(db, "main");
            execute(&mut b, "BEGIN");
            execute(&mut b, change);
            locked.send(()).expect("statement");
            let mut watcher = session(db, "main");
            let start = Instant::now();
            while seen(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") == "0" {
                if done.load(Ordering::Relaxed) || start.elapsed() > Duration::from_secs(20) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let waited = !done.load(Ordering::Relaxed);
            execute(&mut b, "COMMIT");
            assert!(waited, "the statement does not wait");
        });
        ready.recv().expect("lock");
        let outputs = a.simple_query(statement);
        done.store(true, Ordering::Relaxed);
        outputs.expect(statement).into_iter().flat_map(|o| o.notices).map(|n| n.message).collect()
    })
}

/// The rows of `log` are written, with what that sets off, and only then is the sequence `s` locked.
fn writes_before_a_lock(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE TABLE log (n serial, p int)",
        "CREATE TABLE out (m bigint)",
        "CREATE TABLE later (p int)",
        "CREATE FUNCTION effects() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN
           PERFORM pg_notify('c', new.p::text), pg_advisory_lock(7), set_config('x.seen', current_setting('x.seen') || '.', false);
           PERFORM lo_from_bytea(0, '\\x00');
           RAISE NOTICE 'row %', new.n;
           RETURN new; END$$",
        "CREATE TRIGGER effects BEFORE INSERT ON log FOR EACH ROW EXECUTE FUNCTION effects()",
        "CREATE FUNCTION deferred() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN
           INSERT INTO later VALUES (new.p); RETURN NULL; END$$",
        "CREATE CONSTRAINT TRIGGER deferred AFTER INSERT ON log DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW EXECUTE FUNCTION deferred()",
        "SELECT set_config('x.seen', '', false)",
    ] {
        execute(&mut s, sql);
    }
    s
}

const WRITE_THEN_LOCK: &str = "WITH w AS (INSERT INTO log (p) VALUES (1) RETURNING p)
                               INSERT INTO out SELECT nextval('s') FROM w";
const CHANGE_S: &str = "ALTER SEQUENCE s INCREMENT BY 10";

#[test]
fn a_statement_run_again_after_writing_writes_once() {
    for (before, after) in [
        (vec![], vec![]),
        (vec!["BEGIN"], vec!["COMMIT"]),
        (vec!["BEGIN", "INSERT INTO out VALUES (0)", "DELETE FROM out", "SAVEPOINT s"], vec!["RELEASE s", "COMMIT"]),
    ] {
        let db = Database::in_memory().expect("create");
        let mut a = writes_before_a_lock(&db);
        execute(&mut a, "LISTEN c");
        for sql in &before {
            execute(&mut a, sql);
        }
        let notices = run_across_a_change(&db, &mut a, CHANGE_S, WRITE_THEN_LOCK);
        assert_eq!(notices, ["row 1"], "{before:?}");
        for sql in &after {
            execute(&mut a, sql);
        }
        let counts = seen(&mut a, "SELECT (SELECT count(*) FROM log), (SELECT max(n) FROM log), (SELECT count(*) FROM out),
                                   (SELECT count(*) FROM later), currval('log_n_seq'), current_setting('x.seen'),
                                   (SELECT count(*) FROM pg_largeobject_metadata), (SELECT last_value FROM s)");
        assert_eq!(counts, "1|1|1|1|1|.|1|1", "{before:?}");
        assert_eq!(a.take_notifications().len(), 1, "{before:?}");
        // One acquisition, one release.
        assert_eq!(seen(&mut a, "SELECT pg_advisory_unlock(7)"), "t");
        assert_eq!(seen(&mut a, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'"), "0");
    }
}

/// An exception block does not catch the server's own signal to run the statement again.
#[test]
fn a_handler_does_not_see_the_restart() {
    let db = Database::in_memory().expect("create");
    let mut a = writes_before_a_lock(&db);
    let block = format!("DO $$BEGIN INSERT INTO log (p) VALUES (5); BEGIN {WRITE_THEN_LOCK};
                 EXCEPTION WHEN others THEN RAISE EXCEPTION 'caught %', sqlerrm; END; END$$");
    run_across_a_change(&db, &mut a, CHANGE_S, &block);
    assert_eq!(seen(&mut a, "SELECT (SELECT count(*) FROM out), (SELECT count(*) FROM log)"), "1|2");
}

/// SET and set_config of a DO block or a procedure take effect once, also where it ends no transaction.
#[test]
fn a_do_block_or_procedure_changes_settings_once() {
    let body = "BEGIN PERFORM set_config('x.seen', current_setting('x.seen') || '.', false);
                  INSERT INTO log (p) VALUES (5); WITH w AS (INSERT INTO log (p) VALUES (1) RETURNING p)
                  INSERT INTO out SELECT nextval('s') FROM w; END";
    for statement in [format!("DO $${body}$$"), "CALL run()".to_string()] {
        let db = Database::in_memory().expect("create");
        let mut a = writes_before_a_lock(&db);
        execute(&mut a, "DROP TRIGGER effects ON log");
        execute(&mut a, &format!("CREATE PROCEDURE run() LANGUAGE plpgsql AS $${body}$$"));
        run_across_a_change(&db, &mut a, CHANGE_S, &statement);
        assert_eq!(seen(&mut a, "SELECT current_setting('x.seen'), (SELECT count(*) FROM log)"), ".|2", "{statement}");
    }
}

/// A statement of a function that has written nothing is run again by itself. Its settings and notices,
/// also those already sent ahead of the lock wait, still happen once.
#[test]
fn a_statement_of_a_function_run_again_acts_once() {
    let db = Database::in_memory().expect("create");
    let mut a = writes_before_a_lock(&db);
    for sql in [
        "CREATE FUNCTION noisy() RETURNS int LANGUAGE plpgsql AS $$BEGIN RAISE NOTICE 'noisy'; RETURN 1; END$$",
        "CREATE FUNCTION run() RETURNS void LANGUAGE plpgsql AS $$BEGIN
           RAISE NOTICE 'first'; INSERT INTO later VALUES (0);
           PERFORM noisy(), set_config('x.seen', current_setting('x.seen') || '.', false), nextval('s');
           RAISE NOTICE 'last'; END$$",
    ] {
        execute(&mut a, sql);
    }
    let ahead = Rc::new(RefCell::new(Vec::new()));
    let sink = ahead.clone();
    a.set_notice_sink(Some(Rc::new(move |notices: Vec<PgError>| {
        sink.borrow_mut().extend(notices.into_iter().map(|n| n.message))
    })));
    let after = run_across_a_change(&db, &mut a, CHANGE_S, "SELECT run()");
    let mut notices = ahead.take();
    notices.extend(after);
    assert_eq!(notices, ["first", "noisy", "last"]);
    assert_eq!(seen(&mut a, "SELECT current_setting('x.seen')"), ".");
}

/// After a procedure or DO block has committed, the statement that has to start again is undone and run again
/// by itself, also when it has written rows.
#[test]
fn a_statement_after_a_commit_is_run_again() {
    let db = Database::in_memory().expect("create");
    let mut a = writes_before_a_lock(&db);
    let block = format!("DO $$BEGIN INSERT INTO log (p) VALUES (5); COMMIT; {WRITE_THEN_LOCK}; END$$");
    let notices = run_across_a_change(&db, &mut a, CHANGE_S, &block);
    assert_eq!(notices, ["row 1", "row 2"]);
    assert_eq!(seen(&mut a, "SELECT (SELECT count(*) FROM log), (SELECT count(*) FROM out),
                             (SELECT count(*) FROM later), current_setting('x.seen')"), "2|1|2|..");
}

/// PostgreSQL locks what all queries of a rewritten statement use before it runs the first. The action of an
/// UPDATE rule reads the table and runs first; only the update itself has to wait for the index.
#[test]
fn a_rule_action_runs_once() {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE TABLE src (i int, v int)");
    execute(&mut a, "CREATE TABLE lg (i int, n serial)");
    execute(&mut a, "CREATE RULE r AS ON UPDATE TO src DO INSERT INTO lg VALUES (new.i)");
    execute(&mut a, "INSERT INTO src VALUES (1, 0), (2, 0)");
    for (n, block) in [false, true].into_iter().enumerate() {
        if block {
            execute(&mut a, "BEGIN");
        }
        run_across_a_change(&db, &mut a, &format!("CREATE INDEX by_i{n} ON src (i)"), "UPDATE src SET v = v + 1");
        if block {
            execute(&mut a, "COMMIT");
        }
        let logged = (n + 1) * 2;
        assert_eq!(seen(&mut a, "SELECT count(*), max(n) FROM lg"), format!("{logged}|{logged}"));
    }
    assert_eq!(seen(&mut a, "SELECT count(*) FROM src WHERE v = 2"), "2");
}
