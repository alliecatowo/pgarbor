//! `UPDATE` / `DELETE ... WHERE CURRENT OF cursor`; expected values observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_common::SqlState;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn failure(s: &mut Session, sql: &str) -> (SqlState, String) {
    match s.simple_query(sql) {
        Ok(_) => panic!("SQL {sql:?} succeeded"),
        Err(e) => (e.sqlstate, e.message.clone()),
    }
}

fn ints(s: &mut Session, sql: &str) -> Vec<i32> {
    rows(s, sql).iter().map(|r| match r[0] {
        Datum::Int4(n) => n,
        ref other => panic!("{other:?}"),
    }).collect()
}

fn tables(s: &mut Session) {
    execute(s, "CREATE TABLE e1 (a int)");
    execute(s, "CREATE TABLE e2 (a int)");
    execute(s, "INSERT INTO e1 VALUES (3), (1), (2)");
    execute(s, "INSERT INTO e2 VALUES (1), (2)");
}

#[test]
fn a_cursor_that_cannot_name_a_row_is_an_error_even_for_an_empty_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    tables(&mut s);
    execute(&mut s, "CREATE VIEW ev AS SELECT * FROM e1");
    execute(&mut s, "CREATE TABLE empty (a int)");
    let state = SqlState::INVALID_CURSOR_STATE;
    let gone = (SqlState::INVALID_CURSOR_NAME, "cursor \"nope\" does not exist".to_string());
    assert_eq!(failure(&mut s, "UPDATE empty SET a = 1 WHERE CURRENT OF nope"), gone);
    assert_eq!(
        failure(&mut s, "UPDATE ev SET a = 1 WHERE CURRENT OF nope"),
        (SqlState::FEATURE_NOT_SUPPORTED, "WHERE CURRENT OF on a view is not implemented".to_string())
    );
    for (query, target, message) in [
        ("SELECT * FROM e2", "e1", "cursor \"c\" is not a simply updatable scan of table \"e1\""),
        ("SELECT count(*) FROM e1", "e1", "cursor \"c\" is not a simply updatable scan of table \"e1\""),
        ("SELECT * FROM e2 FOR UPDATE", "e1", "cursor \"c\" does not have a FOR UPDATE/SHARE reference to table \"e1\""),
        ("SELECT x.a FROM e2 x, e2 y FOR UPDATE", "e2", "cursor \"c\" has multiple FOR UPDATE/SHARE references to table \"e2\""),
        ("SELECT * FROM empty", "empty", "cursor \"c\" is not positioned on a row"),
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, &format!("DECLARE c CURSOR FOR {query}"));
        assert_eq!(failure(&mut s, &format!("DELETE FROM {target} WHERE CURRENT OF c")), (state, message.to_string()), "{query}");
        execute(&mut s, "ROLLBACK");
    }
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE h CURSOR WITH HOLD FOR SELECT * FROM e1");
    execute(&mut s, "FETCH h");
    execute(&mut s, "COMMIT");
    let held = (state, "cursor \"h\" is held from a previous transaction".to_string());
    assert_eq!(failure(&mut s, "DELETE FROM e1 WHERE CURRENT OF h"), held);
}

#[test]
fn the_row_of_a_sorted_locking_cursor_is_the_row_it_shows() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    tables(&mut s);
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE c CURSOR FOR SELECT a FROM e1 ORDER BY a FOR UPDATE");
    execute(&mut s, "FETCH 2 FROM c");
    execute(&mut s, "UPDATE e1 SET a = 20 WHERE CURRENT OF c");
    // The row keeps its identity through an update.
    execute(&mut s, "UPDATE e1 SET a = a + 1 WHERE CURRENT OF c");
    assert_eq!(ints(&mut s, "FETCH c"), vec![3]);
    execute(&mut s, "DELETE FROM e1 WHERE CURRENT OF c");
    execute(&mut s, "DELETE FROM e1 WHERE CURRENT OF c");
    assert_eq!(ints(&mut s, "SELECT a FROM e1 ORDER BY a"), vec![1, 21]);
    execute(&mut s, "MOVE c");
    assert_eq!(failure(&mut s, "DELETE FROM e1 WHERE CURRENT OF c").1, "cursor \"c\" is not positioned on a row");
    execute(&mut s, "ROLLBACK");
}

#[test]
fn plpgsql_cursor_variables_and_loops_name_their_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    tables(&mut s);
    execute(&mut s, "DO $$ DECLARE c CURSOR FOR SELECT * FROM e1; BEGIN \
        FOR r IN c LOOP UPDATE e1 SET a = r.a * 10 WHERE CURRENT OF c; END LOOP; \
        IF c IS NOT NULL THEN RAISE EXCEPTION 'cursor variable still set'; END IF; END $$");
    assert_eq!(ints(&mut s, "SELECT a FROM e1 ORDER BY a"), vec![10, 20, 30]);
    execute(&mut s, "DO $$ DECLARE c refcursor; r record; BEGIN \
        OPEN c FOR EXECUTE 'SELECT * FROM e1 WHERE a > $1' USING 10; \
        FETCH c INTO r; DELETE FROM e1 WHERE CURRENT OF c; CLOSE c; END $$");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM e1"), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn columns_named_by_unreserved_statement_keywords_can_be_assigned() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE insert (insert int, merge int)");
    execute(&mut s, "INSERT INTO insert VALUES (1, 1), (2, 2)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE c CURSOR FOR SELECT * FROM insert FOR UPDATE");
    execute(&mut s, "FETCH c");
    execute(&mut s, "UPDATE insert SET insert = 5 WHERE CURRENT OF c");
    execute(&mut s, "UPDATE insert SET (merge, insert) = (6, 7) WHERE CURRENT OF c");
    execute(&mut s, "UPDATE insert merge SET insert = merge.insert + 1 WHERE CURRENT OF c");
    assert_eq!(ints(&mut s, "SELECT insert FROM insert ORDER BY 1"), vec![2, 8]);
    execute(&mut s, "DELETE FROM insert WHERE CURRENT OF c");
    assert_eq!(ints(&mut s, "SELECT insert FROM insert"), vec![2]);
    execute(&mut s, "COMMIT");
}
