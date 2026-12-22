//! `UPDATE SET (a, b) = (SELECT ..)` in several MERGE actions: PostgreSQL numbers the sub-selects within
//! each action and keeps one row per number for the statement, the last action's.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn merged(session: &mut Session, actions: &str, values: &str) {
    for sql in ["DELETE FROM t", "INSERT INTO t VALUES (1, 1, 1, 1), (2, 2, 2, 2), (3, 3, 3, 3)"] {
        session.simple_query(sql).unwrap();
    }
    let sql = format!("MERGE INTO t USING s ON t.id = s.id {actions}");
    session.simple_query(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let expected = format!("{:?}", rows(session, values));
    assert_eq!(format!("{:?}", rows(session, "SELECT * FROM t ORDER BY id")), expected, "{sql}");
}

#[test]
fn actions_share_the_rows_of_their_sub_selects() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int, c int)",
        "CREATE TABLE s (id int, v int)",
        "INSERT INTO s VALUES (1, 100), (2, 200), (3, 300)",
    ] {
        s.simple_query(sql).unwrap();
    }
    merged(
        &mut s,
        "WHEN MATCHED AND s.id = 1 THEN UPDATE SET (a, b) = (SELECT 11, 12)
         WHEN MATCHED AND s.id = 2 THEN UPDATE SET (a, b) = (SELECT 21, 22)
         WHEN MATCHED THEN UPDATE SET (a, b) = (SELECT 31, 32)",
        "VALUES (1, 31, 32, 1), (2, 31, 32, 2), (3, 31, 32, 3)",
    );
    merged(
        &mut s,
        "WHEN MATCHED AND s.id = 1 THEN UPDATE SET (a, b) = (SELECT 11, 12), (c) = (SELECT 13)
         WHEN MATCHED AND s.id = 2 THEN UPDATE SET (a, b) = (SELECT 21, 22)
         WHEN MATCHED THEN UPDATE SET (a, b) = ROW(31, 32)",
        "VALUES (1, 21, 22, 13), (2, 21, 22, 2), (3, 31, 32, 3)",
    );
    // A correlated sub-select is evaluated by its own action only.
    merged(
        &mut s,
        "WHEN MATCHED AND s.id = 1 THEN UPDATE SET (a, b) = (SELECT s.v, 6)
         WHEN MATCHED AND s.id = 2 THEN UPDATE SET (a, b) = (SELECT 21, 22)
         WHEN MATCHED THEN DO NOTHING",
        "VALUES (1, 21, 22, 1), (2, 21, 22, 2), (3, 3, 3, 3)",
    );
    let error = s
        .simple_query(
            "MERGE INTO t USING s ON t.id = s.id
             WHEN MATCHED AND s.id = 1 THEN UPDATE SET (a, b, c) = (SELECT 11, 12, 13)
             WHEN MATCHED THEN UPDATE SET (a, b) = (SELECT 21, 22)",
        )
        .unwrap_err();
    assert_eq!(error.message, "unexpected PARAM_MULTIEXPR ID: 65539");
    s.simple_query("UPDATE t SET (a) = (SELECT 5) WHERE id = 1").unwrap();
}

/// Every action's sub-select is planned, also one whose row a later action's replaces.
#[test]
fn a_replaced_sub_select_still_reports_its_planning_error() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FOREIGN DATA WRAPPER w",
        "CREATE SERVER srv FOREIGN DATA WRAPPER w",
        "CREATE FOREIGN TABLE ft (a int, b int) SERVER srv",
        "CREATE TABLE t (id int, a int, b int)",
        "CREATE TABLE s (a int, b int)",
    ] {
        s.simple_query(sql).unwrap();
    }
    let error = s
        .simple_query(
            "MERGE INTO t USING (VALUES (1)) v (id) ON t.id = v.id
             WHEN MATCHED AND t.a > 0 THEN UPDATE SET (a, b) = (SELECT a, b FROM ft)
             WHEN MATCHED THEN UPDATE SET (a, b) = (SELECT a, b FROM s)",
        )
        .unwrap_err();
    assert_eq!(error.message, "foreign-data wrapper \"w\" has no handler");
}
