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
    across_a_change(db, a, change, statement).expect(statement)
}

/// [`run_across_a_change`] for a statement that may fail: its notices, or the error's message.
fn across_a_change(db: &Database, a: &mut Session, change: &str, statement: &str) -> Result<Vec<String>, String> {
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
        let outputs = outputs.map_err(|e: PgError| e.message.clone())?;
        Ok(outputs.into_iter().flat_map(|o| o.notices).map(|n| n.message.clone()).collect())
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

#[test]
fn a_statement_run_again_counts_its_rows_once() {
    let db = Database::in_memory().expect("create");
    let mut a = writes_before_a_lock(&db);
    execute(&mut a, "BEGIN");
    run_across_a_change(&db, &mut a, CHANGE_S, WRITE_THEN_LOCK);
    let counted = "SELECT string_agg(relname || ' ' || n_tup_ins, ', ' ORDER BY relname) FROM pg_stat_xact_user_tables
                   WHERE n_tup_ins > 0";
    assert_eq!(seen(&mut a, counted), "log 1, out 1");
    execute(&mut a, "COMMIT");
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
        sink.borrow_mut().extend(notices.into_iter().map(|n| n.message.clone()))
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

/// Wait until `watcher` sees a request for `wanted` (a condition on `pg_locks`) that is not granted.
fn waits_for(watcher: &mut Session, done: &AtomicBool, wanted: &str) -> bool {
    let waiting = format!("SELECT count(*) FROM pg_locks WHERE NOT granted AND {wanted}");
    let start = Instant::now();
    while seen(watcher, &waiting) == "0" {
        if done.load(Ordering::Relaxed) || start.elapsed() > Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// How often the session holds the lock `unlock` releases.
fn held(s: &mut Session, unlock: &str) -> usize {
    (0..).take_while(|_| seen(s, &format!("SELECT {unlock}")) == "t").count()
}

/// Calls `work()`, writes its result and only then locks the sequence `s`.
const WORK_THEN_LOCK: &str = "WITH w AS (INSERT INTO log (p) VALUES (work()) RETURNING p)
                              INSERT INTO out SELECT nextval('s') FROM w";

fn work(body: &str) -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    for sql in ["CREATE SEQUENCE s", "CREATE TABLE log (p int)", "CREATE TABLE out (m bigint)", "CREATE TABLE flag (f int)"] {
        execute(&mut a, sql);
    }
    execute(&mut a, &format!("CREATE FUNCTION work() RETURNS int LANGUAGE plpgsql AS $$BEGIN {body}; RETURN 1; END$$"));
    (db, a)
}

/// A lock the attempt given up took and released again can be another session's by now: it is taken again.
#[test]
fn a_released_advisory_lock_is_taken_again() {
    for lock in ["PERFORM pg_advisory_lock(8)", "IF NOT pg_try_advisory_lock(8) THEN PERFORM pg_advisory_lock(8); END IF"] {
        let (db, mut a) = work(&format!(
            "{lock}; INSERT INTO flag SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted
               AND pid = pg_backend_pid(); PERFORM pg_advisory_unlock(8)"
        ));
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let (locked, ready) = std::sync::mpsc::channel();
            let (db, done) = (&db, &done);
            scope.spawn(move || {
                let mut b = session(db, "main");
                let mut watcher = session(db, "main");
                execute(&mut b, "BEGIN");
                execute(&mut b, CHANGE_S);
                locked.send(()).expect("statement");
                let first = waits_for(&mut watcher, done, "locktype = 'relation'");
                execute(&mut b, "SELECT pg_advisory_lock(8)");
                execute(&mut b, "COMMIT");
                let again = waits_for(&mut watcher, done, "locktype = 'advisory'");
                execute(&mut b, "SELECT pg_advisory_unlock(8)");
                assert!(first, "the statement does not wait");
                assert!(again, "the lock is not asked for again");
            });
            ready.recv().expect("lock");
            let outcome = a.simple_query(WORK_THEN_LOCK);
            done.store(true, Ordering::Relaxed);
            outcome.expect("statement");
        });
        assert_eq!(seen(&mut a, "SELECT string_agg(f::text, ',') FROM flag"), "1", "{lock}");
        assert_eq!(held(&mut a, "pg_advisory_unlock(8)"), 0, "{lock}");
    }
}

/// What the session holds afterwards is what one execution would leave it: counts, both modes, locks held
/// before the statement, and `pg_advisory_unlock_all`.
#[test]
fn a_statement_run_again_counts_advisory_locks_once() {
    let body = "INSERT INTO flag VALUES (pg_advisory_unlock(1)::int);
                PERFORM pg_advisory_lock(1), pg_advisory_lock(1), pg_advisory_lock(2), pg_advisory_lock_shared(3);
                INSERT INTO flag VALUES (pg_advisory_unlock(1)::int);
                PERFORM pg_try_advisory_lock(1), pg_advisory_lock(4), pg_advisory_xact_lock(5);
                INSERT INTO flag VALUES (pg_advisory_unlock(4)::int)";
    let everything = "PERFORM pg_advisory_unlock_all(), pg_advisory_lock(1), pg_advisory_lock(4)";
    for (body, expected, flags) in [(body, [2, 1, 1, 0], "111"), (everything, [1, 0, 0, 1], "")] {
        for block in [false, true] {
            let (db, mut a) = work(body);
            execute(&mut a, "SELECT pg_advisory_lock(1), pg_advisory_lock(9)");
            if block {
                execute(&mut a, "BEGIN");
            }
            run_across_a_change(&db, &mut a, CHANGE_S, WORK_THEN_LOCK);
            if block {
                execute(&mut a, "COMMIT");
            }
            let counts = [
                held(&mut a, "pg_advisory_unlock(1)"),
                held(&mut a, "pg_advisory_unlock(2)"),
                held(&mut a, "pg_advisory_unlock_shared(3)"),
                held(&mut a, "pg_advisory_unlock(4)"),
            ];
            assert_eq!(counts, expected, "{body} {block}");
            assert_eq!(held(&mut a, "pg_advisory_unlock(9)"), usize::from(!body.contains("unlock_all")), "{body}");
            assert_eq!(seen(&mut a, "SELECT coalesce(string_agg(f::text, ''), '') FROM flag"), flags);
            assert_eq!(seen(&mut a, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'"), "0");
        }
    }
}

/// The second attempt takes another path. What only the first asked for is not held afterwards, what it
/// released and the second keeps is held again, and its spare lock is not the second's to release.
#[test]
fn an_advisory_lock_only_the_abandoned_attempt_took_is_not_kept() {
    let body = "IF EXISTS (SELECT FROM flag) THEN
                  IF pg_advisory_unlock(10) THEN RAISE EXCEPTION 'released a lock it does not have'; END IF;
                ELSE
                  PERFORM pg_advisory_lock(10), pg_advisory_lock_shared(11), pg_advisory_xact_lock(12),
                          pg_advisory_unlock(13);
                END IF";
    let change = format!("{CHANGE_S}; INSERT INTO flag VALUES (1)");
    for block in [false, true] {
        let (db, mut a) = work(body);
        execute(&mut a, "SELECT pg_advisory_lock(13)");
        if block {
            execute(&mut a, "BEGIN");
        }
        run_across_a_change(&db, &mut a, &change, WORK_THEN_LOCK);
        assert_eq!(seen(&mut a, "SELECT string_agg(objid::text, ',') FROM pg_locks WHERE locktype = 'advisory'"), "13");
        if block {
            execute(&mut a, "COMMIT");
        }
        assert_eq!(held(&mut a, "pg_advisory_unlock(13)"), 1, "{block}");
    }
}

/// An attempt that replays only part of what the one before it drew leaves the order of the rest alone.
#[test]
fn sequences_keep_their_order_over_three_attempts() {
    let (db, mut a) = work(
        "INSERT INTO got VALUES (nextval('x')), (nextval('y'));
         PERFORM nextval('z'), setval('z', 50);
         INSERT INTO got VALUES (nextval('z'));
         IF EXISTS (SELECT FROM flag) THEN PERFORM pg_advisory_xact_lock(99); WITH o AS (INSERT INTO other VALUES (1) RETURNING p)
           INSERT INTO other SELECT nextval('first') FROM o; END IF;
         INSERT INTO got VALUES (nextval('x')), (nextval('y')), (nextval('x')), (currval('x')), (currval('y')), (lastval())",
    );
    for sql in ["CREATE SEQUENCE x", "CREATE SEQUENCE y START 100", "CREATE SEQUENCE z", "CREATE SEQUENCE first", "CREATE TABLE other (p int)", "CREATE TABLE got (v bigint)"] {
        execute(&mut a, sql);
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (locked, ready) = std::sync::mpsc::channel();
        let (db, done) = (&db, &done);
        scope.spawn(move || {
            // The first attempt waits for `s`, at the end. The second is stopped half way, while `first` changes.
            let mut b = session(db, "main");
            let mut gate = session(db, "main");
            let mut watcher = session(db, "main");
            execute(&mut gate, "SELECT pg_advisory_lock(99)");
            execute(&mut b, "BEGIN");
            execute(&mut b, &format!("{CHANGE_S}; INSERT INTO flag VALUES (1)"));
            locked.send(()).expect("statement");
            let first = waits_for(&mut watcher, done, "relation = 's'::regclass");
            execute(&mut b, "COMMIT");
            let second = waits_for(&mut watcher, done, "locktype = 'advisory'");
            execute(&mut b, "BEGIN");
            execute(&mut b, "ALTER SEQUENCE first INCREMENT BY 10");
            execute(&mut gate, "SELECT pg_advisory_unlock(99)");
            let third = waits_for(&mut watcher, done, "relation = 'first'::regclass");
            execute(&mut b, "COMMIT");
            assert!(first && second && third, "{first} {second} {third}");
        });
        ready.recv().expect("lock");
        let outcome = a.simple_query(WORK_THEN_LOCK);
        done.store(true, Ordering::Relaxed);
        outcome.expect("statement");
    });
    let got = seen(&mut a, "SELECT string_agg(v::text, ' ') FROM got");
    assert_eq!(got, "1 100 51 2 101 3 3 101 3");
    // The last sequence moved is `s`, after the function returned.
    let after = "SELECT currval('x'), currval('y'), currval('z'), lastval(), nextval('x'), nextval('y'), nextval('z')";
    assert_eq!(seen(&mut a, after), "3|101|51|1|4|102|52");
}

/// A CHECK of a domain that is replaced leaves their number as it was: a statement bound before, here the action
/// of a rule, that waited for its table must see the new one, also through a domain over that domain.
#[test]
fn a_writer_sees_a_replaced_domain_check() {
    for column in ["d", "over"] {
        let db = Database::in_memory().expect("create");
        let mut a = session(&db, "main");
        for sql in [
            "CREATE DOMAIN d AS int CONSTRAINT loose CHECK (VALUE > 0)",
            "CREATE DOMAIN over AS d",
            &format!("CREATE TABLE t (v {column})"),
            "CREATE TABLE src (i int)",
            "CREATE RULE write AS ON INSERT TO src DO ALSO INSERT INTO t VALUES (5)",
            // It keeps its snapshot across the wait, so only what `t` depends on decides about the binding.
            "BEGIN ISOLATION LEVEL REPEATABLE READ",
        ] {
            execute(&mut a, sql);
        }
        let done = AtomicBool::new(false);
        let outcome = std::thread::scope(|scope| {
            let (locked, ready) = std::sync::mpsc::channel();
            let (db, done) = (&db, &done);
            scope.spawn(move || {
                let mut b = session(db, "main");
                let mut watcher = session(db, "main");
                execute(&mut b, "BEGIN");
                execute(&mut b, "ALTER DOMAIN d DROP CONSTRAINT loose");
                execute(&mut b, "ALTER DOMAIN d ADD CONSTRAINT strict CHECK (VALUE > 10)");
                execute(&mut b, "LOCK TABLE t IN EXCLUSIVE MODE");
                locked.send(()).expect("statement");
                let waited = waits_for(&mut watcher, done, "relation = 't'::regclass");
                execute(&mut b, "COMMIT");
                assert!(waited, "the statement does not wait");
            });
            ready.recv().expect("lock");
            let outcome = a.simple_query("INSERT INTO src VALUES (1)");
            done.store(true, Ordering::Relaxed);
            outcome.map(|_| ())
        });
        assert_eq!(outcome.expect_err(column).sqlstate.code(), "23514", "{column}");
        execute(&mut a, "ROLLBACK");
        assert_eq!(seen(&mut a, "SELECT count(*) FROM t"), "0", "{column}");
    }
}

/// A routine that looks in `pg_locks` for its own advisory locks sees what one execution would have left.
#[test]
fn own_advisory_locks_are_read_as_counted() {
    let mine = |key: u32| {
        format!("EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory' AND objid = {key} AND pid = pg_backend_pid())")
    };
    let body = format!(
        "IF NOT {} THEN PERFORM pg_advisory_lock(8); END IF;
         IF NOT {} THEN PERFORM pg_advisory_xact_lock(7); END IF;
         IF {} THEN PERFORM pg_advisory_unlock(9); END IF",
        mine(8), mine(7), mine(9)
    );
    let (db, mut a) = work(&body);
    execute(&mut a, "SELECT pg_advisory_lock(9)");
    execute(&mut a, "BEGIN");
    run_across_a_change(&db, &mut a, CHANGE_S, WORK_THEN_LOCK);
    let held_now = "SELECT string_agg(objid::text, ',' ORDER BY objid) FROM pg_locks WHERE locktype = 'advisory'";
    assert_eq!(seen(&mut a, held_now), "7,8");
    execute(&mut a, "COMMIT");
    assert_eq!(held(&mut a, "pg_advisory_unlock(8)"), 1);
}

/// The abandoned attempt released a lock held before, another session got it, and the next attempt fails
/// without releasing it: PostgreSQL never let go, so it is taken back, at the latest once it is free.
#[test]
fn a_lock_released_only_by_the_abandoned_attempt_is_taken_back() {
    let body = "IF EXISTS (SELECT FROM flag) THEN RAISE EXCEPTION 'boom'; END IF; PERFORM pg_advisory_unlock(8)";
    let change = format!("{CHANGE_S}; INSERT INTO flag VALUES (1)");
    for gives_up in [false, true] {
        let (db, mut a) = work(body);
        execute(&mut a, "SELECT pg_advisory_lock(8)");
        if gives_up {
            execute(&mut a, "SET lock_timeout = '2s'");
        }
        let done = AtomicBool::new(false);
        let (returned, outcome) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let (locked, ready) = std::sync::mpsc::channel();
            let (db, done, change) = (&db, &done, &change);
            scope.spawn(move || {
                let mut b = session(db, "main");
                let mut watcher = session(db, "main");
                execute(&mut b, "BEGIN");
                execute(&mut b, change);
                locked.send(()).expect("statement");
                let first = waits_for(&mut watcher, done, "locktype = 'relation'");
                // Granted when the attempt releases it.
                execute(&mut b, "SELECT pg_advisory_lock(8)");
                execute(&mut b, "COMMIT");
                let again = waits_for(&mut watcher, done, "locktype = 'advisory'");
                if gives_up {
                    outcome.recv().expect("the statement ends");
                }
                execute(&mut b, "SELECT pg_advisory_unlock(8)");
                assert!(first && again, "{first} {again}");
            });
            ready.recv().expect("lock");
            let error = a.simple_query(WORK_THEN_LOCK).map(|_| ()).expect_err("boom");
            done.store(true, Ordering::Relaxed);
            let _ = returned.send(());
            assert_eq!(error.message, "boom");
        });
        // A statement that ends asks again for what is still owed.
        execute(&mut a, "SELECT 1");
        assert_eq!(held(&mut a, "pg_advisory_unlock(8)"), 1, "{gives_up}");
    }
}

/// What a statement itself has done to the catalog does not keep it from being run again: a later part of it
/// that waited writes with the definition the other session committed (PostgreSQL 18.7's results).
#[test]
fn a_statement_that_has_written_the_catalog_is_run_again() {
    const DO: &str = "DO $$BEGIN CREATE TEMP TABLE tt (z int); INSERT INTO x (a) VALUES (1); END$$";
    const FUNCTION: &str = "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS
        $$BEGIN INSERT INTO x (a) VALUES (1); RETURN 1; END$$";
    const INDEXED: &str = "SELECT a FROM x WHERE a = 1";
    for statement in [DO, "CREATE TABLE c AS SELECT f()", "SELECT f() INTO c", "SELECT g()", "CALL p()"] {
        for (rows, change, check, expected) in [
            (0, "CREATE INDEX xi ON x (a)", INDEXED, Ok("1")),
            (0, "ALTER TABLE x ADD CONSTRAINT ck CHECK (a > 100)", "SELECT count(*) FROM x",
             Err("new row for relation \"x\" violates check constraint \"ck\"")),
            (1, "CREATE UNIQUE INDEX xu ON x (a)", "SELECT count(*) FROM x",
             Err("duplicate key value violates unique constraint \"xu\"")),
        ] {
            let db = Database::in_memory().expect("create");
            let mut a = session(&db, "main");
            for sql in [
                "CREATE TABLE x (a int)",
                FUNCTION,
                "CREATE FUNCTION g() RETURNS void LANGUAGE plpgsql AS
                   $$BEGIN CREATE TABLE made (z int); INSERT INTO x (a) VALUES (1); END$$",
                "CREATE PROCEDURE p() LANGUAGE plpgsql AS
                   $$BEGIN CREATE TEMP TABLE tt (z int); INSERT INTO x (a) VALUES (1); END$$",
            ] {
                execute(&mut a, sql);
            }
            for _ in 0..rows {
                execute(&mut a, "INSERT INTO x VALUES (1)");
            }
            let outcome = across_a_change(&db, &mut a, change, statement);
            assert_eq!(outcome.map(|_| ()), expected.map(|_| ()).map_err(str::to_string), "{statement} {change}");
            execute(&mut a, "SET enable_seqscan = off");
            match expected {
                Ok(found) => assert_eq!(seen(&mut a, check), found, "{statement} {change}"),
                Err(_) => assert_eq!(seen(&mut a, check), rows.to_string(), "{statement} {change}"),
            }
        }
    }
}

/// The same for a later part that reads a table truncated meanwhile: it sees it empty.
#[test]
fn a_statement_that_has_written_the_catalog_sees_a_truncation() {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    for sql in ["CREATE TABLE x (a int)", "INSERT INTO x VALUES (1), (2)", "CREATE TABLE o (a int)"] {
        execute(&mut a, sql);
    }
    let statement = "DO $$BEGIN CREATE TEMP TABLE tt (z int); INSERT INTO o SELECT a FROM x; END$$";
    run_across_a_change(&db, &mut a, "TRUNCATE x", statement);
    assert_eq!(seen(&mut a, "SELECT count(*) FROM o"), "0");
}

/// An attempt given up inside a statement forgets only what it did itself. The restart the statement made
/// before it stays known, so what is drawn from that sequence is drawn anew when the statement starts again.
#[test]
fn a_restarted_sequence_stays_known_when_a_statement_within_is_given_up() {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    for sql in [
        "CREATE SEQUENCE r",
        "CREATE TABLE first (i int)",
        "CREATE TABLE second (i int)",
        "CREATE TABLE late (i int)",
        "CREATE TABLE log (i int)",
        "CREATE TABLE which (name text)",
        "CREATE TABLE noise (i int)",
        "CREATE TABLE drawn (v bigint)",
        "INSERT INTO which VALUES ('first')",
    ] {
        execute(&mut a, sql);
    }
    // The block restarts `r`, reads the table `which` names, draws, runs a statement that writes a row and only
    // then reads `late`, and draws again.
    let block = "DO $$DECLARE n bigint; BEGIN
        ALTER SEQUENCE r RESTART WITH 100;
        EXECUTE 'SELECT count(*) FROM ' || (SELECT name FROM which) INTO n;
        INSERT INTO drawn VALUES (nextval('r'));
        WITH w AS (INSERT INTO log VALUES (1) RETURNING i)
        INSERT INTO noise SELECT length(query_to_xml('SELECT * FROM late', true, true, '')::text) FROM w;
        INSERT INTO drawn VALUES (nextval('r'));
        END$$";

    let done = AtomicBool::new(false);
    let (locked, ready) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let (db, done) = (&db, &done);
        scope.spawn(move || {
            // Each holds what one wait of the block is for and commits a change, so the waiter starts again:
            // the statement in the block, then the whole block, then the statement in the block once more.
            let held = [
                ("first", "INSERT INTO noise VALUES (1)"),
                ("late", "UPDATE which SET name = 'second'"),
                ("second", "INSERT INTO noise VALUES (2)"),
            ];
            let mut holders = held.map(|(table, change)| {
                let mut b = session(db, "main");
                execute(&mut b, "BEGIN");
                execute(&mut b, &format!("LOCK TABLE {table}"));
                execute(&mut b, change);
                (table, b)
            });
            locked.send(()).expect("statement");
            let mut watcher = session(db, "main");
            let waited = holders.each_mut().map(|(table, b)| {
                let waited = waits_for(&mut watcher, done, &format!("relation = '{table}'::regclass"));
                execute(b, "COMMIT");
                waited
            });
            assert_eq!(waited, [true; 3], "the block does not wait where it should");
        });
        ready.recv().expect("locks");
        let outcome = a.simple_query(block);
        done.store(true, Ordering::Relaxed);
        outcome.expect("block");
    });
    assert_eq!(seen(&mut a, "SELECT string_agg(v::text, ',' ORDER BY v) FROM drawn"), "100,101");
}
