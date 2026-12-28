//! Deferred constraint checks: when they fire, what savepoints and exception blocks do to them, and
//! duplicate keys written by concurrent transactions. Expected results are PostgreSQL 18.6's.
use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn code(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn count(s: &mut Session, sql: &str) -> i64 {
    match rows(s, sql)[0][0] {
        Datum::Int8(n) => n,
        ref other => panic!("not a count: {other:?}"),
    }
}

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE p(id int PRIMARY KEY);
         CREATE TABLE c(id int, pid int CONSTRAINT c_fk REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         CREATE TABLE u(id int CONSTRAINT u_key UNIQUE DEFERRABLE INITIALLY DEFERRED, v int)",
    );
    (db, s)
}

#[test]
fn a_failed_check_at_commit_rolls_back_and_leaves_the_session_idle() {
    let (_db, mut s) = setup();
    execute(&mut s, "BEGIN; INSERT INTO c VALUES (1, 7)");
    let (sqlstate, message) = code(&mut s, "COMMIT");
    assert_eq!(sqlstate, "23503");
    assert_eq!(message, "insert or update on table \"c\" violates foreign key constraint \"c_fk\"");
    assert_eq!(s.txn_status(), pgarbor::TxnStatus::Idle);
    assert_eq!(count(&mut s, "SELECT count(*) FROM c"), 0);
    // Nothing of the failed transaction is left to check, and its modes are gone.
    execute(&mut s, "BEGIN; INSERT INTO p VALUES (7); COMMIT");
}

#[test]
fn autocommit_and_implicit_blocks_check_at_their_own_end() {
    let (_db, mut s) = setup();
    assert_eq!(code(&mut s, "INSERT INTO c VALUES (1, 7)").0, "23503");
    assert_eq!(code(&mut s, "INSERT INTO c VALUES (1, 7); SELECT 1").0, "23503");
    execute(&mut s, "INSERT INTO c VALUES (1, 7); INSERT INTO p VALUES (7)");
    assert_eq!(count(&mut s, "SELECT count(*) FROM c"), 1);
}

#[test]
fn rolling_back_to_a_savepoint_restores_events_and_modes() {
    let (_db, mut s) = setup();
    execute(&mut s, "BEGIN; INSERT INTO c VALUES (1, 7); SAVEPOINT a; INSERT INTO c VALUES (2, 8)");
    // The violation fires early, the rollback makes the first row's check pending again.
    assert_eq!(code(&mut s, "SET CONSTRAINTS ALL IMMEDIATE").0, "23503");
    execute(&mut s, "ROLLBACK TO a; INSERT INTO c VALUES (3, 7)");
    assert_eq!(code(&mut s, "COMMIT").0, "23503");

    execute(&mut s, "BEGIN; INSERT INTO c VALUES (1, 7); SAVEPOINT a; INSERT INTO p VALUES (7)");
    execute(&mut s, "SET CONSTRAINTS c_fk IMMEDIATE; ROLLBACK TO a");
    // Checked successfully inside the savepoint, but its parent row is gone now.
    assert_eq!(code(&mut s, "COMMIT").0, "23503");

    execute(&mut s, "BEGIN; SAVEPOINT a; INSERT INTO c VALUES (1, 7); RELEASE a; INSERT INTO p VALUES (7); COMMIT");
    assert_eq!(count(&mut s, "SELECT count(*) FROM c"), 1);
}

#[test]
fn an_exception_block_drops_only_its_own_events() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "BEGIN; INSERT INTO p VALUES (1); INSERT INTO c VALUES (1, 1);
         DO $$ BEGIN INSERT INTO c VALUES (2, 9); RAISE EXCEPTION 'x'; EXCEPTION WHEN OTHERS THEN NULL; END $$;
         COMMIT",
    );
    assert_eq!(count(&mut s, "SELECT count(*) FROM c"), 1);
    execute(&mut s, "BEGIN; INSERT INTO c VALUES (3, 9)");
    execute(&mut s, "DO $$ BEGIN PERFORM 1/0; EXCEPTION WHEN OTHERS THEN NULL; END $$");
    assert_eq!(code(&mut s, "COMMIT").0, "23503");
}

#[test]
fn immediate_foreign_keys_survive_an_exception_inside_the_statement() {
    // A function called per row handles an error of its own; the rows of the calling statement must
    // still be checked.
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE n(pid int REFERENCES p);
         CREATE FUNCTION f(i int) RETURNS int LANGUAGE plpgsql AS
         $$ BEGIN PERFORM 1/0; RETURN 0; EXCEPTION WHEN OTHERS THEN RETURN i; END $$",
    );
    assert_eq!(code(&mut s, "INSERT INTO n SELECT f(g) FROM generate_series(1, 3) g").0, "23503");
}

#[test]
fn a_duplicate_may_be_resolved_before_the_check() {
    let (_db, mut s) = setup();
    execute(&mut s, "INSERT INTO u VALUES (1, 10), (2, 20), (3, 30); UPDATE u SET id = id + 1");
    execute(&mut s, "BEGIN; INSERT INTO u VALUES (2, 99)");
    assert_eq!(count(&mut s, "SELECT count(*) FROM u WHERE id = 2"), 2);
    execute(&mut s, "DELETE FROM u WHERE id = 2 AND v = 10; COMMIT");
    // The surviving row owns the key now.
    assert_eq!(code(&mut s, "INSERT INTO u VALUES (2, 0)").0, "23505");
    execute(&mut s, "DELETE FROM u WHERE id = 2; INSERT INTO u VALUES (2, 0)");
    let (sqlstate, message) = code(&mut s, "BEGIN; INSERT INTO u VALUES (2, 1), (5, 1); COMMIT");
    assert_eq!(sqlstate, "23505");
    assert_eq!(message, "duplicate key value violates unique constraint \"u_key\"");
}

#[test]
fn two_transactions_may_not_both_commit_a_deferred_duplicate() {
    let (db, mut a) = setup();
    execute(&mut a, "BEGIN; INSERT INTO u VALUES (1, 1)");
    let (stored, is_stored) = std::sync::mpsc::channel();
    let waiting = {
        let db = db.clone();
        std::thread::spawn(move || {
            let mut b = session(&db, "main");
            // Does not wait for the other transaction: the check comes at commit.
            execute(&mut b, "BEGIN; INSERT INTO u VALUES (1, 2)");
            stored.send(()).expect("main thread is there");
            b.simple_query("COMMIT").map(|_| ()).map_err(|e| e.sqlstate.code().to_string())
        })
    };
    is_stored.recv_timeout(std::time::Duration::from_secs(20)).expect("the insert does not wait");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!waiting.is_finished(), "the commit waits for the other transaction");
    execute(&mut a, "COMMIT");
    assert_eq!(waiting.join().expect("thread"), Err("23505".to_string()));

    let mut b = session(&db, "main");
    execute(&mut a, "BEGIN; INSERT INTO u VALUES (2, 1)");
    execute(&mut b, "BEGIN; INSERT INTO u VALUES (2, 2)");
    execute(&mut a, "ROLLBACK");
    execute(&mut b, "COMMIT");
    assert_eq!(code(&mut a, "INSERT INTO u VALUES (2, 3)").0, "23505");
}

#[test]
fn cascades_of_any_length_run_without_recursion() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE chain(id int PRIMARY KEY, prev int REFERENCES chain ON DELETE CASCADE ON UPDATE CASCADE);
         CREATE INDEX ON chain(prev);
         INSERT INTO chain SELECT g, nullif(g - 1, 0) FROM generate_series(1, 5000) g;
         DELETE FROM chain WHERE id = 1",
    );
    assert_eq!(count(&mut s, "SELECT count(*) FROM chain"), 0);
}

#[test]
fn tables_with_pending_events_cannot_be_altered() {
    let (_db, mut s) = setup();
    for (sql, what) in [
        ("ALTER TABLE c ADD COLUMN z int", "ALTER TABLE"),
        ("DROP TABLE c", "DROP TABLE"),
        ("TRUNCATE c", "TRUNCATE"),
        ("CREATE INDEX ON c(id)", "CREATE INDEX"),
    ] {
        execute(&mut s, "BEGIN; INSERT INTO c VALUES (1, 7)");
        let (sqlstate, message) = code(&mut s, sql);
        assert_eq!(sqlstate, "55006", "{sql}");
        assert_eq!(message, format!("cannot {what} \"c\" because it has pending trigger events"));
        execute(&mut s, "ROLLBACK");
    }
    // The constraint goes with the referenced table, and its pending check with it.
    execute(&mut s, "BEGIN; INSERT INTO c VALUES (1, 7); DROP TABLE p CASCADE; COMMIT");
}

#[test]
fn naming_a_constraint_takes_no_transaction_snapshot() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TABLE p(id int primary key)",
        "CREATE TABLE c(id int, CONSTRAINT c_fk FOREIGN KEY (id) REFERENCES p DEFERRABLE)",
        "BEGIN",
        "SET CONSTRAINTS c_fk DEFERRED",
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "COMMIT",
    ] {
        crate::support::execute(&mut s, sql);
    }
}

#[test]
fn a_caught_error_keeps_the_calling_statements_foreign_key_checks() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE p(id int PRIMARY KEY);
         CREATE TABLE c(id int, pid int CONSTRAINT c_fk REFERENCES p);
         INSERT INTO p VALUES (1);
         CREATE FUNCTION guard() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             BEGIN
               IF NEW.id = 2 THEN PERFORM 1 / 0; END IF;
             EXCEPTION WHEN division_by_zero THEN NULL;
             END;
             RETURN NEW;
           END $$;
         CREATE TRIGGER guard BEFORE INSERT OR UPDATE ON c FOR EACH ROW EXECUTE FUNCTION guard()",
    );
    assert_eq!(code(&mut s, "INSERT INTO c VALUES (1, 99), (2, 1)").0, "23503");
    assert_eq!(count(&mut s, "SELECT count(*) FROM c"), 0);
    execute(&mut s, "INSERT INTO c VALUES (1, 1), (2, 1)");
    assert_eq!(code(&mut s, "UPDATE c SET pid = CASE id WHEN 1 THEN 99 ELSE 1 END").0, "23503");
    assert_eq!(count(&mut s, "SELECT count(*) FROM c WHERE pid = 1"), 2);
}

#[test]
fn a_key_that_only_compares_equal_still_cascades() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE pk(k numeric primary key); CREATE TABLE f(k numeric REFERENCES pk ON UPDATE CASCADE);
         CREATE TABLE ip(k interval primary key); CREATE TABLE i(k interval REFERENCES ip ON UPDATE CASCADE);
         INSERT INTO pk VALUES (1.0); INSERT INTO f VALUES (1.0);
         INSERT INTO ip VALUES ('1 day'); INSERT INTO i VALUES ('1 day');
         UPDATE pk SET k = 1.00; UPDATE ip SET k = '24 hours'",
    )
    .expect("setup");
    let seen = format!("{:?}", s.simple_query("SELECT (SELECT k::text FROM f), (SELECT k::text FROM i)").expect("read"));
    assert!(seen.contains("\"1.00\"") && seen.contains("\"24:00:00\""), "{seen}");
}
