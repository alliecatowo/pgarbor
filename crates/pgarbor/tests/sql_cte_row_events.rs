//! Row events of data-modifying CTEs: foreign keys, referential actions and deferrable keys, however
//! the statement is run or read. Expected results are PostgreSQL 18.6's.
mod support;

use pgarbor::{Database, PortalStatus, Session, TxnStatus};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE p(id int PRIMARY KEY);
         CREATE TABLE c(id int, pid int REFERENCES p ON DELETE CASCADE);
         CREATE TABLE n(pid int REFERENCES p ON DELETE SET NULL);
         CREATE TABLE d(pid int DEFAULT 9 REFERENCES p ON DELETE SET DEFAULT);
         INSERT INTO p VALUES (1),(2),(3),(9);
         INSERT INTO c VALUES (1,1),(2,2),(3,3);
         INSERT INTO n VALUES (1);
         INSERT INTO d VALUES (1);
         CREATE TABLE src(x int);
         INSERT INTO src VALUES (8)",
    );
    (db, s)
}

fn code(s: &mut Session, sql: &str) -> String {
    s.simple_query(sql).expect_err(sql).sqlstate.code().to_string()
}

fn ints(s: &mut Session, sql: &str) -> Vec<i32> {
    rows(s, sql)
        .into_iter()
        .map(|r| match r[0] {
            Datum::Int4(n) => n,
            ref other => panic!("not an int: {other:?}"),
        })
        .collect()
}

#[test]
fn a_violation_in_a_cte_rolls_the_whole_statement_back() {
    let (_db, mut s) = setup();
    let cte = "WITH i AS (INSERT INTO c VALUES (7,77) RETURNING *)";
    for outer in [
        "SELECT 1",
        "SELECT * FROM i",
        "SELECT * FROM i LIMIT 0",
        "INSERT INTO p VALUES (6)",
        "UPDATE p SET id = id WHERE id = 2",
        "DELETE FROM p WHERE id = 6",
        "MERGE INTO p USING src ON p.id = src.x WHEN NOT MATCHED THEN INSERT VALUES (src.x)",
    ] {
        assert_eq!(code(&mut s, &format!("{cte} {outer}")), "23503", "{outer}");
    }
    assert_eq!(ints(&mut s, "SELECT id FROM c ORDER BY id"), [1, 2, 3]);
    assert_eq!(ints(&mut s, "SELECT id FROM p ORDER BY id"), [1, 2, 3, 9]);
}

#[test]
fn referential_actions_run_once_for_a_cte() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE log(id int);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN INSERT INTO log VALUES (old.id); RETURN old; END $$;
         CREATE TRIGGER c_del BEFORE DELETE ON c FOR EACH ROW EXECUTE FUNCTION note();
         WITH x AS (DELETE FROM p WHERE id = 1 RETURNING *) SELECT * FROM x",
    );
    assert_eq!(ints(&mut s, "SELECT id FROM c ORDER BY id"), [2, 3]);
    assert_eq!(ints(&mut s, "SELECT id FROM log"), [1]);
    assert_eq!(rows(&mut s, "SELECT pid FROM n"), vec![vec![Datum::Null]]);
    assert_eq!(ints(&mut s, "SELECT pid FROM d"), [9]);
}

#[test]
fn a_deferrable_key_is_rechecked() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int PRIMARY KEY DEFERRABLE, b int); INSERT INTO t VALUES (3,0),(4,0),(5,0)");
    let sql = "WITH x AS (UPDATE t SET a = 3 WHERE a < 5 RETURNING *) SELECT count(*) FROM x";
    assert_eq!(code(&mut s, sql), "23505");
    assert_eq!(ints(&mut s, "SELECT a FROM t ORDER BY a"), [3, 4, 5]);
    // Deferred, the same duplicate is reported at COMMIT.
    execute(&mut s, &format!("BEGIN; SET CONSTRAINTS ALL DEFERRED; {sql}"));
    assert_eq!(code(&mut s, "COMMIT"), "23505");
}

#[test]
fn a_row_limit_does_not_cut_the_statement_short() {
    let (_db, mut s) = setup();
    s.parse("", "WITH x AS (DELETE FROM p WHERE id IN (2,3) RETURNING id) SELECT * FROM x", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    let first = s.execute("", 1).unwrap();
    assert_eq!((first.rows.len(), first.status), (1, PortalStatus::Suspended));
    assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
    assert_eq!(ints(&mut s, "SELECT id FROM c"), [1]);

    // A violation is raised by the first Execute, before any row is sent.
    s.parse("bad", "WITH i AS (INSERT INTO c VALUES (7,77),(8,1) RETURNING *) SELECT * FROM i", &[]).unwrap();
    s.bind("", "bad", &[], &[], &[]).unwrap();
    assert_eq!(s.execute("", 1).unwrap_err().sqlstate.code(), "23503");
    s.sync().unwrap();
    // The same holds without a CTE: RETURNING rows wait for the whole statement and its checks.
    s.parse("plain", "INSERT INTO c VALUES (8,1),(7,77) RETURNING *", &[]).unwrap();
    s.bind("", "plain", &[], &[], &[]).unwrap();
    assert_eq!(s.execute("", 1).unwrap_err().sqlstate.code(), "23503");
    s.sync().unwrap();
    assert_eq!(ints(&mut s, "SELECT id FROM c"), [1]);
}

#[test]
fn functions_prepared_statements_and_loops_fire_the_events() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "PREPARE bad AS WITH i AS (INSERT INTO c VALUES (7,77) RETURNING *) SELECT count(*) FROM i;
         CREATE FUNCTION bad() RETURNS bigint LANGUAGE sql AS
             'WITH i AS (INSERT INTO c VALUES (7,77) RETURNING *) SELECT count(*) FROM i'",
    );
    for sql in [
        "EXECUTE bad",
        "SELECT bad()",
        "DO $$ DECLARE r record; BEGIN
             FOR r IN WITH i AS (INSERT INTO c VALUES (7,77) RETURNING *) SELECT * FROM i LOOP EXIT; END LOOP;
         END $$",
        "DO $$ DECLARE r record; BEGIN
             FOR r IN INSERT INTO c VALUES (8,1), (7,77) RETURNING * LOOP EXIT; END LOOP;
         END $$",
    ] {
        assert_eq!(code(&mut s, sql), "23503", "{sql}");
    }
    execute(
        &mut s,
        "DO $$ DECLARE r record; BEGIN
             FOR r IN WITH x AS (DELETE FROM p WHERE id IN (2,3) RETURNING id) SELECT * FROM x LOOP EXIT; END LOOP;
         END $$",
    );
    assert_eq!(ints(&mut s, "SELECT id FROM c"), [1]);
}

#[test]
fn cursors_do_not_leave_unchecked_writes() {
    let (_db, mut s) = setup();
    let declare = "BEGIN; DECLARE k CURSOR FOR WITH x AS (DELETE FROM p RETURNING *) SELECT * FROM x";
    assert_eq!(code(&mut s, declare), "0A000");
    execute(&mut s, "ROLLBACK");
    let open = "DO $$ DECLARE k refcursor; r record; BEGIN
         OPEN k FOR WITH i AS (INSERT INTO c VALUES (7,77) RETURNING *) SELECT * FROM i;
         FETCH k INTO r;
     END $$";
    assert_eq!(code(&mut s, open), "23503");
    assert_eq!(ints(&mut s, "SELECT id FROM c ORDER BY id"), [1, 2, 3]);
}

#[test]
fn after_triggers_of_a_cte_fire_once() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t(id int);
         CREATE TABLE log(what text, id int);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN IF TG_LEVEL = 'ROW' THEN INSERT INTO log VALUES ('row', new.id);
                      ELSE INSERT INTO log VALUES (TG_WHEN, 0); END IF; RETURN NULL; END $$;
         CREATE TRIGGER bs BEFORE INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER r AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER st AFTER INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION note()",
    );
    let logged = |s: &mut Session| {
        let got = ints(s, "SELECT id FROM log ORDER BY id");
        execute(s, "DELETE FROM log");
        got
    };
    execute(&mut s, "WITH i AS (INSERT INTO t VALUES (1),(2) RETURNING *) SELECT * FROM i LIMIT 1");
    // One entry for each statement-level trigger, one for each row.
    assert_eq!(logged(&mut s), [0, 0, 1, 2]);
    execute(&mut s, "WITH i AS (INSERT INTO t VALUES (3) RETURNING *) SELECT 1");
    assert_eq!(logged(&mut s), [0, 0, 3]);
    // The CTE and the outer statement write the same table.
    execute(&mut s, "WITH i AS (INSERT INTO t VALUES (6) RETURNING *) INSERT INTO t VALUES (7)");
    assert_eq!(logged(&mut s), [0, 0, 6, 7]);

    s.parse("", "WITH i AS (INSERT INTO t VALUES (4),(5) RETURNING *) SELECT * FROM i", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    assert_eq!(s.execute("", 1).unwrap().status, PortalStatus::Suspended);
    s.sync().unwrap();
    assert_eq!(logged(&mut s), [0, 0, 4, 5]);
}

#[test]
fn unread_modifying_ctes_run_after_the_statement_last_first() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE log(n serial, v text); CREATE TABLE k(v int PRIMARY KEY, c int CHECK (c > 0))");
    // The outer statement's error is the one reported.
    assert_eq!(code(&mut s, "WITH a AS (INSERT INTO k VALUES (1, 0)) INSERT INTO c VALUES (1 / 0, 1)"), "22012");
    execute(
        &mut s,
        "WITH a AS (INSERT INTO log(v) VALUES ('a')), b AS (INSERT INTO log(v) VALUES ('b'))
         INSERT INTO log(v) VALUES ('main')",
    );
    let order = rows(&mut s, "SELECT string_agg(v, ',' ORDER BY n) FROM log");
    assert_eq!(order, vec![vec![Datum::Text("main,b,a".to_string())]]);
}

#[test]
fn a_modifying_cte_changes_one_row_per_read() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE log(n serial, w text)",
        "CREATE TABLE t(a int)",
        "CREATE FUNCTION bt() RETURNS trigger LANGUAGE plpgsql AS
         $$BEGIN INSERT INTO log(w) VALUES ('trig ' || new.a); RETURN new; END$$",
        "CREATE TRIGGER bt BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION bt()",
        "CREATE FUNCTION seen(x int) RETURNS int LANGUAGE plpgsql AS
         $$BEGIN INSERT INTO log(w) VALUES ('read ' || x); RETURN x; END$$",
    ] {
        execute(&mut s, sql);
    }
    let read = "WITH w AS (INSERT INTO t SELECT g FROM generate_series(1,3) g RETURNING a) SELECT seen(a) FROM w";
    assert_eq!(ints(&mut s, read), [1, 2, 3]);
    // The rows the reader leaves are changed after it, without it.
    let limited = "WITH w AS (INSERT INTO t SELECT g FROM generate_series(4,6) g RETURNING a) SELECT seen(a) FROM w LIMIT 1";
    assert_eq!(ints(&mut s, limited), [4]);
    assert_eq!(
        rows(&mut s, "SELECT string_agg(w, ',' ORDER BY n) FROM log"),
        [[Datum::text("trig 1,read 1,trig 2,read 2,trig 3,read 3,trig 4,read 4,trig 5,trig 6")]]
    );
}
