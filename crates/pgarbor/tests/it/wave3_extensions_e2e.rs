//! End-to-end integration tests for Wave 3 unit `3F-fdw-extensions-hooks`:
//! - `postgres_fdw`: `Handler::Postgres` registration, EXPLAIN `Remote SQL`, helper function dispatch
//! - `tsm_system_rows` / `tsm_system_time`: binding, `REPEATABLE` rejection, execution & validation
//! - `pg_stat_statements`: `SELECT * FROM pg_stat_statements`, `pg_stat_statements_info`,
//!   and `pg_stat_statements_reset` returning live recorded statistics

use pgarbor::types::SessionOptions;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn session(db: &Database, user: &str) -> Session {
    db.session("main", SessionOptions { user: user.into(), ..Default::default() }).expect("session")
}

#[test]
fn postgres_fdw_handler_explain_and_helpers() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");

    s.simple_query("CREATE EXTENSION postgres_fdw").expect("create ext");
    s.simple_query("CREATE SERVER remote_srv FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host '127.0.0.1', port '5432', dbname 'postgres')")
        .expect("create server");
    s.simple_query("CREATE FOREIGN TABLE ft (id int, name text) SERVER remote_srv OPTIONS (schema_name 'public', table_name 'src_t')")
        .expect("create ft");

    let out = s.simple_query("EXPLAIN SELECT id, name FROM ft").expect("explain");
    let plan_text: String = out[0]
        .result
        .rows()
        .iter()
        .filter_map(|r| r.first().and_then(Datum::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan_text.contains("Foreign Scan"), "expected Foreign Scan in EXPLAIN:\n{plan_text}");
    assert!(
        plan_text.contains("Remote SQL: SELECT id, name FROM public.src_t"),
        "expected Remote SQL in EXPLAIN:\n{plan_text}"
    );

    let conns = s.simple_query("SELECT * FROM postgres_fdw_get_connections()").expect("get_connections");
    assert!(conns[0].result.rows().is_empty());

    let disc = s.simple_query("SELECT postgres_fdw_disconnect('remote_srv')").expect("disconnect");
    assert_eq!(disc[0].result.rows(), &[vec![Datum::Bool(false)]]);

    let err = s.simple_query("SELECT postgres_fdw_disconnect('no_such_srv')").expect_err("missing server");
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "server \"no_such_srv\" does not exist");

    let disc_all = s.simple_query("SELECT postgres_fdw_disconnect_all()").expect("disconnect_all");
    assert_eq!(disc_all[0].result.rows(), &[vec![Datum::Bool(false)]]);
}

#[test]
fn tsm_system_rows_and_system_time_execute_end_to_end() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");

    s.simple_query("CREATE EXTENSION tsm_system_rows").expect("ext rows");
    s.simple_query("CREATE EXTENSION tsm_system_time").expect("ext time");
    s.simple_query("CREATE TABLE ts_t AS SELECT generate_series(1, 20) AS id").expect("create table");

    // REPEATABLE is rejected with 0A000 matching PG 18.7.
    let err = s
        .simple_query("SELECT * FROM ts_t TABLESAMPLE system_rows(5) REPEATABLE (0)")
        .expect_err("repeatable rows");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.message, "tablesample method system_rows does not support REPEATABLE");

    let err = s
        .simple_query("SELECT * FROM ts_t TABLESAMPLE system_time(5) REPEATABLE (0)")
        .expect_err("repeatable time");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.message, "tablesample method system_time does not support REPEATABLE");

    // Negative / null arguments match PG 18.7.
    let err = s.simple_query("SELECT * FROM ts_t TABLESAMPLE system_rows(-1)").expect_err("neg rows");
    assert_eq!(err.sqlstate.code(), "2202H");
    assert_eq!(err.message, "sample size must not be negative");

    let err = s.simple_query("SELECT * FROM ts_t TABLESAMPLE system_time(-1)").expect_err("neg time");
    assert_eq!(err.sqlstate.code(), "2202H");
    assert_eq!(err.message, "sample collection time must not be negative");

    // Valid execution.
    let zero = s.simple_query("SELECT id FROM ts_t TABLESAMPLE system_rows(0)").expect("zero rows");
    assert_eq!(zero[0].result.rows().len(), 0);

    let five = s.simple_query("SELECT id FROM ts_t TABLESAMPLE system_rows(5)").expect("five rows");
    assert_eq!(five[0].result.rows().len(), 5);

    let all = s.simple_query("SELECT id FROM ts_t TABLESAMPLE system_rows(100)").expect("all rows");
    assert_eq!(all[0].result.rows().len(), 20);

    let zt = s.simple_query("SELECT id FROM ts_t TABLESAMPLE system_time(0)").expect("zero time");
    assert_eq!(zt[0].result.rows().len(), 0);

    let timed = s.simple_query("SELECT id FROM ts_t TABLESAMPLE system_time(500)").expect("timed rows");
    assert!(timed[0].result.rows().len() <= 20);
}

#[test]
fn pg_stat_statements_view_info_and_reset_work_live() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");

    s.simple_query("CREATE EXTENSION pg_stat_statements").expect("create ext");
    s.simple_query("SELECT pg_stat_statements_reset(0, 0, 0, false)").expect("reset");
    s.simple_query("SELECT 123 AS probe_val").expect("probe");

    let rows = s.simple_query("SELECT query, calls FROM pg_stat_statements").expect("select view");
    assert!(!rows[0].result.rows().is_empty(), "expected live rows from pg_stat_statements");

    let info = s.simple_query("SELECT dealloc, stats_reset IS NOT NULL FROM pg_stat_statements_info").expect("info");
    assert_eq!(info[0].result.rows().len(), 1);
    assert_eq!(info[0].result.rows()[0][1], Datum::Bool(true));

    let reset = s.simple_query("SELECT pg_stat_statements_reset(0, 0, 0, false) IS NOT NULL").expect("reset again");
    assert_eq!(reset[0].result.rows(), &[vec![Datum::Bool(true)]]);
}
