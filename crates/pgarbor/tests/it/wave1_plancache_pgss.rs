//! Wave 1 integration tests for:
//! - Part 1A: Protocol `Execute` on portals created by SQL `DECLARE`
//! - Part 1B: `plancache.rs` dependency-based plan invalidation & PL/pgSQL folded constant stamps
//! - Part 2: `pg_stat_statements` in-process stats collector
use pgarbor::pg_stat_statements::{PgssStore, DEFAULT_MAX_ENTRIES};
use pgarbor::types::{PortalStatus, SessionOptions};
use pgarbor::Database;

fn connect() -> (Database, pgarbor::Session) {
    let db = Database::in_memory().expect("in-memory db");
    let s = db.session("main", SessionOptions::default()).expect("session");
    (db, s)
}

#[test]
fn protocol_execute_runs_sql_declare_portal_with_limits_and_binary() {
    let (_db, mut s) = connect();
    s.simple_query("BEGIN; DECLARE c CURSOR FOR SELECT g FROM generate_series(1, 3) g").expect("declare");

    let desc = s.describe_portal("c").expect("describe").expect("columns");
    assert_eq!(desc.len(), 1);

    let r1 = s.execute("c", 1).expect("exec 1");
    assert_eq!(r1.rows, vec![vec![Some(b"1".to_vec())]]);
    assert_eq!(r1.status, PortalStatus::Suspended);

    let r2 = s.execute("c", 1).expect("exec 2");
    assert_eq!(r2.rows, vec![vec![Some(b"2".to_vec())]]);
    assert_eq!(r2.status, PortalStatus::Suspended);

    let r3 = s.execute("c", 1).expect("exec 3");
    assert_eq!(r3.rows, vec![vec![Some(b"3".to_vec())]]);
    assert_eq!(r3.status, PortalStatus::Suspended);

    let r4 = s.execute("c", 1).expect("exec 4");
    assert!(r4.rows.is_empty());
    assert_eq!(r4.status, PortalStatus::Complete { tag: "SELECT 0".to_string() });

    s.close_portal("c").expect("close");
    s.simple_query("DECLARE cb BINARY CURSOR FOR SELECT 42::int4").expect("declare binary");
    let rb = s.execute("cb", 0).expect("exec binary");
    assert_eq!(rb.rows, vec![vec![Some(vec![0, 0, 0, 42])]]);
    assert_eq!(rb.status, PortalStatus::Complete { tag: "SELECT 1".to_string() });

    // Shares cursor position with SQL FETCH.
    s.simple_query("DECLARE cm CURSOR FOR SELECT g FROM generate_series(10, 12) g").expect("declare cm");
    s.simple_query("FETCH 1 FROM cm").expect("fetch 1");
    let rest = s.execute("cm", 0).expect("exec rest");
    assert_eq!(rest.rows, vec![vec![Some(b"11".to_vec())], vec![Some(b"12".to_vec())]]);
    assert_eq!(rest.status, PortalStatus::Complete { tag: "SELECT 2".to_string() });

    // Refused in a failed transaction block (25P02).
    s.simple_query("DECLARE cf CURSOR FOR SELECT 1").expect("declare cf");
    assert!(s.simple_query("SELECT 1/0").is_err());
    let err = s.execute("cf", 0).expect_err("failed block");
    assert_eq!(err.sqlstate.code(), "25P02");
    s.sync().expect("sync");
    s.simple_query("ROLLBACK").expect("rollback");
}

#[test]
fn protocol_execute_runs_with_hold_cursor_after_commit() {
    let (_db, mut s) = connect();
    s.simple_query("DECLARE ch CURSOR WITH HOLD FOR SELECT g FROM generate_series(1, 2) g").expect("declare hold");
    let out = s.execute("ch", 0).expect("exec hold");
    assert_eq!(out.rows, vec![vec![Some(b"1".to_vec())], vec![Some(b"2".to_vec())]]);
    assert_eq!(out.status, PortalStatus::Complete { tag: "SELECT 2".to_string() });
    s.sync().expect("sync");
    s.simple_query("CLOSE ch").expect("close hold");
}

#[test]
fn plpgsql_cached_plan_keeps_folded_composite_const_across_alter() {
    let (_db, mut s) = connect();
    s.simple_query("CREATE TYPE rta_type AS (a int, b bytea)").expect("type");
    s.simple_query(
        "CREATE FUNCTION rta_func() RETURNS SETOF rta_type LANGUAGE plpgsql AS $$
         DECLARE v rta_type;
         BEGIN
           v := ROW(1, '\\x4649584d45'::bytea)::rta_type;
           RETURN NEXT v;
         END;
         $$",
    )
    .expect("func");
    let ok = s.simple_query("SELECT b FROM rta_func()").expect("first call");
    assert_eq!(ok[0].result.rows().len(), 1);
    s.simple_query("ALTER TYPE rta_type ALTER ATTRIBUTE b TYPE text").expect("alter");
    let err = s.simple_query("SELECT b FROM rta_func()").expect_err("stale const");
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(err.message, "row type of datum tuple was altered after the datum's creation");
}

#[test]
fn plpgsql_do_loop_keeps_const_and_row_var_detects_outdated_descriptor() {
    let (_db, mut s) = connect();
    s.simple_query("CREATE TABLE rta_tab (a int, b bytea)").expect("table");
    let err = s
        .simple_query(
            "DO $$
             DECLARE t text;
             BEGIN
               FOR i IN 1..2 LOOP
                 SELECT '(1,\\\\x4649584d45)'::rta_tab INTO t;
                 IF i = 1 THEN
                   ALTER TABLE rta_tab ALTER COLUMN b TYPE text;
                 END IF;
               END LOOP;
             END;
             $$",
        )
        .expect_err("stale const in loop");
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(err.message, "row type of datum tuple was altered after the datum's creation");

    s.simple_query("DROP TABLE rta_tab; CREATE TABLE rta_tab (a int, b bytea); INSERT INTO rta_tab VALUES (1, '\\x4649584d45')")
        .expect("recreate");
    let err = s
        .simple_query(
            "DO $$
             DECLARE r rta_tab;
             BEGIN
               r := rta_tab FROM rta_tab;
               ROLLBACK AND CHAIN;
               ALTER TABLE rta_tab ALTER COLUMN b TYPE text;
               r := rta_tab FROM rta_tab;
             END;
             $$",
        )
        .expect_err("outdated descriptor");
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(err.message, "using outdated tuple descriptor when deforming row type");
}

#[test]
fn plpgsql_debug_discard_caches_forces_replan() {
    let (_db, mut s) = connect();
    // Non-debug PostgreSQL 18.7 builds clamp debug_discard_caches to 0 .. 0.
    // The replan path for debug_discard_caches > 0 is covered by unit tests in
    // pgarbor::plancache::tests::unrelated_ddl_and_const_rowtype_alter_keep_cached_plan.
    let err = s.simple_query("SET debug_discard_caches = 1").expect_err("range 0..0 in non-debug PG 18.7");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "1 is outside the valid range for parameter \"debug_discard_caches\" (0 .. 0)");
    s.simple_query("SET debug_discard_caches = 0").expect("set 0");
    s.simple_query("CREATE TYPE rta_d AS (a int, b bytea)").expect("type");
    s.simple_query(
        "CREATE FUNCTION rta_df() RETURNS text LANGUAGE plpgsql AS $$
         DECLARE v rta_d;
         BEGIN
           v := ROW(1, '\\x4649584d45'::bytea)::rta_d;
           RETURN v::text;
         END;
         $$",
    )
    .expect("func");
    s.simple_query("SELECT rta_df()").expect("first");
    s.simple_query("ALTER TYPE rta_d ALTER ATTRIBUTE b TYPE text").expect("alter");
    let err = s.simple_query("SELECT rta_df()").expect_err("stale const with debug_discard_caches = 0");
    assert_eq!(err.sqlstate.code(), "22P07");
    assert_eq!(err.message, "row type of datum tuple was altered after the datum's creation");
}

#[test]
fn pg_stat_statements_store_tracks_plan_and_exec_and_resets() {
    let store = PgssStore::new(DEFAULT_MAX_ENTRIES);
    store.record_plan(10, 5, 1234, true, "SELECT * FROM t WHERE a = 1", 0.5);
    store.record_exec(10, 5, 1234, true, "SELECT * FROM t WHERE a = 1", 1.5, 4);
    store.record_exec(10, 5, 1234, true, "SELECT * FROM t WHERE a = 2", 3.5, 6);
    store.record_exec(10, 5, 1234, false, "SELECT * FROM t WHERE a = 3", 0.25, 1);

    let rows = store.entries(true, 10, true);
    assert_eq!(rows.len(), 2);
    let top = rows.iter().find(|r| r.toplevel).expect("top");
    assert_eq!(top.plans, 1);
    assert!((top.total_plan_time - 0.5).abs() < 1e-9);
    assert_eq!(top.calls, 2);
    assert_eq!(top.rows, 10);
    assert!((top.min_exec_time - 1.5).abs() < 1e-9);
    assert!((top.max_exec_time - 3.5).abs() < 1e-9);
    assert!((top.mean_exec_time - 2.5).abs() < 1e-9);
    assert_eq!(top.query.as_deref(), Some("SELECT * FROM t WHERE a = $1"));

    store.reset(10, 5, 1234, true);
    let after_minmax = store.entries(true, 10, true);
    let top2 = after_minmax.iter().find(|r| r.toplevel).expect("top2");
    assert_eq!(top2.calls, 2);
    assert_eq!(top2.min_exec_time, 0.0);
    assert_eq!(top2.max_exec_time, 0.0);

    store.reset(0, 0, 0, false);
    assert!(store.entries(true, 10, true).is_empty());
}
