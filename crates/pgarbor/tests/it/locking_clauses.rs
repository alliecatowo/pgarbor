//! Errors of FOR UPDATE / SHARE, in the order PostgreSQL finds them. Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn is_error(s: &mut Session, sql: &str, state: &str, message: &str, position: Option<u32>) {
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str(), e.position), (state, message, position), "{sql}");
}

fn table() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2)");
    (db, s)
}

/// The rest of the query is analysed first, then the clause as a whole, then its names from left to right.
#[test]
fn a_qualified_name_does_not_hide_the_first_error() {
    let (_db, mut s) = table();
    let unqualified = "FOR UPDATE must specify unqualified relation names";
    let missing = "relation \"nosuch\" in FOR UPDATE clause not found in FROM clause";
    is_error(&mut s, "SELECT * FROM t FOR UPDATE OF public.t", "42601", unqualified, Some(31));
    is_error(&mut s, "SELECT nosuch FROM t FOR UPDATE OF public.t", "42703", "column \"nosuch\" does not exist", Some(8));
    let aggregates = "FOR UPDATE is not allowed with aggregate functions";
    is_error(&mut s, "SELECT count(*) FROM t FOR UPDATE OF public.t", "0A000", aggregates, None);
    is_error(&mut s, "SELECT 1 FROM t FOR UPDATE OF nosuch, public.t", "42P01", missing, Some(31));
    is_error(&mut s, "SELECT 1 FROM t FOR UPDATE OF public.t, nosuch", "42601", unqualified, Some(31));
    let dots = "improper qualified name (too many dotted names): a.b.c.d";
    is_error(&mut s, "SELECT 1 FROM t FOR UPDATE OF a.b.C.d", "42601", dots, Some(31));
}

/// A locking clause is refused before an ungrouped column is.
#[test]
fn the_clause_is_checked_before_the_grouping() {
    let (_db, mut s) = table();
    let aggregates = "FOR UPDATE is not allowed with aggregate functions";
    is_error(&mut s, "SELECT id, count(*) FROM t FOR UPDATE", "0A000", aggregates, None);
    let having = "FOR SHARE is not allowed with HAVING clause";
    is_error(&mut s, "SELECT id FROM t HAVING true FOR SHARE", "0A000", having, None);
    let union = "FOR UPDATE is not allowed with UNION/INTERSECT/EXCEPT";
    is_error(&mut s, "WITH w AS (SELECT nosuch) SELECT 1 UNION SELECT 2 FROM t FOR UPDATE", "0A000", union, None);
    is_error(&mut s, "SELECT 1 UNION (SELECT 2 FROM t FOR UPDATE)", "0A000", union, None);
}

#[test]
fn the_kind_of_a_named_item_decides() {
    let (_db, mut s) = table();
    for (from, what, position) in [
        ("generate_series(1,2) j", "a function", 52),
        ("JSON_TABLE('1', '$' COLUMNS (a int PATH '$')) j", "a table function", 77),
        ("(t a JOIN t b USING (id)) j", "a join", 57),
        ("t a JOIN t b USING (id) AS j", "a join", 58),
    ] {
        let sql = format!("SELECT 1 FROM {from} FOR UPDATE OF j");
        is_error(&mut s, &sql, "0A000", &format!("FOR UPDATE cannot be applied to {what}"), Some(position));
    }
    let values = rows(&mut s, "SELECT * FROM (VALUES (1), (2)) x FOR UPDATE OF x");
    assert_eq!(values, [[Datum::Int4(1)], [Datum::Int4(2)]]);
}
