//! `UPDATE .. SET col[i] = value` on the fixed-length geometric types. Expected values and SQLSTATEs
//! were observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int, p point, b box, l lseg, ln line, n text, a int[])");
    execute(&mut s, "INSERT INTO t VALUES (1, '(1,2)', '(4,4),(0,0)', '[(1,2),(3,4)]', '{1,2,3}', 'x', '{1}')");
    execute(&mut s, "INSERT INTO t (id) VALUES (2)");
    (db, s)
}

fn texts(s: &mut Session, column: &str) -> Vec<Datum> {
    let sql = format!("SELECT {column}::text FROM t ORDER BY id");
    rows(s, &sql).into_iter().map(|mut r| r.remove(0)).collect()
}

fn state(s: &mut Session, sql: &str) -> (String, String) {
    let err = s.simple_query(sql).expect_err(sql);
    (String::from_utf8_lossy(&err.sqlstate.0).into_owned(), err.message.clone())
}

fn one(value: &str) -> Vec<Datum> {
    vec![Datum::Text(value.into()), Datum::Null]
}

#[test]
fn elements_are_replaced_from_the_old_row_and_null_changes_nothing() {
    let (_db, mut s) = setup();
    execute(&mut s, "UPDATE t SET p[1] = p[0], p[0] = p[1]");
    assert_eq!(texts(&mut s, "p"), one("(2,1)"));
    execute(&mut s, "UPDATE t SET p[1] = NULL, p[2] = NULL");
    assert_eq!(texts(&mut s, "p"), one("(2,1)"));
    execute(&mut s, "UPDATE t SET b[0] = point '(-9,-9)', l[1] = point(9, 9), ln[2] = 5");
    // PostgreSQL stores the box corner as given.
    assert_eq!(texts(&mut s, "b"), one("(-9,-9),(0,0)"));
    assert_eq!(texts(&mut s, "l"), one("[(1,2),(9,9)]"));
    assert_eq!(texts(&mut s, "ln"), one("{1,2,5}"));
}

#[test]
fn int_array_element_assignment_succeeds_as_on_postgresql() {
    // PostgreSQL 18.6: `UPDATE t SET a[1] = 2` on int[] updates both rows, a NULL array
    // becoming {2}.
    let (_db, mut s) = setup();
    execute(&mut s, "UPDATE t SET a[1] = 2");
    assert_eq!(texts(&mut s, "a"), vec![Datum::Text("{2}".into()), Datum::Text("{2}".into())]);
}

#[test]
fn errors_match_postgresql() {
    let (_db, mut s) = setup();
    let cases = [
        ("UPDATE t SET p[2] = 1", "2202E", "array subscript out of range"),
        ("UPDATE t SET b[0][0] = point '(1,1)'", "2202E", "wrong number of array subscripts"),
        ("UPDATE t SET p[NULL] = 1", "22004", "array subscript in assignment must not be null"),
        ("UPDATE t SET p[1] = DEFAULT", "0A000", "cannot set an array element to DEFAULT"),
        ("UPDATE t SET p[1] = 1, p = point(0, 0)", "42601", "multiple assignments to same column \"p\""),
        ("UPDATE t SET p = point(0, 0), p[1] = 1", "42601", "multiple assignments to same column \"p\""),
        ("UPDATE t SET n[1] = 'a'", "42804", "cannot subscript type text because it does not support subscripting"),
        ("UPDATE t SET b[0] = 1", "42804", "subscripted assignment to \"b\" requires type point but expression is of type integer"),
    ];
    for (sql, code, message) in cases {
        let got = state(&mut s, sql);
        assert_eq!(got.0, code, "{sql}: {}", got.1);
        if !message.is_empty() {
            assert_eq!(got.1, message, "{sql}");
        }
    }
}

#[test]
fn a_domain_is_checked_after_the_assignment() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE DOMAIN near AS point CHECK (VALUE[0] < 10)");
    execute(&mut s, "CREATE TABLE d(x near)");
    execute(&mut s, "INSERT INTO d VALUES ('(1,1)')");
    assert_eq!(state(&mut s, "UPDATE d SET x[0] = 20").0, "23514");
    execute(&mut s, "UPDATE d SET x[0] = 3, x[1] = 4");
    let got = rows(&mut s, "SELECT x::text FROM d");
    assert_eq!(got, vec![vec![Datum::Text("(3,4)".into())]]);
}

#[test]
fn conflict_updates_views_and_clause_boundaries() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE k(id int PRIMARY KEY, p point)");
    execute(&mut s, "INSERT INTO k VALUES (1, '(1,2)')");
    execute(&mut s, "INSERT INTO k VALUES (1, '(7,8)') ON CONFLICT (id) DO UPDATE SET p[0] = excluded.p[0] WHERE k.id = 1");
    execute(&mut s, "CREATE VIEW v AS SELECT id AS key, p AS pos FROM k");
    // `IS DISTINCT FROM` inside the value is not the FROM clause.
    let changed = rows(
        &mut s,
        "UPDATE v SET pos[1] = (u.id IS DISTINCT FROM 5)::int FROM t u WHERE u.id = v.key RETURNING pos::text",
    );
    assert_eq!(changed, vec![vec![Datum::Text("(7,1)".into())]]);
}

#[test]
fn nested_insert_assignments_evaluate_once() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE review_nested AS (x int, y int[])");
    execute(&mut s, "CREATE TABLE review_nested_table(c review_nested, a review_nested[])");
    execute(&mut s, "CREATE SEQUENCE review_seq");
    execute(&mut s, "INSERT INTO review_nested_table (c.x, c.y[1], a[1].x, a[1].y[1]) VALUES (nextval('review_seq')::int, 5, nextval('review_seq')::int, 6)");
    assert_eq!(rows(&mut s, "SELECT (c).x,(c).y[1],(a[1]).x,(a[1]).y[1],currval('review_seq') FROM review_nested_table"),
        vec![vec![Datum::Int4(1), Datum::Int4(5), Datum::Int4(2), Datum::Int4(6), Datum::Int8(2)]]);
}

/// Expected rows are PostgreSQL 18.6's.
#[test]
fn multi_row_insert_evaluates_cells_in_list_order() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE s");
    execute(&mut s, "CREATE TABLE t(a int[], b int DEFAULT nextval('s'), g int GENERATED ALWAYS AS (b*10) STORED, i int GENERATED ALWAYS AS IDENTITY, c int)");
    execute(&mut s, "INSERT INTO t(a[1],b,a[2]) VALUES (nextval('s'),nextval('s'),nextval('s')),(nextval('s'),nextval('s'),nextval('s'))");
    execute(&mut s, "INSERT INTO t(a[1],b,g,i,a[2]) VALUES (nextval('s'),DEFAULT,DEFAULT,DEFAULT,nextval('s')),(nextval('s'),(SELECT 0),DEFAULT,DEFAULT,nextval('s'))");
    execute(&mut s, "INSERT INTO t(a[1],b,i,a[2]) OVERRIDING USER VALUE VALUES (nextval('s'),nextval('s'),99,nextval('s')),(nextval('s'),nextval('s'),99,nextval('s'))");
    execute(&mut s, "INSERT INTO t(a[1],b,a[2]) VALUES ((SELECT 100),1,(SELECT 101)),(2,(SELECT max(x) FROM (VALUES (100)) w(x)),3)");
    let row = |a: &str, b: i32, g: i32, i: i32| vec![Datum::Text(a.into()), Datum::Int4(b), Datum::Int4(g), Datum::Int4(i)];
    assert_eq!(rows(&mut s, "SELECT a::text,b,g,i FROM t ORDER BY i"), vec![
        row("{1,3}", 2, 20, 1), row("{4,6}", 5, 50, 2), row("{7,9}", 8, 80, 3), row("{10,11}", 0, 0, 4),
        row("{12,14}", 13, 130, 5), row("{15,17}", 16, 160, 6), row("{100,101}", 1, 10, 7), row("{2,3}", 100, 1000, 8),
    ]);
    execute(&mut s, "CREATE VIEW vw AS SELECT a,b FROM t");
    assert_eq!(rows(&mut s, "INSERT INTO vw(a[1],b,a[2]) VALUES (1,DEFAULT,2),(3,DEFAULT,4) RETURNING a::text, b"),
        vec![vec![Datum::Text("{1,2}".into()), Datum::Int4(18)], vec![Datum::Text("{3,4}".into()), Datum::Int4(19)]]);
}
