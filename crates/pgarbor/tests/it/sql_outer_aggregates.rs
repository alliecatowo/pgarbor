//! Aggregates written in a sub-select but evaluated by an enclosing query (PostgreSQL `agglevelsup`).
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn assert_rows(session: &mut Session, sql: &str, values: &str) {
    let expected = format!("{:?}", rows(session, values));
    assert_eq!(format!("{:?}", rows(session, sql)), expected, "{sql}");
}

fn assert_error(session: &mut Session, sql: &str, message: &str, at: &str) {
    let error = session.simple_query(sql).expect_err(sql);
    assert_eq!(error.message, message, "{sql}");
    let offset = sql.find(at).expect(at) as u32 + 1;
    assert_eq!(error.position, Some(offset), "{sql}");
}

fn setup(db: &Database) -> Session {
    let mut s = session(db, "main");
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, name text)",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "CREATE TABLE g (k int, v int)",
        "INSERT INTO g VALUES (1, 10), (1, 20), (2, 5)",
    ] {
        s.simple_query(sql).unwrap();
    }
    s
}

#[test]
fn an_enclosing_query_evaluates_the_aggregate() {
    let db = Database::in_memory().unwrap();
    let mut s = setup(&db);
    for (sql, values) in [
        ("SELECT (SELECT (SELECT count(t.id))) FROM t", "VALUES (3::bigint)"),
        ("SELECT (SELECT x FROM (SELECT sum(t.id) AS x) q) FROM t", "VALUES (6::bigint)"),
        ("SELECT (SELECT 1 WHERE count(t.id) > 0) FROM t", "VALUES (1)"),
        ("SELECT (SELECT sum(u.id + count(t.id)) FROM t u)::int FROM t", "VALUES (15)"),
        ("SELECT (SELECT count(t.id) UNION ALL SELECT 5 LIMIT 1) FROM t", "VALUES (3::bigint)"),
        ("SELECT (VALUES (count(t.id))) FROM t", "VALUES (3::bigint)"),
        ("SELECT (WITH w AS (SELECT count(t.id) AS c) SELECT c FROM w) FROM t", "VALUES (3::bigint)"),
        ("SELECT (SELECT count(*) FILTER (WHERE t.id > 1)) FROM t", "VALUES (2::bigint)"),
        ("SELECT (SELECT string_agg(t.name, ',' ORDER BY t.id DESC)) FROM t", "VALUES ('c,b,a')"),
        ("SELECT k, (SELECT sum(g.v + 1) FROM t LIMIT 1)::int FROM g GROUP BY k ORDER BY k", "VALUES (1, 32), (2, 6)"),
        ("SELECT k FROM g GROUP BY k ORDER BY (SELECT sum(g.v))", "VALUES (2), (1)"),
        ("SELECT sum(id)::int, (SELECT sum(t.id) + max(t.id))::int FROM t", "VALUES (6, 9)"),
        // The outer aggregate itself reads a column of a query further out.
        ("SELECT id, (SELECT (SELECT sum(g.v + t.id)) FROM g)::int FROM t ORDER BY id", "VALUES (1, 38), (2, 41), (3, 44)"),
        // Functionally dependent columns reach sub-selects of a grouped query.
        ("SELECT id, (SELECT t.name) FROM t GROUP BY id ORDER BY id", "VALUES (1, 'a'), (2, 'b'), (3, 'c')"),
    ] {
        assert_rows(&mut s, sql, values);
    }
}

#[test]
fn the_owning_query_decides_where_the_aggregate_may_stand() {
    let db = Database::in_memory().unwrap();
    let mut s = setup(&db);
    let nested = "aggregate function calls cannot be nested";
    for (sql, message, at) in [
        ("SELECT 1 FROM t WHERE (SELECT count(t.id)) > 0", "aggregate functions are not allowed in WHERE", "count"),
        ("SELECT 1 FROM t JOIN t b ON (SELECT count(b.id)) > 0", "aggregate functions are not allowed in JOIN conditions", "count"),
        ("SELECT 1 FROM t GROUP BY (SELECT count(t.id))", "aggregate functions are not allowed in GROUP BY", "count"),
        ("UPDATE t SET id = (SELECT count(t.id))", "aggregate functions are not allowed in UPDATE", "count"),
        ("DELETE FROM t RETURNING (SELECT count(t.id))", "aggregate functions are not allowed in RETURNING", "count"),
        (
            "SELECT 1 FROM t, LATERAL (SELECT (SELECT count(t.id))) x",
            "aggregate functions are not allowed in FROM clause of their own query level",
            "count",
        ),
        ("SELECT (SELECT sum(count(t.id)) FROM t u) FROM t", nested, "count"),
        ("SELECT sum((SELECT count(t.id))) FROM t", nested, "count"),
    ] {
        assert_error(&mut s, sql, message, at);
    }
}

#[test]
fn sub_selects_reach_through_derived_tables() {
    let db = Database::in_memory().unwrap();
    let mut s = setup(&db);
    for (sql, values) in [
        ("SELECT (SELECT x FROM (SELECT t.id AS x) q) FROM t ORDER BY id", "VALUES (1), (2), (3)"),
        ("SELECT (SELECT max(x) FROM (SELECT t.id AS x UNION ALL SELECT 2) q) FROM t ORDER BY id", "VALUES (2), (2), (3)"),
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM (SELECT k AS x FROM g) q WHERE q.x = t.id) ORDER BY id", "VALUES (1), (2)"),
        ("SELECT id, x FROM t, LATERAL (SELECT t.id * 2 AS x UNION ALL SELECT 0) q WHERE x > 0 ORDER BY id", "VALUES (1, 2), (2, 4), (3, 6)"),
        ("SELECT (VALUES (t.id) UNION ALL SELECT 9 LIMIT 1) FROM t ORDER BY id", "VALUES (1), (2), (3)"),
    ] {
        assert_rows(&mut s, sql, values);
    }
}
