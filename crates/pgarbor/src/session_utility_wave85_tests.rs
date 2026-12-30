//! Smoke tests for Wave 85: `StatsKeyAst::Expr` & `RoutineBody::Return` boxing, `array_nulls`,
//! `quote_all_identifiers` (including `quote_ident`, `format('%I', ...)`, and `pg_get_viewdef`
//! over a real relation), `log_min_messages`, and `Database::server_version_num()`.
use std::sync::{Arc, Mutex};

use crate::OpenOptions;
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave85_gucs_boxing_and_deparse_smoke() -> Result<()> {
    let db = Database::in_memory()?;
    assert_eq!(db.server_version_num(), 180_007);
    let mut s = db.session("main", SessionOptions::default())?;

    // StatsKeyAst::Expr(Box<Expr>) (CREATE STATISTICS expression).
    s.simple_query(
        "CREATE TABLE w85_t(id int, tag text); \
         INSERT INTO w85_t VALUES (1, 'a'), (2, 'b'); \
         CREATE STATISTICS w85_st ON (id + 1), tag FROM w85_t;",
    )?;

    // RoutineBody::Return(Box<RoutineStmt>) (SQL-standard RETURN body).
    s.simple_query("CREATE FUNCTION w85_inc(x int) RETURNS int LANGUAGE SQL RETURN x + 1;")?;
    assert_eq!(scalar_text(&mut s, "SELECT w85_inc(41)::text")?, "42");

    // array_nulls = on (default) vs off (literal NULL, Null, quoted "NULL", multi-dim).
    assert_eq!(
        scalar_text(&mut s, "SELECT coalesce(('{NULL,a}'::text[])[1], '<sql-null>')")?,
        "<sql-null>"
    );
    s.simple_query("SET array_nulls = off;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT ('{NULL,Null,\"NULL\",a}'::text[])::text")?,
        "{\"NULL\",\"Null\",\"NULL\",a}"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT ('{{NULL,a},{b,null}}'::text[])::text")?,
        "{{\"NULL\",a},{b,\"null\"}}"
    );
    s.simple_query("RESET array_nulls;")?;

    // quote_all_identifiers = off (default) vs on across quote_ident, format('%I'), and pg_get_viewdef.
    s.simple_query("CREATE VIEW w85_v AS SELECT id, tag FROM w85_t;")?;
    assert_eq!(scalar_text(&mut s, "SELECT quote_ident('abc')")?, "abc");
    assert_eq!(scalar_text(&mut s, "SELECT format('%I', 'abc')")?, "abc");
    s.simple_query("SET quote_all_identifiers = on;")?;
    assert_eq!(scalar_text(&mut s, "SELECT quote_ident('abc')")?, "\"abc\"");
    assert_eq!(scalar_text(&mut s, "SELECT format('%I', 'abc')")?, "\"abc\"");
    let vdef = scalar_text(&mut s, "SELECT pg_get_viewdef('w85_v'::regclass)")?;
    assert!(vdef.contains("\"w85_t\""), "expected quoted relation in viewdef: {vdef}");
    assert!(vdef.contains("\"id\""), "expected quoted column in viewdef: {vdef}");
    s.simple_query("RESET quote_all_identifiers;")?;

    // log_min_messages = fatal suppresses LOG:/ERROR: from Database::server_log and lock_wait_logger.
    let opts = OpenOptions {
        settings: vec![("log_min_messages".to_string(), "fatal".to_string())],
        ..OpenOptions::default()
    };
    let tmp = tempfile::tempdir().map_err(|e| pgarbor_common::PgError::internal(e.to_string()))?;
    let db_quiet = Database::create(tmp.path().join("w85.pga"), opts)?;
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db_quiet.on_server_log(move |msg| {
        if let Ok(mut buf) = sink.lock() {
            buf.push(msg.to_owned());
        }
    });
    db_quiet.server_log("LOG:  suppressed");
    db_quiet.server_log("ERROR:  suppressed");
    db_quiet.lock_wait_logger()("LOG:  process 1 still waiting for ShareLock on relation");
    db_quiet.server_log("FATAL:  kept");
    let captured = logs.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(captured, vec!["FATAL:  kept".to_string()]);
    Ok(())
}

#[path = "session_utility_wave86_tests.rs"]
mod session_utility_wave86_tests;
