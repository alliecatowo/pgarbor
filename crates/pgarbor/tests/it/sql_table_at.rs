//! `pgarbor_table_at(branch, table)`: reading a table of another branch from plain SQL.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, state: &str, message: &str) {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (state, message), "{sql}");
}

fn int(v: i32) -> Datum {
    Datum::Int4(v)
}

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TYPE mood AS ENUM ('ok', 'bad')");
    execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY, m mood)");
    execute(&mut main, "INSERT INTO t VALUES (1, 'ok'), (2, 'bad')");
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    (db, main)
}

#[test]
fn reads_the_other_branch_with_its_columns() {
    let (db, mut main) = setup();
    let mut dev = session(&db, "dev");
    execute(&mut dev, "DELETE FROM t WHERE id = 2");
    execute(&mut dev, "ALTER TABLE t ADD COLUMN extra int DEFAULT 7");
    let got = rows(&mut main, "SELECT id, extra FROM pgarbor_table_at('dev', 't')");
    assert_eq!(got, vec![vec![int(1), int(7)]]);
    let joined = rows(&mut main, "SELECT t.id FROM t LEFT JOIN pgarbor_table_at('dev', 'public.t') d USING (id) WHERE d.id IS NULL");
    assert_eq!(joined, vec![vec![int(2)]]);
    assert_eq!(rows(&mut main, "SELECT count(m) FROM pgarbor_table_at('dev', 't')"), vec![vec![Datum::Int8(1)]]);
    // Uncommitted work on the other branch is not visible, and many rows arrive.
    execute(&mut dev, "BEGIN");
    execute(&mut dev, "INSERT INTO t SELECT g, 'ok' FROM generate_series(10, 2500) g");
    assert_eq!(rows(&mut main, "SELECT count(*) FROM pgarbor_table_at('dev', 't')"), vec![vec![Datum::Int8(1)]]);
    execute(&mut dev, "COMMIT");
    assert_eq!(rows(&mut main, "SELECT count(*) FROM pgarbor_table_at('dev', 't')"), vec![vec![Datum::Int8(2492)]]);
}

#[test]
fn refusals() {
    let (db, mut main) = setup();
    let mut dev = session(&db, "dev");
    execute(&mut dev, "DROP TABLE t");
    fails(&mut main, "SELECT * FROM pgarbor_table_at('dev', 't')", "42P01", "relation \"t\" does not exist on branch \"dev\"");
    fails(
        &mut main,
        "SELECT * FROM pgarbor_table_at('main', 't')",
        "22023",
        "pgarbor_table_at cannot read the current branch \"main\"",
    );
    assert!(main.simple_query("SELECT * FROM pgarbor_table_at('nope', 't')").is_err());
    assert!(main.simple_query("SELECT * FROM pgarbor_table_at('dev', 't; DROP TABLE t')").is_err());
    assert!(main.simple_query("SELECT pgarbor_table_at('dev', 't')").is_err());
}

#[test]
fn privileges_and_row_security_of_that_branch() {
    let (db, mut main) = setup();
    execute(&mut main, "CREATE ROLE reader");
    execute(&mut main, "SELECT pgarbor_create_branch('guarded')");
    let mut guarded = session(&db, "guarded");
    execute(&mut main, "GRANT SELECT ON t TO reader");
    execute(&mut main, "SET ROLE reader");
    fails(&mut main, "SELECT * FROM pgarbor_table_at('guarded', 't')", "42501", "permission denied for table t");
    execute(&mut guarded, "GRANT SELECT ON t TO reader");
    execute(&mut guarded, "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    execute(&mut guarded, "CREATE POLICY p ON t USING (id = 2)");
    assert_eq!(rows(&mut main, "SELECT id FROM pgarbor_table_at('guarded', 't')"), vec![vec![int(2)]]);
}

#[test]
fn session_settings_reach_the_row_policy() {
    let (_db, mut main) = setup();
    execute(&mut main, "CREATE ROLE tenant");
    execute(&mut main, "GRANT SELECT ON t TO tenant");
    execute(&mut main, "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    execute(&mut main, "CREATE POLICY p ON t USING (id = current_setting('app.tenant')::int)");
    execute(&mut main, "SELECT pgarbor_create_branch('copy')");
    execute(&mut main, "SET ROLE tenant");
    execute(&mut main, "SET app.tenant = '2'");
    assert_eq!(rows(&mut main, "SELECT id FROM pgarbor_table_at('copy', 't')"), vec![vec![int(2)]]);
}

#[test]
fn a_table_changed_after_planning_is_refused() {
    let (db, mut main) = setup();
    let mut dev = session(&db, "dev");
    execute(&mut main, "PREPARE q AS SELECT * FROM pgarbor_table_at('dev', 't')");
    execute(&mut main, "CREATE VIEW v AS SELECT id FROM pgarbor_table_at('dev', 't')");
    assert_eq!(rows(&mut main, "SELECT * FROM v ORDER BY id"), vec![vec![int(1)], vec![int(2)]]);
    execute(&mut dev, "ALTER TABLE t RENAME COLUMN id TO key");
    execute(&mut dev, "ALTER TABLE t ADD COLUMN id int DEFAULT 9");
    assert!(main.simple_query("EXECUTE q").is_err());
    assert!(main.simple_query("SELECT * FROM v").is_err());
}

#[test]
fn a_prepared_read_refuses_a_sibling_that_takes_the_name() {
    let (db, mut main) = setup();
    execute(&mut main, "SELECT pgarbor_create_branch('sibling')");
    for branch in ["dev", "sibling"] {
        let mut s = session(&db, branch);
        execute(&mut s, "CREATE TABLE u(id int)");
        execute(&mut s, &format!("INSERT INTO u VALUES (length('{branch}'))"));
    }
    execute(&mut main, "PREPARE q AS SELECT * FROM pgarbor_table_at('dev', 'u')");
    assert_eq!(rows(&mut main, "EXECUTE q"), vec![vec![int(3)]]);
    execute(&mut main, "SELECT pgarbor_rename_branch('dev', 'old')");
    execute(&mut main, "SELECT pgarbor_rename_branch('sibling', 'dev')");
    fails(&mut main, "EXECUTE q", "0A000", "columns of \"\"public\".\"u\"\" on branch \"dev\" changed after the statement was planned");
}

#[test]
fn a_branch_reader_takes_no_connection_slot() {
    use std::time::{Duration, Instant};

    let (db, mut main) = setup();
    execute(&mut main, "CREATE ROLE limited LOGIN");
    execute(&mut main, "GRANT SELECT ON t TO limited");
    execute(&mut main, "SELECT pgarbor_delete_branch('dev')");
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    let mut dev = session(&db, "dev");
    let limited = |branch: &str| {
        db.session(branch, SessionOptions { user: "limited".into(), ..SessionOptions::default() })
    };
    // With the reader: one session of the role on 'dev', and two in the database.
    for (limit, unlimit) in [
        ("ALTER ROLE limited CONNECTION LIMIT 1", "ALTER ROLE limited CONNECTION LIMIT -1"),
        ("ALTER DATABASE postgres CONNECTION LIMIT 2", "ALTER DATABASE postgres CONNECTION LIMIT -1"),
    ] {
        execute(&mut dev, limit);
        execute(&mut dev, "BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
        let thread_db = db.clone();
        let worker = std::thread::spawn(move || {
            let opts = SessionOptions { user: "limited".into(), ..SessionOptions::default() };
            let mut caller = thread_db.session("main", opts).expect("caller");
            rows(&mut caller, "SELECT count(*) FROM pgarbor_table_at('dev', 't')")
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !db.engine().sessions().all().iter().any(|s| {
            s.internal && s.activity().wait.is_some_and(|w| w.event_type == "Lock")
        }) {
            assert!(Instant::now() < deadline, "internal reader must block on the table lock");
            std::thread::sleep(Duration::from_millis(1));
        }
        let login = limited("dev").map(drop);
        execute(&mut dev, "COMMIT");
        assert_eq!(worker.join().expect("reader finished"), vec![vec![Datum::Int8(2)]]);
        login.expect(limit);
        execute(&mut dev, unlimit);
    }
}

#[test]
fn a_lock_cycle_across_branches_is_a_deadlock() {
    use std::sync::{Arc, Barrier};

    let (db, main) = setup();
    drop(main);
    let locked = Arc::new(Barrier::new(2));
    let workers: Vec<_> = [("main", "dev"), ("dev", "main")]
        .into_iter()
        .map(|(own, other)| {
            let (db, locked) = (db.clone(), locked.clone());
            std::thread::spawn(move || {
                let mut s = session(&db, own);
                // The timeout only keeps an undetected cycle from hanging the test.
                execute(&mut s, "SET deadlock_timeout = 50; SET statement_timeout = '20s'");
                execute(&mut s, "BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
                locked.wait();
                let read = s.simple_query(&format!("SELECT * FROM pgarbor_table_at('{other}', 't')"));
                execute(&mut s, "ROLLBACK");
                read.map(drop).map_err(|e| (e.sqlstate.code().to_string(), e.message.clone()))
            })
        })
        .collect();
    let mut results: Vec<_> = workers.into_iter().map(|w| w.join().expect("session finished")).collect();
    results.sort();
    // One side is the victim; the other may be too if both checked before either rolled back.
    let deadlock = ("40P01".to_string(), "deadlock detected".to_string());
    assert!(results.iter().all(|r| r.as_ref().err().is_none_or(|e| *e == deadlock)), "{results:?}");
    assert!(results.iter().any(|r| r.is_err()), "{results:?}");
}

#[test]
fn cancel_interrupts_a_blocked_branch_reader() {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    let (db, mut main) = setup();
    let mut dev = session(&db, "dev");
    execute(&mut dev, "BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    let dev_pid = dev.pid();
    let (send_token, receive_token) = channel();
    let (send_result, receive_result) = channel();
    let thread_db = db.clone();
    let worker = std::thread::spawn(move || {
        let mut caller = session(&thread_db, "main");
        send_token.send(caller.cancel_token()).expect("send token");
        let e = caller.simple_query("SELECT * FROM pgarbor_table_at('dev', 't')").expect_err("cancelled read");
        send_result.send(e.sqlstate.code().to_string()).expect("send result");
    });
    let token = receive_token.recv_timeout(Duration::from_secs(30)).expect("reader started");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !db.engine().sessions().all().iter().any(|s| {
        s.id.0 != dev_pid && s.branch_name() == "dev" && s.activity().wait.is_some_and(|w| w.event_type == "Lock")
    }) {
        assert!(Instant::now() < deadline, "internal reader must block on the table lock");
        std::thread::sleep(Duration::from_millis(1));
    }
    token.cancel();
    let result = receive_result.recv_timeout(Duration::from_secs(5));
    execute(&mut dev, "ROLLBACK");
    assert_eq!(result.expect("cancel must unblock the read"), "57014");
    worker.join().expect("reader finished");
    assert_eq!(rows(&mut main, "SELECT id FROM pgarbor_table_at('dev', 't') ORDER BY id"), vec![vec![int(1)], vec![int(2)]]);
}

#[test]
fn reads_the_relation_resolved_during_planning_even_with_other_role_defaults() {
    let db=Database::in_memory().expect("database");
    let mut main=session(&db,"main");
    execute(&mut main, "CREATE ROLE reader");
    execute(&mut main, "CREATE SCHEMA shadow; CREATE TABLE public.t(x int); CREATE TABLE shadow.t(x int)");
    execute(&mut main, "INSERT INTO public.t VALUES(1); INSERT INTO shadow.t VALUES(2)");
    execute(&mut main, "GRANT USAGE ON SCHEMA shadow TO reader; GRANT SELECT ON public.t, shadow.t TO reader");
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    let mut dev=session(&db,"dev");
    execute(&mut dev, "ALTER ROLE reader SET search_path=shadow");
    execute(&mut main, "SET ROLE reader");
    assert_eq!(rows(&mut main,"SELECT x FROM pgarbor_table_at('dev', 't')"), vec![vec![int(1)]]);
    execute(&mut main, "PREPARE q AS SELECT x FROM pgarbor_table_at('dev','t')");
    execute(&mut dev, "DROP TABLE public.t; CREATE TABLE public.t(x int); INSERT INTO public.t VALUES(9); GRANT SELECT ON public.t TO reader");
    assert_eq!(main.simple_query("EXECUTE q").expect_err("replaced relation").sqlstate.code(), "0A000");
}

#[test]
fn branch_reader_preserves_session_and_current_roles() {
    let (db, mut main) = setup();
    execute(&mut main, "CREATE ROLE login_role LOGIN; CREATE ROLE effective_role; GRANT effective_role TO login_role");
    execute(&mut main, "GRANT SELECT ON t TO effective_role; ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    execute(&mut main, "CREATE POLICY p ON t USING (session_user = 'login_role' AND current_user = 'effective_role' AND id = 2)");
    execute(&mut main, "SELECT pgarbor_create_branch('roles')");
    let mut caller = db.session("main", pgarbor::SessionOptions { user: "login_role".into(), ..Default::default() }).expect("login role");
    execute(&mut caller, "SET ROLE effective_role");
    assert_eq!(rows(&mut caller, "SELECT id FROM pgarbor_table_at('roles', 't')"), vec![vec![int(2)]]);
    let mut dest = session(&db, "roles");
    execute(&mut dest, "ALTER ROLE login_role SET role=effective_role");
    execute(&mut dest, "CREATE POLICY login_policy ON t USING (session_user = 'login_role' AND current_user = 'login_role' AND id = 1)");
    execute(&mut caller, "SET ROLE NONE");
    assert_eq!(rows(&mut caller, "SELECT id FROM pgarbor_table_at('roles', 't')"), vec![vec![int(1)]]);
    execute(&mut caller, "SET ROLE effective_role");
    execute(&mut dest, "REVOKE effective_role FROM login_role");
    assert_eq!(caller.simple_query("SELECT id FROM pgarbor_table_at('roles', 't')").expect_err("destination membership").sqlstate.code(), "42501");
}

#[test]
fn a_row_limit_stops_the_branch_reader() {
    let (db, mut main) = setup();
    let mut dev = session(&db, "dev");
    // Row 2000 cannot be computed: only a read that stops before it succeeds.
    execute(&mut dev, "INSERT INTO t SELECT g, 'ok' FROM generate_series(3, 2500) g");
    execute(&mut dev, "CREATE VIEW v AS SELECT 10 / (id - 2000) AS x FROM t");
    execute(&mut main, "CREATE VIEW v AS SELECT 0 AS x");
    execute(&mut main, "BEGIN");
    assert_eq!(rows(&mut main, "SELECT * FROM pgarbor_table_at('dev', 'v') LIMIT 1"), vec![vec![int(0)]]);
    // The reader is gone with the statement, so its lock on the other branch is too.
    execute(&mut dev, "SET lock_timeout = '5s'");
    execute(&mut dev, "DROP VIEW v");
    execute(&mut main, "COMMIT");
    execute(&mut dev, "CREATE VIEW v AS SELECT 10 / (id - 2000) AS x FROM t");
    fails(&mut main, "SELECT count(*) FROM pgarbor_table_at('dev', 'v')", "22012", "division by zero");
}

#[test]
fn an_error_on_a_later_row_waits_until_that_row_is_asked_for() {
    let (db, mut main) = setup();
    let mut dev = session(&db, "dev");
    execute(&mut dev, "CREATE VIEW v AS SELECT 10 / (2 - id) AS x FROM t");
    execute(&mut main, "CREATE VIEW v AS SELECT 0 AS x");
    assert_eq!(rows(&mut main, "SELECT * FROM pgarbor_table_at('dev', 'v') LIMIT 1"), vec![vec![int(10)]]);
    fails(&mut main, "SELECT * FROM pgarbor_table_at('dev', 'v') LIMIT 2", "22012", "division by zero");
}
