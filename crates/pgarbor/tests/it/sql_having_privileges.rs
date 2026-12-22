use crate::support::{execute, session};
use pgarbor::Database;

/// PostgreSQL 18.6: HAVING without aggregates or GROUP BY never reads its input, but the query
/// still needs `SELECT` on everything it names.
#[test]
fn having_without_grouping_still_checks_select_privileges() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r",
        "CREATE TABLE t(a int, b int)",
        "CREATE TABLE u(a int)",
        "CREATE TABLE ok(a int, b int)",
        "GRANT SELECT(a) ON ok TO r",
        "CREATE VIEW vinv WITH (security_invoker) AS SELECT * FROM t",
        "GRANT SELECT ON vinv TO r",
        "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql AS 'select 1'",
        "REVOKE EXECUTE ON FUNCTION f() FROM public",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    let mut wrong = Vec::new();
    for (sql, denied) in [
        ("SELECT 1 FROM t HAVING true", Some("table t")),
        ("SELECT 1 FROM t HAVING false", Some("table t")),
        ("SELECT 1 FROM ok WHERE b > 0 HAVING true", Some("table ok")),
        ("SELECT 1 FROM ok WHERE a > 0 HAVING true", None),
        ("SELECT 1 FROM vinv HAVING true", Some("table t")),
        ("SELECT 1 FROM (SELECT * FROM t) q HAVING true", Some("table t")),
        ("SELECT 1 FROM ok WHERE EXISTS(SELECT 1 FROM u) HAVING true", Some("table u")),
        ("SELECT 1 FROM (SELECT * FROM ok WHERE a IN (SELECT a FROM u)) q HAVING true", Some("table ok")),
        ("WITH c AS (SELECT * FROM t) SELECT 1 FROM c HAVING true", Some("table t")),
        ("SELECT 1 FROM ok x JOIN ok y USING (b) HAVING true", Some("table ok")),
        ("SELECT 1 FROM t, ok HAVING true", Some("table t")),
        ("SELECT count(*) FROM (SELECT 1 FROM t HAVING true) q WHERE false", Some("table t")),
        ("SELECT 1 FROM f() HAVING true", None),
    ] {
        let got = s.simple_query(sql).err().map(|e| (e.sqlstate.code().to_string(), e.message));
        let expected = denied.map(|d| ("42501".to_string(), format!("permission denied for {d}")));
        if got != expected {
            wrong.push((sql, got));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Each CTE names the one before twice: walking every reference path would never finish.
#[test]
fn having_privilege_walk_visits_each_cte_once() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in ["CREATE ROLE r", "CREATE TABLE t(a int)", "SET ROLE r"] {
        execute(&mut s, sql);
    }
    let mut sql = String::from("WITH c0 AS MATERIALIZED (SELECT a FROM t)");
    for i in 1..=40 {
        let p = i - 1;
        sql.push_str(&format!(", c{i} AS MATERIALIZED (SELECT x.a FROM c{p} x, c{p} y)"));
    }
    sql.push_str(" SELECT 1 FROM c40 HAVING true");
    let error = s.simple_query(&sql).expect_err("no SELECT on t");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("42501", "permission denied for table t"));
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "GRANT SELECT ON t TO r");
    execute(&mut s, "SET ROLE r");
    execute(&mut s, &sql);
}

