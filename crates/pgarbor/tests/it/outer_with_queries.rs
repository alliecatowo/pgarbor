//! WITH queries that are not inlined and read columns of the queries around them. The results are those of
//! PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

/// `(query, its rows as text)`, each row as PostgreSQL prints the record.
const RESULTS: &[(&str, &str)] = &[
    (
        "SELECT id, (WITH RECURSIVE r(x) AS (SELECT o.n UNION ALL SELECT x - 1 FROM r WHERE x > 0) SELECT count(*) FROM r) FROM o ORDER BY id",
        "(1,4) (2,3) (3,1) (4,3) (5,3)",
    ),
    (
        "SELECT id, (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < o.n) SELECT sum(x) FROM r) FROM o ORDER BY id",
        "(1,6) (2,3) (3,1) (4,3) (5,3)",
    ),
    (
        "SELECT id, (WITH RECURSIVE r(x) AS (SELECT 1 UNION SELECT (x * o.id) % 7 FROM r) SELECT string_agg(x::text, '-' ORDER BY x) FROM r) FROM o ORDER BY id",
        "(1,1) (2,1-2-4) (3,1-2-3-4-5-6) (4,1-2-4) (5,1-2-3-4-5-6)",
    ),
    (
        "SELECT id, (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT x FROM r OFFSET o.n LIMIT 1) FROM o ORDER BY id",
        "(1,4) (2,3) (3,1) (4,3) (5,3)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT sum(a) FROM m) FROM o ORDER BY id",
        "(1,) (2,15) (3,18) (4,15) (5,15)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT sum(x.a) FROM m x JOIN m y USING (a)) FROM o ORDER BY id",
        "(1,) (2,15) (3,18) (4,15) (5,15)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT (SELECT max(a) FROM m)) FROM o ORDER BY id",
        "(1,) (2,8) (3,9) (4,8) (5,8)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT count(*) FROM t WHERE a NOT IN (SELECT a FROM m)) FROM o ORDER BY id",
        "(1,9) (2,6) (3,6) (4,6) (5,6)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n), k AS MATERIALIZED (SELECT a + o.id AS c FROM m) SELECT sum(c) FROM k) FROM o ORDER BY id",
        "(1,) (2,21) (3,27) (4,27) (5,30)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT o.n AS v), k AS MATERIALIZED (SELECT v FROM m) SELECT v FROM k) FROM o ORDER BY id",
        "(1,3) (2,2) (3,0) (4,2) (5,2)",
    ),
    (
        "SELECT id, (WITH RECURSIVE a AS MATERIALIZED (SELECT z + 1 AS z FROM b), b AS MATERIALIZED (SELECT o.n AS z) SELECT z FROM a) FROM o ORDER BY id",
        "(1,4) (2,3) (3,1) (4,3) (5,3)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT sum(x) FROM (WITH k AS MATERIALIZED (SELECT a + o.id AS x FROM m) SELECT x FROM k WHERE x > (SELECT min(x) FROM k)) q) FROM o ORDER BY id",
        "(1,) (2,17) (3,21) (4,21) (5,23)",
    ),
    (
        "SELECT o.id, l.x FROM o, LATERAL (WITH RECURSIVE r(x) AS (SELECT o.n UNION ALL SELECT x - 1 FROM r WHERE x > 0) SELECT x FROM r) l ORDER BY 1, 2",
        "(1,0) (1,1) (1,2) (1,3) (2,0) (2,1) (2,2) (3,0) (4,0) (4,1) (4,2) (5,0) (5,1) (5,2)",
    ),
    (
        "SELECT o.id, l.a FROM o LEFT JOIN LATERAL (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT a FROM m) l ON true ORDER BY 1, 2",
        "(1,) (2,2) (2,5) (2,8) (3,3) (3,6) (3,9) (4,2) (4,5) (4,8) (5,2) (5,5) (5,8)",
    ),
    (
        "SELECT o.id, (SELECT sum(q.x) FROM t, LATERAL (WITH m AS MATERIALIZED (SELECT t.a * o.n AS x) SELECT x FROM m) q) FROM o ORDER BY 1",
        "(1,135) (2,90) (3,0) (4,90) (5,90)",
    ),
    (
        "SELECT n, (WITH m AS MATERIALIZED (SELECT sum(o.id) AS s) SELECT s FROM m) FROM o GROUP BY n ORDER BY n",
        "(0,3) (2,11) (3,1)",
    ),
    (
        "SELECT id FROM o WHERE n IN (WITH m AS MATERIALIZED (SELECT b FROM t WHERE a = o.id) SELECT b FROM m) ORDER BY id",
        "(2) (3) (5)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT o.n * 100 + nextval('sq') AS v) SELECT x.v || '=' || y.v FROM m x, m y) FROM o ORDER BY id",
        "(1,301=301) (2,202=202) (3,3=3) (4,204=204) (5,205=205)",
    ),
    (
        "SELECT id, (WITH m AS MATERIALIZED (SELECT nextval('sq') AS v) SELECT v + o.n FROM m) FROM o ORDER BY id",
        "(1,9) (2,8) (3,6) (4,8) (5,8)",
    ),
];

#[test]
fn a_with_query_runs_again_for_each_row_around_it() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE o (id int PRIMARY KEY, n int); INSERT INTO o VALUES (1, 3), (2, 2), (3, 0), (4, 2), (5, 2);
         CREATE TABLE t (a int, b int); INSERT INTO t SELECT i, i % 3 FROM generate_series(1, 9) i;
         CREATE SEQUENCE sq",
    );
    for (query, expected) in RESULTS {
        let got = rows(&mut s, &format!("SELECT coalesce(string_agg(q::text, ' '), '') FROM ({query}) q"));
        assert_eq!(got, vec![vec![Datum::Text(expected.to_string())]], "{query}");
    }
}

#[test]
fn a_view_keeps_the_names_of_outer_columns_in_its_with_queries() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE o (id int, n int); CREATE TABLE t (a int, b int);
         CREATE VIEW v AS SELECT id, (WITH m AS MATERIALIZED (SELECT a FROM t WHERE b = o.n) SELECT sum(a) FROM m) s FROM o;
         INSERT INTO o VALUES (1, 1), (2, 5); INSERT INTO t VALUES (7, 1), (8, 1)",
    );
    let shown = rows(&mut s, "SELECT pg_get_viewdef('v'::regclass) LIKE '%WHERE (t.b = o.n)%'");
    assert_eq!(shown, vec![vec![Datum::Bool(true)]]);
    let got = rows(&mut s, "SELECT string_agg(v::text, ' ' ORDER BY id) FROM v");
    assert_eq!(got, vec![vec![Datum::Text("(1,15) (2,)".into())]]);
}

#[test]
fn with_items_inside_a_recursive_term_are_made_anew_each_iteration() {
    let dir = tempfile::tempdir().unwrap();
    let db = pgarbor::Database::create(dir.path().join("t.db"), Default::default()).unwrap();
    let mut s = crate::support::session(&db, "main");
    let sql = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL \
               (WITH a AS MATERIALIZED (SELECT n + 1 AS m FROM r), b AS MATERIALIZED (SELECT m FROM a) \
                SELECT m FROM b WHERE m <= 4)) SELECT sum(n) FROM r";
    assert_eq!(crate::support::seen(&mut s, sql), "10");
}

#[test]
fn a_rule_action_reaches_a_temporary_table_it_names_without_schema() {
    let dir = tempfile::tempdir().unwrap();
    let db = pgarbor::Database::create(dir.path().join("t.db"), Default::default()).unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TEMP TABLE a (i int)",
        "CREATE TEMP TABLE b (i int)",
        "CREATE RULE r AS ON INSERT TO a DO INSTEAD INSERT INTO b VALUES (new.i)",
        "INSERT INTO a VALUES (1)",
    ] {
        crate::support::execute(&mut s, sql);
    }
    assert_eq!(crate::support::seen(&mut s, "SELECT i FROM b"), "1");
}
