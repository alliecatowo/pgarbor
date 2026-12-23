//! Types that PostgreSQL can sort but not hash: a plan must not match their values by hashing, and a
//! recursive UNION, which can only hash, is refused. Recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    let line = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line)) => line.trim_start_matches([' ', '-', '>']).to_string(),
        other => format!("{other:?}"),
    };
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}")).into_iter().map(line).collect()
}

#[test]
fn recursive_union_needs_hash_functions() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE cb AS (a int, b varbit); CREATE DOMAIN db AS varbit");
    for value in ["'01'::varbit", "'1'::bit", "1::money", "'a'::tsvector", "'a'::tsquery", "ARRAY['1'::varbit]", "ROW(1, '1')::cb", "'1'::db"] {
        let sql = format!("WITH RECURSIVE t(n) AS (SELECT {value} UNION SELECT n FROM t) SELECT * FROM t");
        let e = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", "could not implement recursive UNION"), "{sql}");
        assert_eq!(e.detail.as_deref(), Some("All column datatypes must be hashable."), "{sql}");
        assert_eq!(e.position, None, "{sql}");
    }
    // The fields of an anonymous record show only when it is hashed.
    let e = s
        .simple_query("WITH RECURSIVE t(n) AS (SELECT ROW(1, '1'::varbit) UNION SELECT n FROM t) SELECT * FROM t")
        .expect_err("a record with a bit string");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42883", "could not identify a hash function for type bit varying"));
    for value in ["ROW(1, 2)", "ARRAY[ROW(1, 2)]", "'[1,2]'::int4range", "'{}'::jsonb"] {
        let sql = format!("WITH RECURSIVE t(n) AS (SELECT {value} UNION SELECT n FROM t) SELECT * FROM t");
        assert_eq!(rows(&mut s, &sql).len(), 1, "{sql}");
    }
}

#[test]
fn unhashable_values_are_sorted() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE bt(a varbit, b money, c int);
         INSERT INTO bt SELECT g::bit(12)::varbit, g::money, g FROM generate_series(1, 3000) g;
         ANALYZE bt",
    );
    assert_eq!(plan(&mut s, "SELECT a, count(*) FROM bt GROUP BY a")[0], "GroupAggregate");
    assert_eq!(plan(&mut s, "SELECT DISTINCT b FROM bt")[0], "Unique");
    assert_eq!(plan(&mut s, "SELECT 1 FROM bt x JOIN bt y ON x.a = y.a")[0], "Merge Join");
    assert_eq!(plan(&mut s, "SELECT 1 FROM bt x JOIN bt y ON x.b = y.b")[0], "Merge Join");
}
