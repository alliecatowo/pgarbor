//! End-to-end tests for Wave 76 closures: `SQL-13 = 0` (nested `WITH` outer aggregate),
//! `SQL-25` (nested updatable view DML with subquery), `SQL-28` (`42601` invalid rule actions),
//! and `SQL-43` (row-comparison sub-select deparse via `pg_get_viewdef`).
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave76_sql13_sql25_sql28_sql43() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // SQL-13 = 0: outer aggregate containing a sub-select referencing an outer CTE below an intermediate WITH.
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH c AS (SELECT 10 AS x) \
             SELECT (WITH d AS (SELECT 20 AS y) \
                     SELECT sum(t.a + (SELECT x FROM c)) + (SELECT y FROM d))::text \
             FROM (VALUES (1), (2)) AS t(a)",
        )?,
        "43"
    );
    // Local CTE inside the outer aggregate's own sub-select stays valid.
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT (WITH d AS (SELECT 5 AS y) \
                     SELECT sum(t.a + (WITH inner_c AS (SELECT 10 AS z) SELECT z FROM inner_c)) + (SELECT y FROM d))::text \
             FROM (VALUES (1), (2)) AS t(a)",
        )?,
        "28"
    );
    // Nested CTE inside an outer-level aggregate is rejected with 0A000 (PG parse_agg.c:704).
    let err = s
        .simple_query(
            "SELECT (WITH d AS (SELECT 20 AS y) SELECT sum(t.a + (SELECT y FROM d))) \
             FROM (VALUES (1), (2)) AS t(a)",
        )
        .expect_err("outer-level aggregate cannot use a nested CTE");
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
    assert!(err.message.contains("outer-level aggregate cannot use a nested CTE"), "got: {}", err.message);

    // SQL-25: nested updatable view where inner view column contains a correlated scalar subquery.
    s.simple_query(
        "CREATE TABLE w76_base (id int PRIMARY KEY, x int); \
         INSERT INTO w76_base VALUES (1, 10), (2, 20), (3, 30); \
         CREATE TABLE w76_lut (k int PRIMARY KEY, m int); \
         INSERT INTO w76_lut VALUES (10, 100), (20, 200), (30, 300); \
         CREATE VIEW w76_v1 AS SELECT id, x, (SELECT m FROM w76_lut l WHERE l.k = w76_base.x) AS s FROM w76_base; \
         CREATE VIEW w76_v2 AS SELECT id, x, s FROM w76_v1 WHERE EXISTS (SELECT 1 WHERE w76_v1.s >= 200);",
    )?;
    s.simple_query("DELETE FROM w76_v2 WHERE id = 1")?; // filtered out by EXISTS (s >= 200): no-op
    s.simple_query("DELETE FROM w76_v2 WHERE id = 2")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT string_agg(id::text, ',' ORDER BY id) FROM w76_base")?,
        "1,3"
    );

    // SQL-28: illegal rule actions return 42601 SYNTAX_ERROR; legal NOTIFY/INSERT succeed.
    s.simple_query("CREATE TABLE w76_rt (a int); CREATE TABLE w76_log (a int);")?;
    for (bad, near) in [
        ("CREATE RULE w76_bad1 AS ON INSERT TO w76_rt DO ALSO CREATE TABLE w76_x (a int)", "CREATE"),
        ("CREATE RULE w76_bad2 AS ON INSERT TO w76_rt DO ALSO TRUNCATE w76_rt", "TRUNCATE"),
    ] {
        let e = s.simple_query(bad).expect_err("illegal rule action must fail with 42601");
        assert_eq!(e.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR, "sql={bad}, got={e:?}");
        assert!(e.message.contains(&format!("syntax error at or near \"{near}\"")), "sql={bad}, got={}", e.message);
    }
    s.simple_query(
        "CREATE RULE w76_ok_ins AS ON INSERT TO w76_rt DO ALSO INSERT INTO w76_log VALUES (NEW.a); \
         CREATE RULE w76_ok_ntf AS ON INSERT TO w76_rt DO ALSO NOTIFY w76_ch;",
    )?;
    s.simple_query("INSERT INTO w76_rt VALUES (7)")?;
    assert_eq!(scalar_text(&mut s, "SELECT a::text FROM w76_log")?, "7");

    // SQL-43: row-comparison sub-select views deparse cleanly via pg_get_viewdef.
    s.simple_query(
        "CREATE TABLE w76_pair (a int, b int); \
         CREATE VIEW w76_rv_eq AS SELECT a, b FROM w76_pair WHERE (a, b) = (SELECT 1, 2); \
         CREATE VIEW w76_rv_ne AS SELECT a, b FROM w76_pair WHERE (a, b) <> (SELECT 1, 2); \
         CREATE VIEW w76_rv_lt AS SELECT a, b FROM w76_pair WHERE (a, b) < (SELECT 1, 2); \
         CREATE VIEW w76_rv_1 AS SELECT a FROM w76_pair WHERE ROW(a) = (SELECT 1);",
    )?;
    for view in ["w76_rv_eq", "w76_rv_ne", "w76_rv_lt", "w76_rv_1"] {
        let def = scalar_text(&mut s, &format!("SELECT pg_get_viewdef('{view}'::regclass)"))?;
        assert!(def.contains("SELECT 1"), "view={view}, def={def}");
    }
    Ok(())
}

#[path = "session_utility_wave77_tests.rs"]
mod wave77_tests;
