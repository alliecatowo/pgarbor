//! Sub-selects that read columns of the queries around them, at depths and in places the recorded cases do not reach.
//! Expected rows are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE TABLE t1 (a int, b int, c int)",
        "CREATE TABLE t2 (a int, b int, d int)",
        "CREATE TABLE t3 (a int PRIMARY KEY, c int, e int)",
        "INSERT INTO t1 SELECT i, i % 3, nullif(i % 5, 2) FROM generate_series(1, 8) i",
        "INSERT INTO t2 SELECT i % 6, i % 4, i FROM generate_series(1, 9) i",
        "INSERT INTO t3 SELECT i, i % 2, nullif(i, 3) FROM generate_series(1, 6) i",
    ] {
        execute(&mut s, sql);
    }
    s
}

/// The single text column `sql` returns.
fn texts(s: &mut Session, sql: &str) -> Vec<Option<String>> {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.into_iter().next() {
            Some(Datum::Null) | None => None,
            Some(Datum::Text(t)) => Some(t.to_string()),
            Some(other) => panic!("not text: {other:?}"),
        })
        .collect()
}

fn check(s: &mut Session, sql: &str, expected: &str) {
    let got = texts(s, &format!("SELECT string_agg(coalesce(v::text, '-'), ' ' ORDER BY a) FROM ({sql}) x(a, v)"));
    assert_eq!(got, [Some(expected.to_string())], "{sql}");
}

#[test]
fn materialized_ctes_read_outer_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    for (sql, expected) in [
        // One body, read once and twice, in a scalar sub-select, a LATERAL query and inside each other.
        ("SELECT a, (WITH q AS MATERIALIZED (SELECT y.d FROM t2 y WHERE y.a = x.a) SELECT max(q1.d + q2.d) FROM q q1, q q2) FROM t1 x", "14 16 18 8 10 - - -"),
        ("SELECT x.a, z.p FROM t1 x, LATERAL (WITH q(p) AS MATERIALIZED (SELECT x.b) SELECT p FROM q) z", "1 2 0 1 2 0 1 2"),
        ("SELECT a, (WITH q AS MATERIALIZED (SELECT x.a AS p) SELECT (WITH w AS MATERIALIZED (SELECT q.p + x.b AS z FROM q) SELECT max(w.z + q.p) FROM w) FROM q) FROM t1 x", "3 6 6 9 12 12 15 18"),
        // A sub-select that reads nothing else of the outer query is run again for each outer row too.
        ("SELECT a, (WITH q AS MATERIALIZED (SELECT x.a AS p) SELECT count(*) FROM t2 WHERE t2.a IN (SELECT p FROM q)) FROM t1 x", "2 2 2 1 1 0 0 0"),
        ("SELECT a, (WITH q AS MATERIALIZED (SELECT x.a AS p), r AS MATERIALIZED (SELECT p + 1 AS p FROM q) SELECT max(p) FROM r) FROM t1 x", "2 3 4 5 6 7 8 9"),
        // Recursive ones, with the outer column in either term.
        ("SELECT a, (WITH RECURSIVE r(n) AS (SELECT x.a UNION ALL SELECT n - 1 FROM r WHERE n > 0) SELECT sum(n) FROM r) FROM t1 x", "1 3 6 10 15 21 28 36"),
        ("SELECT a, (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < x.a) SELECT sum(n) FROM r) FROM t1 x", "1 3 6 10 15 21 28 36"),
        // A volatile body returns the same rows to all its readers.
        ("SELECT a, (WITH q AS (SELECT random() AS r, x.a) SELECT count(*) FROM q q1, q q2 WHERE q1.r = q2.r AND q1.a = x.a) FROM t1 x", "1 1 1 1 1 1 1 1"),
    ] {
        check(&mut s, sql, expected);
    }
}

#[test]
fn with_queries_put_in_place_keep_their_outer_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    for (sql, expected) in [
        // The column reaches a derived table inside the WITH query.
        ("SELECT a, (SELECT count(*) FROM t1 y WHERE y.a NOT IN (WITH q(p) AS NOT MATERIALIZED (SELECT z.a FROM (SELECT a, b FROM t2 LIMIT 100) z WHERE z.b = x.b) SELECT q.p FROM q)) FROM t1 x", "5 7 6 5 7 6 5 7"),
        // A WITH query of a WITH query, below LATERAL.
        ("SELECT x.a, z.q FROM t1 x, LATERAL (WITH a(p, q) AS (WITH b(p) AS NOT MATERIALIZED (SELECT min(1) FROM t2 y WHERE x.a = y.a) SELECT b.p, 0 FROM b WHERE 1 <= b.p) SELECT a.q FROM a) z", "0 0 0 0 0"),
        // The outer query reads the column that the WITH query does.
        ("SELECT x.a, (WITH q(p) AS MATERIALIZED (SELECT min(1) FROM t1 y HAVING x.b <= x.a) SELECT x.a FROM q) FROM t1 x", "1 2 3 4 5 6 7 8"),
    ] {
        check(&mut s, sql, expected);
    }
}

#[test]
fn sub_selects_in_calls_and_keys() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    for (sql, expected) in [
        ("SELECT 1, max((SELECT x.a)) + max((SELECT x.a)) * 2 FROM t1 x", "24"),
        ("SELECT x.a, (SELECT max((SELECT x.a) + z.a) FROM t3 z) FROM t1 x", "7 8 9 10 11 12 13 14"),
        ("SELECT x.a, (SELECT count(*) FILTER (WHERE (SELECT x.a) > z.a) FROM t3 z) FROM t1 x", "0 1 2 3 4 5 6 6"),
        ("SELECT 1, array_agg((SELECT x.a) ORDER BY (SELECT -x.a)) FROM t1 x", "{8,7,6,5,4,3,2,1}"),
        ("SELECT (SELECT x.a / 3), count(*) FROM t1 x GROUP BY (SELECT x.a / 3)", "2 3 3"),
        ("SELECT count(*), max((SELECT x.a)) FROM t1 x HAVING max((SELECT x.a)) > 3 AND (SELECT 1) = 1", "8"),
        ("SELECT a, sum((SELECT x.a)) OVER (PARTITION BY (SELECT x.b) ORDER BY (SELECT -x.a)) FROM t1 x", "12 15 9 11 13 6 7 8"),
        ("SELECT a, count(*) FILTER (WHERE (SELECT x.a) > 3) OVER (ORDER BY (SELECT x.a) ROWS BETWEEN (SELECT 1) PRECEDING AND CURRENT ROW) FROM t1 x", "0 0 0 1 2 2 2 2"),
        ("SELECT b, max(max((SELECT x.a))) OVER (ORDER BY (SELECT x.b)) FROM t1 x GROUP BY b", "6 7 8"),
    ] {
        check(&mut s, sql, expected);
    }
}

/// `depth` joins, each the left side of the next in parentheses.
fn nested_joins(depth: usize, innermost: &str, join: impl Fn(usize) -> String) -> String {
    let joins: String = (1..=depth).map(|i| format!("{})", join(i))).collect();
    format!("{}{innermost} t0{joins}", "(".repeat(depth))
}

#[test]
fn deep_joins_stop_where_postgresql_stops() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    // Read without its needless parentheses, a nest gives the rows it gives with them.
    let on = |i: usize| format!(" LEFT JOIN t3 t{i} ON t{i}.a = t{}.a AND (t{i}.c IS DISTINCT FROM (((5))))", i - 1);
    let sql = format!("SELECT count(*)::text || ' ' || count(t40.a) FROM {}", nested_joins(40, "t1", on));
    assert_eq!(texts(&mut s, &sql), [Some("8 6".to_string())]);
    // PostgreSQL runs out of stack at about 6200 joins; it finds that out before it looks at any table.
    let cross = |i: usize| format!(" CROSS JOIN t1 t{i}");
    let sql = format!("SELECT count(*) FROM {}", nested_joins(9900, "t1", cross));
    let err = s.simple_query(&sql).expect_err("too deep");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("54001", "stack depth limit exceeded"));
    let sql = format!("SELECT count(*) FROM {}", nested_joins(6000, "missing", cross));
    let err = s.simple_query(&sql).expect_err("no such table");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42P01", "relation \"missing\" does not exist"));
}
