//! A READ COMMITTED statement that waited for a lock while others changed the catalog is run again. The attempt
//! given up leaves nothing behind: PostgreSQL, which does not run it again, does everything once.
use crate::support::{execute, rows, seen, session};
use pgarbor::{Database, Session};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

static CHANGES: AtomicU32 = AtomicU32::new(0);

/// Run `statement` in `a` while `b` holds `lock` with a change of `table` uncommitted, so that `a` waits for it
/// wherever it first needs that lock, and finds the table changed. Returns the statement's notices.
fn run_across_a_change(db: &Database, a: &mut Session, table: &str, lock: &str, statement: &str) -> Vec<String> {
    let (locked, ready) = std::sync::mpsc::channel();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let done = &done;
        scope.spawn(move || {
            let mut b = session(db, "main");
            execute(&mut b, "BEGIN");
            execute(&mut b, &format!("LOCK TABLE {table} IN {lock} MODE"));
            let column = CHANGES.fetch_add(1, Ordering::Relaxed);
            execute(&mut b, &format!("ALTER TABLE {table} ADD COLUMN extra{column} int"));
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

/// A child row is written, its triggers fire, and only then is the referenced table locked.
fn child_with_effects(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE TABLE parent (id int PRIMARY KEY)",
        "INSERT INTO parent VALUES (1)",
        "CREATE TABLE child (n serial, p int REFERENCES parent)",
        "CREATE TABLE log (n serial, p int)",
        "CREATE TABLE later (p int)",
        "CREATE FUNCTION effects() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN
           INSERT INTO log (p) VALUES (new.p);
           PERFORM pg_notify('c', new.p::text), pg_advisory_lock(7), set_config('x.seen', current_setting('x.seen', true) || '.', false);
           RAISE NOTICE 'child %', new.n;
           RETURN new; END$$",
        "CREATE TRIGGER effects BEFORE INSERT ON child FOR EACH ROW EXECUTE FUNCTION effects()",
        "CREATE FUNCTION deferred() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN
           INSERT INTO later VALUES (new.p); RETURN NULL; END$$",
        "CREATE CONSTRAINT TRIGGER deferred AFTER INSERT ON child DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW EXECUTE FUNCTION deferred()",
    ] {
        execute(&mut s, sql);
    }
    s
}

fn counts(s: &mut Session) -> String {
    seen(s, "SELECT (SELECT count(*) FROM child), (SELECT count(*) FROM log), (SELECT count(*) FROM later),
                    (SELECT max(n) FROM child), (SELECT max(n) FROM log), currval('child_n_seq'), lastval(),
                    current_setting('x.seen')")
}

#[test]
fn a_statement_run_again_after_writing_writes_once() {
    for (before, after) in [
        (vec![], vec![]),
        (vec!["BEGIN"], vec!["COMMIT"]),
        (vec!["BEGIN", "INSERT INTO log (p) VALUES (0)", "DELETE FROM log", "SAVEPOINT s"], vec!["RELEASE s", "COMMIT"]),
    ] {
        let db = Database::in_memory().expect("create");
        let mut a = child_with_effects(&db);
        execute(&mut a, "LISTEN c");
        execute(&mut a, "SELECT set_config('x.seen', '', false)");
        for sql in &before {
            execute(&mut a, sql);
        }
        // The deletion of the row written before takes a number of the log.
        let logged = if before.len() > 1 { 2 } else { 1 };
        let notices = run_across_a_change(&db, &mut a, "parent", "ACCESS EXCLUSIVE", "INSERT INTO child (p) VALUES (1)");
        assert_eq!(notices, ["child 1"], "{before:?}");
        for sql in &after {
            execute(&mut a, sql);
        }
        assert_eq!(counts(&mut a), format!("1|1|1|1|{logged}|1|{logged}|."), "{before:?}");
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
    let mut a = child_with_effects(&db);
    execute(&mut a, "SELECT set_config('x.seen', '', false)");
    let block = "DO $$BEGIN INSERT INTO log (p) VALUES (5); BEGIN INSERT INTO child (p) VALUES (1);
                 EXCEPTION WHEN others THEN RAISE EXCEPTION 'caught %', sqlerrm; END; END$$";
    run_across_a_change(&db, &mut a, "parent", "ACCESS EXCLUSIVE", block);
    assert_eq!(seen(&mut a, "SELECT (SELECT count(*) FROM child), (SELECT count(*) FROM log)"), "1|2");
}

/// PostgreSQL locks what all queries of a rewritten statement use before it runs the first.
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
        run_across_a_change(&db, &mut a, "src", "EXCLUSIVE", "UPDATE src SET v = v + 1");
        if block {
            execute(&mut a, "COMMIT");
        }
        let logged = (n + 1) * 2;
        assert_eq!(seen(&mut a, "SELECT count(*), max(n) FROM lg"), format!("{logged}|{logged}"));
    }
    assert_eq!(rows(&mut a, "SELECT count(*) FROM src WHERE v = 2"), [[pgarbor_types::Datum::Int8(2)]]);
}
