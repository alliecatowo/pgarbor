//! References from a sub-query or LATERAL item to the rows around it, read inside a nested loop or a
//! set operation. Expected values come from PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

const TABLES: &str = "
    CREATE TABLE a (x int, y int); CREATE TABLE b (p int, q int); CREATE TABLE c (r int, s int);
    INSERT INTO a VALUES (1, 2), (2, 3), (5, 6);
    INSERT INTO b VALUES (1, 3), (2, 4), (3, 3);
    INSERT INTO c VALUES (2, 2), (3, 1), (6, 0);";

fn session() -> Session {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(TABLES).expect("tables");
    s
}

/// The single text column of a query, joined by `|`.
fn column(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => {
            rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join("|")
        }
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn a_sub_query_reads_the_outer_row_on_both_sides_of_its_join() {
    let mut s = session();
    let sql = "SELECT (SELECT string_agg(p || ':' || r, ',' ORDER BY p, r) FROM b, c WHERE b.p <> a.x AND c.r >= a.y)
               FROM a ORDER BY x";
    assert_eq!(column(&mut s, sql), "2:2,2:3,2:6,3:2,3:3,3:6|1:3,1:6,3:3,3:6|1:6,2:6,3:6");
}

#[test]
fn nested_lateral_items_read_every_row_around_them() {
    let mut s = session();
    let sql = "SELECT (SELECT string_agg(l.v::text, ',' ORDER BY l.v) FROM b, LATERAL (
                   SELECT c.r * 100 + b.p * 10 + b3.p AS v FROM c, b b3
                   WHERE c.r > a.x AND b3.q > b.p AND b3.p <> a.y) l)
               FROM a ORDER BY x";
    let expected = "211,213,221,223,311,313,321,323,611,613,621,623|311,312,321,322,332,611,612,621,622,632\
                    |611,612,613,621,622,623,632";
    assert_eq!(column(&mut s, sql), expected);
}

#[test]
fn a_nested_set_operation_reads_the_outer_row() {
    let mut s = session();
    let sql = "SELECT ARRAY((SELECT x UNION ALL SELECT y) UNION ALL (SELECT r FROM c WHERE r > a.x ORDER BY r))::text
               FROM a ORDER BY x";
    assert_eq!(column(&mut s, sql), "{1,2,2,3,6}|{2,3,3,6}|{5,6,6}");
}

#[test]
fn a_set_operation_or_values_list_is_compared_through_a_cast() {
    let mut s = session();
    let sql = "SELECT x::text FROM a WHERE x::int8 IN (SELECT y FROM a UNION SELECT r FROM c WHERE r = a.x) ORDER BY x";
    assert_eq!(column(&mut s, sql), "2");
    let sql = "SELECT x::text FROM a WHERE (x::int8 + 1) IN (VALUES (y), (0)) ORDER BY x";
    assert_eq!(column(&mut s, sql), "1|2|5");
    let sql = "SELECT ('a'::regclass::oid IN (SELECT 'c'::regclass UNION ALL VALUES ('a'::regclass)))::text";
    assert_eq!(column(&mut s, sql), "true");
}
