//! `SELECT ... FOR UPDATE / SHARE` on partitioned and inherited tables, alone and in joins, against a second session.
//! The rows and errors are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use std::time::Duration;

/// Partition `p2` has its columns in another order, and one that was dropped.
const TABLES: &str = "
    CREATE TABLE p (id int, v text, k int) PARTITION BY RANGE (id);
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
    CREATE TABLE p2 (k int, x int, v text, id int);
    ALTER TABLE p2 DROP COLUMN x;
    ALTER TABLE p ATTACH PARTITION p2 FOR VALUES FROM (10) TO (20);
    INSERT INTO p VALUES (1, 'a', 1), (2, 'b', 1), (11, 'c', 1), (12, 'd', 2);
    CREATE TABLE par (id int, v text);
    CREATE TABLE kid (extra int, v text, id int);
    ALTER TABLE kid INHERIT par;
    INSERT INTO par VALUES (1, 'par');
    INSERT INTO kid VALUES (7, 'kid', 2);
    CREATE TABLE j (id int PRIMARY KEY, w text, k int);
    INSERT INTO j VALUES (1, 'j1', 1), (2, 'j2', 1), (11, 'j11', 1), (12, 'j12', 2)";

/// The one text column of `query`, a row per word.
fn text(s: &mut Session, query: &str) -> String {
    let rows = rows(s, query);
    let words = rows.iter().map(|row| match row.as_slice() {
        [Datum::Text(word)] => word.as_str(),
        other => panic!("expected one text column from {query}: {other:?}"),
    });
    words.collect::<Vec<_>>().join(" ")
}

fn refused(s: &mut Session, query: &str) -> (String, String) {
    let error = s.simple_query(query).expect_err(query);
    (error.sqlstate.code().to_string(), error.message.clone())
}

/// Two sessions on the tables above.
fn sessions(db: &Database) -> (Session, Session) {
    let mut first = session(db, "main");
    execute(&mut first, TABLES);
    let mut second = session(db, "main");
    execute(&mut second, "SET lock_timeout = '10s'");
    (first, second)
}

#[test]
fn every_member_row_is_locked() {
    let db = Database::in_memory().expect("database");
    let (mut a, mut b) = sessions(&db);
    execute(&mut a, "BEGIN");
    let all = "SELECT (tableoid::regclass, p)::text FROM p ORDER BY id FOR UPDATE";
    assert_eq!(text(&mut a, all), r#"(p1,"(1,a,1)") (p1,"(2,b,1)") (p2,"(11,c,1)") (p2,"(12,d,2)")"#);
    let not_available = |table: &str| ("55P03".to_string(), format!("could not obtain lock on row in relation \"{table}\""));
    assert_eq!(refused(&mut b, "SELECT * FROM p1 WHERE id = 1 FOR UPDATE NOWAIT"), not_available("p1"));
    assert_eq!(refused(&mut b, "SELECT * FROM p2 WHERE id = 11 FOR KEY SHARE NOWAIT"), not_available("p2"));
    assert_eq!(refused(&mut b, "SELECT * FROM p WHERE id > 10 FOR SHARE NOWAIT"), not_available("p2"));
    assert_eq!(text(&mut b, "SELECT id::text FROM p FOR UPDATE SKIP LOCKED"), "");
    execute(&mut a, "ROLLBACK; BEGIN; SELECT * FROM p2 WHERE id = 11 FOR UPDATE");
    assert_eq!(text(&mut b, "SELECT id::text FROM p ORDER BY p.id LIMIT 3 FOR UPDATE SKIP LOCKED"), "1 2 12");
    execute(&mut a, "ROLLBACK; BEGIN");
    assert_eq!(text(&mut a, "SELECT (par, tableoid::regclass)::text FROM par ORDER BY id FOR UPDATE"), r#"("(1,par)",par) ("(2,kid)",kid)"#);
    assert_eq!(refused(&mut b, "SELECT * FROM kid FOR UPDATE NOWAIT"), not_available("kid"));
    assert_eq!(refused(&mut b, "SELECT * FROM par FOR UPDATE NOWAIT"), not_available("par"));
    execute(&mut a, "ROLLBACK; BEGIN; SELECT * FROM ONLY par FOR UPDATE");
    assert_eq!(text(&mut b, "SELECT v FROM par FOR UPDATE SKIP LOCKED"), "kid");
}

#[test]
fn a_join_locks_the_rows_it_returns() {
    let db = Database::in_memory().expect("database");
    let (mut a, mut b) = sessions(&db);
    execute(&mut a, "BEGIN");
    let join = "SELECT (p.id, j.id)::text FROM p JOIN j USING (k) WHERE p.id = 11 ORDER BY 1";
    assert_eq!(text(&mut a, &format!("{join} FOR UPDATE")), "(11,1) (11,11) (11,2)");
    assert_eq!(text(&mut b, "SELECT id::text FROM j ORDER BY j.id FOR UPDATE SKIP LOCKED"), "12");
    assert_eq!(text(&mut b, "SELECT id::text FROM p ORDER BY p.id FOR UPDATE SKIP LOCKED"), "1 2 12");
    execute(&mut a, &format!("ROLLBACK; BEGIN; {join} FOR UPDATE OF p"));
    assert_eq!(text(&mut b, "SELECT id::text FROM j ORDER BY j.id FOR UPDATE SKIP LOCKED"), "1 2 11 12");
    assert_eq!(text(&mut b, "SELECT id::text FROM p ORDER BY p.id FOR UPDATE SKIP LOCKED"), "1 2 12");
    assert_eq!(
        text(&mut b, "SELECT p.id || j.w FROM p JOIN j USING (id) ORDER BY p.id FOR UPDATE SKIP LOCKED"),
        "1j1 2j2 12j12"
    );
}

/// While another session has run `change`, `query` waits for it; its rows are those after the commit.
fn after_commit(change: &str, query: &str, expected: &str) {
    let db = Database::in_memory().expect("database");
    let (mut a, _) = sessions(&db);
    execute(&mut a, &format!("BEGIN; {change}"));
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| text(&mut session(&db, "main"), query));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "{query} did not wait");
        execute(&mut a, "COMMIT");
        assert_eq!(waiting.join().expect("second session"), expected, "{change}; {query}");
    });
}

#[test]
fn a_changed_row_is_read_again() {
    after_commit(
        "UPDATE p SET v = 'new', k = 5 WHERE id = 11",
        "SELECT (p, tableoid::regclass, ctid)::text FROM p ORDER BY id FOR UPDATE",
        r#"("(1,a,1)",p1,"(0,1)") ("(2,b,1)",p1,"(0,2)") ("(11,new,5)",p2,"(0,3)") ("(12,d,2)",p2,"(0,2)")"#,
    );
    after_commit(
        "UPDATE p SET k = 5 WHERE id IN (2, 11)",
        "SELECT p::text FROM p WHERE k = 1 ORDER BY id FOR UPDATE",
        "(1,a,1)",
    );
    after_commit("DELETE FROM p WHERE id = 12", "SELECT p::text FROM p ORDER BY id FOR UPDATE", "(1,a,1) (2,b,1) (11,c,1)");
    after_commit(
        "UPDATE kid SET v = 'new', extra = 8",
        "SELECT (par, tableoid::regclass)::text FROM par ORDER BY id FOR UPDATE",
        r#"("(1,par)",par) ("(2,new)",kid)"#,
    );
}

#[test]
fn a_join_with_a_changed_row_is_tested_again() {
    after_commit(
        "UPDATE j SET w = 'new' WHERE id = 2",
        "SELECT ROW(p.*, j.*)::text FROM p JOIN j USING (id) ORDER BY id FOR UPDATE",
        "(1,a,1,1,j1,1) (2,b,1,2,new,1) (11,c,1,11,j11,1) (12,d,2,12,j12,2)",
    );
    after_commit(
        "UPDATE j SET k = 7 WHERE id = 2",
        "SELECT (p.id, j.w)::text FROM p JOIN j ON p.id = j.id AND p.k = j.k ORDER BY p.id FOR UPDATE",
        "(1,j1) (11,j11) (12,j12)",
    );
    // The outer row stays when it has lost its partner, and gets the partner's columns when it has not.
    let left = "SELECT (p.id, p.k, j.w)::text FROM p LEFT JOIN j ON p.id = j.id AND p.k = j.k ORDER BY p.id FOR UPDATE OF p";
    after_commit("UPDATE p SET k = 9 WHERE id = 2", left, "(1,1,j1) (2,9,) (11,1,j11) (12,2,j12)");
    after_commit("UPDATE p SET v = 'n' WHERE id = 2", left, "(1,1,j1) (2,1,j2) (11,1,j11) (12,2,j12)");
    after_commit(
        "UPDATE j SET k = 2 WHERE id = 1",
        "SELECT (j.id, l.s)::text FROM j, LATERAL (SELECT j.k * 10 AS s) l ORDER BY j.id FOR UPDATE OF j",
        "(1,20) (2,10) (11,10) (12,20)",
    );
    // The row of the look-up came from the old value.
    after_commit(
        "UPDATE j SET k = 11 WHERE id = 1",
        "SELECT (j.id, x.w)::text FROM j JOIN j x ON x.id = j.k ORDER BY j.id FOR UPDATE OF j",
        "(2,j1) (11,j1) (12,j2)",
    );
}

#[test]
fn a_cursor_knows_the_partition_of_its_row() {
    let db = Database::in_memory().expect("database");
    let (mut a, _) = sessions(&db);
    execute(&mut a, "BEGIN; DECLARE c CURSOR FOR SELECT * FROM p ORDER BY id FOR UPDATE; MOVE 3 IN c");
    execute(&mut a, "UPDATE p SET v = 'here' WHERE CURRENT OF c");
    assert_eq!(text(&mut a, "SELECT p::text FROM p WHERE v = 'here'"), "(11,here,1)");
    execute(&mut a, "MOVE 1 IN c; DELETE FROM p2 WHERE CURRENT OF c");
    assert_eq!(text(&mut a, "SELECT id::text FROM p ORDER BY p.id"), "1 2 11");
}
