//! End-to-end tests for Wave 66 closures (`CAT-35`, `C-P2-3`, `CAT-49`, `EXE-06`, `SQL-01`).

use super::{scalar_text, Database, Result, SessionOptions};

#[path = "session_utility_wave67_tests.rs"]
mod session_utility_wave67_tests;

#[test]
fn wave66_cat35_cat49_exe06_and_sql01_closures() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // CAT-35: UPDATE pg_collation SET collversion on built-in collations + REFRESH VERSION.
    s.simple_query("BEGIN;")?;
    s.simple_query("UPDATE pg_collation SET collversion = '99.9' WHERE oid = 100;")?;
    assert_eq!(scalar_text(&mut s, "SELECT collversion FROM pg_collation WHERE oid = 100")?, "99.9");
    s.simple_query("UPDATE pg_collation SET collversion = '99.9' WHERE oid = 950;")?;
    assert_eq!(scalar_text(&mut s, "SELECT collversion FROM pg_collation WHERE oid = 950")?, "99.9");
    let err = s.simple_query("ALTER COLLATION \"C\" REFRESH VERSION;").expect_err("C refresh XX000");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("XX000", "invalid collation version change"));
    s.simple_query("ROLLBACK;")?;

    s.simple_query("BEGIN;")?;
    let actual = scalar_text(&mut s, "SELECT collversion FROM pg_collation WHERE collname = 'en-x-icu'")?;
    s.simple_query("UPDATE pg_collation SET collversion = '99.9' WHERE collname = 'en-x-icu';")?;
    assert_eq!(scalar_text(&mut s, "SELECT collversion FROM pg_collation WHERE collname = 'en-x-icu'")?, "99.9");
    s.simple_query("ALTER COLLATION \"en-x-icu\" REFRESH VERSION;")?;
    assert_eq!(scalar_text(&mut s, "SELECT collversion FROM pg_collation WHERE collname = 'en-x-icu'")?, actual);
    s.simple_query("ROLLBACK;")?;

    // C-P2-3: extension containing target schema raises 55000 before relocatable check
    // (unit tests in ext_misc_tests.rs also verify target == source).
    s.simple_query("CREATE ROLE w66_ext_u; CREATE SCHEMA w66_own_s AUTHORIZATION w66_ext_u;")?;
    s.simple_query("ALTER EXTENSION plpgsql ADD SCHEMA w66_own_s;")?;
    let err = s.simple_query("ALTER EXTENSION plpgsql SET SCHEMA w66_own_s;").expect_err("55000 contains schema");
    assert_eq!(err.sqlstate.code(), "55000");
    s.simple_query("ALTER EXTENSION plpgsql DROP SCHEMA w66_own_s; DROP SCHEMA w66_own_s; DROP ROLE w66_ext_u;")?;

    // CAT-49: system catalog index and total sizes return positive estimates.
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT (pg_relation_size('pg_class_oid_index'::regclass) > 0)::text || '|' || \
             (pg_indexes_size('pg_class'::regclass) > 0)::text || '|' || \
             (pg_total_relation_size('pg_class'::regclass) > pg_table_size('pg_class'::regclass))::text || '|' || \
             (pg_relation_size('pg_class_oid_index'::regclass, 'fsm') >= 0)::text || '|' || \
             (pg_relation_size('pg_class_oid_index'::regclass, 'vm') = 0)::text",
        )?,
        "true|true|true|true|true"
    );

    // EXE-06: fmgr_sql_validator, plpgsql_validator, fmgr_internal_validator.
    s.simple_query("CREATE FUNCTION w66_sql_ok(int) RETURNS int LANGUAGE sql AS 'SELECT $1 + 1';")?;
    s.simple_query("CREATE TABLE w66_pub(v int); INSERT INTO w66_pub VALUES (7);")?;
    s.simple_query("CREATE FUNCTION w66_pl_ok(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN $1 + 1; END; $$;")?;
    s.simple_query("CREATE FUNCTION w66_pl_trig() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;")?;
    s.simple_query("SET check_function_bodies = off;")?;
    s.simple_query("CREATE FUNCTION w66_sql_procfg() RETURNS int LANGUAGE sql SET search_path = '' AS 'SELECT v FROM w66_pub LIMIT 1';")?;
    s.simple_query("CREATE FUNCTION w66_sql_bad(int) RETURNS int LANGUAGE sql AS 'SELECT no_such_col';")?;
    s.simple_query("CREATE FUNCTION w66_sql_syn(int) RETURNS int LANGUAGE sql AS 'SELECT 1 + ;';")?;
    s.simple_query("CREATE FUNCTION w66_pl_syn(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN BOGUS SYNTAX; END; $$;")?;
    s.simple_query("CREATE FUNCTION w66_pl_trig_bad() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN BOGUS; END; $$;")?;
    s.simple_query("CREATE FUNCTION w66_pl_trig_args(int) RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;")?;
    let err = s.simple_query("CREATE FUNCTION w66_int_bad() RETURNS int LANGUAGE internal AS 'no_such_w66_internal';").expect_err("internal bad off 42883");
    assert_eq!(err.sqlstate.code(), "42883");
    s.simple_query("SELECT fmgr_sql_validator('w66_sql_bad'::regproc);")?;
    s.simple_query("SELECT plpgsql_validator('w66_pl_syn'::regproc);")?;
    s.simple_query("SELECT fmgr_internal_validator('int4in'::regproc);")?;
    s.simple_query("SET check_function_bodies = on;")?;
    s.simple_query("SELECT fmgr_sql_validator('w66_sql_ok'::regproc);")?;
    // P1-1: validator runs under caller GUCs, not proconfig (bad search_path in proconfig must not fail).
    s.simple_query("SELECT fmgr_sql_validator('w66_sql_procfg'::regproc);")?;
    s.simple_query("SELECT plpgsql_validator('w66_pl_ok'::regproc);")?;
    s.simple_query("SELECT plpgsql_validator('w66_pl_trig'::regproc);")?;
    let err = s.simple_query("SELECT fmgr_sql_validator('w66_sql_bad'::regproc);").expect_err("sql bad 42703");
    assert_eq!(err.sqlstate.code(), "42703");
    assert!(err.context.as_deref().unwrap_or("").contains("SQL function \"w66_sql_bad\""), "missing context: {:?}", err.context);
    let err = s.simple_query("SELECT fmgr_sql_validator('w66_sql_syn'::regproc);").expect_err("sql syn 42601");
    assert_eq!(err.sqlstate.code(), "42601");
    assert!(err.context.as_deref().unwrap_or("").contains("SQL function \"w66_sql_syn\""), "missing context: {:?}", err.context);
    let err = s.simple_query("SELECT plpgsql_validator('w66_pl_syn'::regproc);").expect_err("pl syn 42601");
    assert_eq!(err.sqlstate.code(), "42601");
    let err = s.simple_query("SELECT plpgsql_validator('w66_pl_trig_bad'::regproc);").expect_err("pl trig bad 42601");
    assert_eq!(err.sqlstate.code(), "42601");
    let err = s.simple_query("SELECT plpgsql_validator('w66_pl_trig_args'::regproc);").expect_err("pl trig args 42P13");
    assert_eq!(err.sqlstate.code(), "42P13");
    let err = s.simple_query("SELECT fmgr_sql_validator('w66_pl_ok'::regproc);").expect_err("wrong validator 42501");
    assert_eq!(err.sqlstate.code(), "42501");
    let err = s.simple_query("SELECT fmgr_sql_validator(0::oid);").expect_err("missing oid 42883");
    assert_eq!(err.sqlstate.code(), "42883");

    // SQL-01: SELECT * over join with SEARCH and CYCLE.
    s.simple_query("CREATE TABLE w66_g0(); CREATE TABLE w66_g2(x int, k int); INSERT INTO w66_g2 VALUES (1, 10), (2, 20);")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t CROSS JOIN w66_g0) \
             SEARCH DEPTH FIRST BY x SET seq SELECT x::text || ':' || y::text || ':' || seq::text FROM t",
        )?,
        "1:2:{(1)}"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(x, k) AS (SELECT 1, 10 UNION ALL SELECT * FROM t JOIN w66_g2 USING (x, k) WHERE t.x < 1) \
             SEARCH DEPTH FIRST BY x SET seq SELECT x::text || ':' || k::text || ':' || seq::text FROM t",
        )?,
        "1:10:{(1)}"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(x, k) AS (SELECT 1, 10 UNION ALL SELECT * FROM t NATURAL JOIN w66_g2 WHERE t.x < 1) \
             SEARCH DEPTH FIRST BY x SET seq SELECT x::text || ':' || k::text || ':' || seq::text FROM t",
        )?,
        "1:10:{(1)}"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM (t CROSS JOIN w66_g0) AS j) \
             SEARCH DEPTH FIRST BY x SET seq SELECT x::text || ':' || y::text || ':' || seq::text FROM t",
        )?,
        "1:2:{(1)}"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(x, k) AS (SELECT 1, 10 UNION ALL SELECT * FROM t NATURAL JOIN w66_g2 WHERE t.x < 2) \
             CYCLE x SET is_cycle USING path SELECT string_agg(x::text || ':' || is_cycle::text || ':' || path::text, ',' ORDER BY is_cycle) FROM t",
        )?,
        "1:false:{(1)},1:true:{(1),(1)}"
    );
    let err = s
        .simple_query(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t JOIN w66_g2 ON t.x = w66_g2.x) \
             SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t",
        )
        .expect_err("col count mismatch 42601");
    assert_eq!(err.sqlstate.code(), "42601");
    Ok(())
}
