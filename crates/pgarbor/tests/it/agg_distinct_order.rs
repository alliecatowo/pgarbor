//! PostgreSQL implements `agg(DISTINCT ...)` by sorting, so order-sensitive aggregates see their
//! distinct inputs ascending with NULLS LAST. Expected values were taken from PostgreSQL 18.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)[0]
        .iter()
        .map(|d| match d {
            Datum::Text(t) => t.clone(),
            other => panic!("expected text from {sql}: {other:?}"),
        })
        .collect()
}

#[test]
fn distinct_aggregates_receive_sorted_input() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");

    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT x)::text FROM (VALUES (3),(NULL),(1),(3),(2),(NULL)) v(x)"),
        ["{1,2,3,NULL}"]
    );
    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT x ORDER BY x DESC)::text FROM (VALUES (3),(NULL),(1),(2)) v(x)"),
        ["{NULL,3,2,1}"]
    );
    assert_eq!(
        text(
            &mut s,
            "SELECT string_agg(DISTINCT x, ','), json_agg(DISTINCT x)::text \
             FROM (VALUES ('b'),('a'),('b'),(NULL)) v(x)"
        ),
        ["a,b", r#"["a", "b", null]"#]
    );
    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT ARRAY[x])::text FROM (VALUES (2),(1),(2)) v(x)"),
        ["{{1},{2}}"]
    );
    // Later arguments break ties between equal leading ones.
    assert_eq!(
        text(
            &mut s,
            "SELECT json_object_agg(DISTINCT k, v)::text FROM (VALUES ('b',2),('a',3),('b',1),('b',2)) t(k,v)"
        ),
        [r#"{ "a" : 3, "b" : 1, "b" : 2 }"#]
    );
}

#[test]
fn distinct_aggregates_sort_within_each_group() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let out = rows(
        &mut s,
        "SELECT g, array_agg(DISTINCT x)::text FROM (VALUES (2,9),(1,5),(2,4),(1,7),(2,9)) t(g,x) \
         GROUP BY g ORDER BY g",
    );
    assert_eq!(
        out,
        vec![
            vec![Datum::Int4(1), Datum::Text("{5,7}".into())],
            vec![Datum::Int4(2), Datum::Text("{4,9}".into())],
        ]
    );
}

#[test]
fn distinct_sort_follows_the_argument_type_and_filter() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE color AS ENUM ('red', 'mauve')");
    execute(&mut s, "CREATE DOMAIN shade AS color");
    execute(&mut s, "CREATE TABLE t(id int primary key, e color, d shade)");
    execute(&mut s, "INSERT INTO t VALUES (1,'mauve','mauve'), (2,'red','red'), (3,'mauve','mauve')");

    // Enum (and domain-over-enum) declaration order, not label order.
    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT e)::text, array_agg(DISTINCT d)::text FROM t"),
        ["{red,mauve}", "{red,mauve}"]
    );
    assert_eq!(
        text(&mut s, "SELECT string_agg(DISTINCT x COLLATE \"C\", ',') FROM (VALUES ('b'),('A'),('a')) v(x)"),
        ["A,a,b"]
    );
    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT x) FILTER (WHERE x > 1)::text FROM (VALUES (3),(1),(2),(3)) v(x)"),
        ["{2,3}"]
    );
}

#[test]
fn distinct_evaluates_a_volatile_argument_once_per_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE seq");
    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT nextval('seq'))::text FROM (VALUES (1),(2),(3)) v(x)"),
        ["{1,2,3}"]
    );
    assert_eq!(
        text(&mut s, "SELECT array_agg(DISTINCT x ORDER BY x DESC)::text || nextval('seq') FROM (VALUES (1),(2)) v(x)"),
        ["{2,1}4"]
    );
}

/// A DISTINCT aggregate has no collation-specific sort of its own to lose: whatever collation the
/// argument carries, its order is the order `ORDER BY` gives the same expression.
#[test]
fn distinct_order_matches_order_by_under_any_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE w(c text COLLATE \"C\", p text COLLATE \"POSIX\", d text)");
    execute(&mut s, "INSERT INTO w SELECT x, x, x FROM (VALUES ('b'),('A'),('a'),('B'),('é'),('b')) v(x)");

    for arg in ["c", "p", "d", "d COLLATE \"C\"", "d COLLATE \"POSIX\"", "d COLLATE \"default\""] {
        let distinct = text(&mut s, &format!("SELECT string_agg(DISTINCT {arg}, ',') FROM w"));
        let ordered = text(
            &mut s,
            &format!("SELECT string_agg(x, ',' ORDER BY x) FROM (SELECT DISTINCT {arg} AS x FROM w) q"),
        );
        assert_eq!(distinct, ordered, "{arg}");
        // Code point order, which is what PostgreSQL 18 gives for "C" and "POSIX".
        assert_eq!(distinct, ["A,B,a,b,é"], "{arg}");
    }
}
