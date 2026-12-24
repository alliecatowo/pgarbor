//! A FOR UPDATE cursor locks and checks its rows when they are fetched, and
//! ON DELETE SET DEFAULT assignment-casts the column default. Expected values were taken from PostgreSQL 18.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Datum, Session};

fn ints(s: &mut Session, sql: &str) -> Vec<Vec<i32>> {
    let int = |d: Datum| match d {
        Datum::Int4(n) => n,
        other => panic!("expected an int from {sql}: {other:?}"),
    };
    rows(s, sql).into_iter().map(|row| row.into_iter().map(int).collect()).collect()
}

fn fails(s: &mut Session, sql: &str, state: &str, message: &str) {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (state, message), "{sql}");
}

fn five_rows(s: &mut Session) {
    execute(s, "CREATE TABLE t(a int PRIMARY KEY, b int)");
    execute(s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5)");
}

#[test]
fn a_cursor_locks_only_the_rows_it_has_fetched() {
    let db = Database::in_memory().unwrap();
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    five_rows(&mut a);
    execute(&mut a, "BEGIN; DECLARE c CURSOR FOR SELECT a, b FROM t WHERE b < 100 FOR UPDATE");
    assert_eq!(ints(&mut a, "FETCH 1 FROM c"), [[1, 1]]);
    let sql = "SELECT a FROM t WHERE a = 1 FOR UPDATE NOWAIT";
    fails(&mut b, sql, "55P03", "could not obtain lock on row in relation \"t\"");
    // The other rows are free, and the cursor finds what became of them.
    execute(&mut b, "UPDATE t SET b = 20 WHERE a = 2; UPDATE t SET b = 200 WHERE a = 3; DELETE FROM t WHERE a = 4");
    assert_eq!(ints(&mut a, "FETCH ALL FROM c"), [[2, 20], [5, 5]]);
    fails(&mut b, "SELECT a FROM t WHERE a = 2 FOR UPDATE NOWAIT", "55P03", "could not obtain lock on row in relation \"t\"");
    execute(&mut a, "COMMIT");

    execute(&mut a, "BEGIN ISOLATION LEVEL REPEATABLE READ; DECLARE c CURSOR FOR SELECT a, b FROM t FOR SHARE");
    assert_eq!(ints(&mut a, "FETCH 1 FROM c"), [[1, 1]]);
    execute(&mut b, "UPDATE t SET b = b + 1 WHERE a = 5");
    fails(&mut a, "FETCH 1 FROM c", "40001", "could not serialize access due to concurrent update");
    execute(&mut a, "ROLLBACK");
}

#[test]
fn a_cursor_whose_query_failed_cannot_be_run() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    five_rows(s);
    execute(s, "BEGIN; DECLARE c CURSOR FOR SELECT 1 / (a - 2), a FROM t FOR UPDATE");
    assert_eq!(ints(s, "FETCH c"), [[-1, 1]]);
    execute(s, "SAVEPOINT s");
    fails(s, "FETCH c", "22012", "division by zero");
    for sql in ["FETCH c", "MOVE c"] {
        execute(s, "ROLLBACK TO s");
        fails(s, sql, "55000", "portal \"c\" cannot be run");
    }
    execute(s, "ROLLBACK TO s; CLOSE c; COMMIT");
}

#[test]
fn a_write_rolled_back_does_not_hide_a_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    five_rows(s);
    execute(s, "BEGIN; DECLARE c CURSOR FOR SELECT a, b FROM t FOR UPDATE");
    assert_eq!(ints(s, "FETCH c"), [[1, 1]]);
    execute(s, "SAVEPOINT s; UPDATE t SET b = 20 WHERE a = 2; ROLLBACK TO s; UPDATE t SET b = 30 WHERE a = 3");
    assert_eq!(ints(s, "FETCH ALL FROM c"), [[2, 2], [4, 4], [5, 5]]);
    execute(s, "COMMIT");
}

#[test]
fn procedural_cursors_lock_as_they_fetch() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    five_rows(s);
    execute(s, "CREATE TABLE seen(a int, locked int)");
    // `xmax` of a row tells whether it was locked: only the fetched ones are.
    execute(
        s,
        "DO $$ DECLARE c CURSOR FOR SELECT a FROM t WHERE a < 5 FOR UPDATE; r record; BEGIN \
         FOR r IN c LOOP \
           INSERT INTO seen SELECT r.a, count(*)::int FROM t WHERE xmax <> 0; \
           UPDATE t SET b = 0 WHERE a = 3 AND r.a = 1; \
         END LOOP; END $$",
    );
    assert_eq!(ints(s, "SELECT * FROM seen ORDER BY a"), [[1, 1], [2, 2], [4, 3]]);
}

#[test]
fn for_update_cursor_skips_rows_rewritten_since_open() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int PRIMARY KEY, b int)");
    execute(s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4)");
    execute(s, "BEGIN");
    execute(s, "DECLARE c CURSOR FOR SELECT a FROM t ORDER BY a FOR UPDATE");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(1)]]);
    execute(s, "UPDATE t SET b = b WHERE a = 2");
    execute(s, "DELETE FROM t WHERE a = 3");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(4)]]);
    execute(s, "COMMIT");
}

#[test]
fn set_default_casts_sequence_value_to_column_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE SEQUENCE q");
    execute(s, "CREATE TABLE p(a int PRIMARY KEY)");
    execute(s, "CREATE TABLE c(a smallint DEFAULT nextval('q') REFERENCES p ON DELETE SET DEFAULT)");
    execute(s, "INSERT INTO p VALUES (1), (2)");
    execute(s, "INSERT INTO c VALUES (2)");
    execute(s, "DELETE FROM p WHERE a = 2");
    assert_eq!(rows(s, "SELECT a FROM c"), vec![vec![Datum::Int2(1)]]);
}

/// A row the cursor has not reached yet is not dropped. Results from PostgreSQL 18.6.
#[test]
fn for_update_cursor_keeps_rows_a_savepoint_rollback_restores() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t VALUES (1), (2), (3), (4), (5)");
    execute(s, "BEGIN");
    execute(s, "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(1)]]);
    execute(s, "SAVEPOINT p");
    execute(s, "DELETE FROM t WHERE a IN (2, 4)");
    execute(s, "MOVE FORWARD 0 IN c");
    execute(s, "ROLLBACK TO p");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(2)]]);
    execute(s, "SAVEPOINT q");
    execute(s, "DELETE FROM t WHERE a = 4");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(3)]]);
    execute(s, "ROLLBACK TO q");
    assert_eq!(rows(s, "FETCH ALL FROM c"), vec![vec![Datum::Int4(4)], vec![Datum::Int4(5)]]);
    execute(s, "COMMIT");
}

/// A long run of rewritten rows is passed over in one fetch. Results from PostgreSQL 18.6.
#[test]
fn for_update_cursor_passes_over_a_long_run_of_rewritten_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT generate_series(1, 1000)");
    execute(s, "BEGIN");
    execute(s, "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(1)]]);
    execute(s, "SAVEPOINT p");
    execute(s, "DELETE FROM t WHERE a BETWEEN 2 AND 900");
    assert_eq!(rows(s, "FETCH 2 FROM c"), vec![vec![Datum::Int4(901)], vec![Datum::Int4(902)]]);
    execute(s, "ROLLBACK TO p");
    assert_eq!(rows(s, "FETCH 1 FROM c"), vec![vec![Datum::Int4(903)]]);
    execute(s, "COMMIT");
}

#[test]
fn a_cursor_cannot_be_closed_while_its_query_runs() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    five_rows(&mut s);
    execute(&mut s, "CREATE FUNCTION closing(i int) RETURNS int LANGUAGE plpgsql AS $$
        DECLARE c refcursor := 'c'; BEGIN CLOSE c; RETURN i; END $$");
    execute(&mut s, "CREATE FUNCTION caught() RETURNS text LANGUAGE plpgsql AS $$
        DECLARE c refcursor := 'c'; r record; BEGIN
          OPEN c FOR SELECT closing(a) FROM t FOR UPDATE;
          BEGIN FETCH c INTO r; EXCEPTION WHEN OTHERS THEN CLOSE c; RETURN SQLSTATE || ' ' || SQLERRM; END;
          RETURN 'fetched';
        END $$");
    let got = rows(&mut s, "SELECT caught()");
    assert_eq!(got, vec![vec![Datum::Text("24000 cannot drop active portal \"c\"".into())]]);
}
