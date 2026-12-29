use super::*;
use crate::database::Database;
use crate::types::{PortalStatus, SessionOptions};

#[test]
fn suspended_portal_keeps_its_snapshot() {
    let db = Database::in_memory().unwrap();
    let mut s = db.connect(None, SessionOptions::default()).unwrap();
    let mut other = db.connect(None, SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE t (id int PRIMARY KEY, v int)").unwrap();
    s.simple_query("INSERT INTO t SELECT g, g FROM generate_series(1, 1000) g").unwrap();
    s.simple_query("BEGIN").unwrap();
    s.parse("q", "SELECT id, v FROM t", &[]).unwrap();
    s.bind("p", "q", &[], &[], &[]).unwrap();
    let first = s.execute("p", 10).unwrap();
    other.simple_query("UPDATE t SET v = v + 1000 WHERE id > 500").unwrap();
    s.simple_query("UPDATE t SET v = v + 1000 WHERE id <= 500").unwrap();
    s.simple_query("DELETE FROM t WHERE id = 400").unwrap();
    s.simple_query("INSERT INTO t VALUES (2000, 2000)").unwrap();
    let rest = s.execute("p", 0).unwrap();
    assert_eq!(first.rows.len() + rest.rows.len(), 1000);
    assert_eq!(rest.status, PortalStatus::Complete { tag: "SELECT 990".into() });
}

#[test]
fn portals_follow_failed_block_and_savepoint_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = db.connect(None, SessionOptions::default()).unwrap();
    s.simple_query("BEGIN").unwrap();
    s.parse("q", "SELECT generate_series(1, 3)", &[]).unwrap();
    s.bind("before", "q", &[], &[], &[]).unwrap();
    s.execute("before", 1).unwrap();
    s.simple_query("SAVEPOINT s").unwrap();
    s.bind("after", "q", &[], &[], &[]).unwrap();
    let _ = s.simple_query("SELECT 1/0");
    assert_eq!(s.execute("before", 1).unwrap_err().sqlstate.code(), "25P02");
    s.sync().unwrap();
    s.simple_query("ROLLBACK TO s").unwrap();
    assert_eq!(s.execute("after", 1).unwrap_err().sqlstate.code(), "34000");
}

/// A cursor command's portal has no bound statement, and its saved completion is a result too.
#[test]
fn executed_cursor_command_portal_is_refused_in_a_failed_block() {
    let db = Database::in_memory().unwrap();
    let mut s = db.connect(None, SessionOptions::default()).unwrap();
    s.simple_query("BEGIN").unwrap();
    s.simple_query("DECLARE c CURSOR FOR SELECT generate_series(1, 3)").unwrap();
    s.parse("f", "FETCH 1 FROM c", &[]).unwrap();
    s.bind("done", "f", &[], &[], &[]).unwrap();
    s.execute("done", 0).unwrap();
    s.bind("ready", "f", &[], &[], &[]).unwrap();
    s.parse("e", "", &[]).unwrap();
    s.bind("empty", "e", &[], &[], &[]).unwrap();
    s.simple_query("SAVEPOINT s").unwrap();
    let _ = s.simple_query("SELECT 1/0");
    for portal in ["done", "ready"] {
        assert_eq!(s.execute(portal, 0).unwrap_err().sqlstate.code(), "25P02", "{portal}");
        s.sync().unwrap();
    }
    assert_eq!(s.execute("empty", 0).unwrap().status, PortalStatus::Empty);
}

#[test]
fn param_count_message_matches_pg() {
    let e = check_param_count(1, 2, "s").unwrap_err();
    assert_eq!(e.sqlstate.code(), "08P01");
    assert_eq!(e.message, "bind message supplies 1 parameters, but prepared statement \"s\" requires 2");
    assert!(check_param_count(2, 2, "s").is_ok());
}

#[test]
fn format_count_rules() {
    assert!(check_param_formats(0, 3).is_ok());
    assert!(check_param_formats(1, 3).is_ok());
    assert!(check_param_formats(3, 3).is_ok());
    let e = check_param_formats(2, 3).unwrap_err();
    assert_eq!(e.sqlstate.code(), "08P01");
    assert_eq!(e.message, "bind message has 2 parameter formats but 3 parameters");
    assert!(check_result_formats(0, 4).is_ok());
    assert!(check_result_formats(1, 4).is_ok());
    let r = check_result_formats(2, 4).unwrap_err();
    assert_eq!(r.message, "bind message has 2 result formats but query has 4 columns");
}

#[test]
fn bind_error_clips_a_parameter_to_a_limit_shown_with_a_unit() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    let value = "x".repeat(2 * 1024 * 1024);
    s.parse("s", "SELECT $1::int", &[])?;
    for (setting, shown) in [("1024", 1024), ("1048576", 1_048_576), ("-1", value.len())] {
        s.simple_query(&format!("SET log_parameter_max_length_on_error = {setting}"))?;
        let err = s.bind("", "s", &[], &[Some(value.clone().into_bytes())], &[]).unwrap_err();
        let ellipsis = if shown < value.len() { "..." } else { "" };
        let line = format!("unnamed portal parameter $1 = '{}{ellipsis}'", &value[..shown]);
        assert!(err.context.as_deref().is_some_and(|c| c.contains(&line)), "{setting}");
        s.sync()?;
    }
    Ok(())
}

#[test]
fn param_format_selection() {
    let text = FormatCode::Text;
    let bin = FormatCode::Binary;
    assert_eq!(param_format(&[], 2), text);
    assert_eq!(param_format(&[bin], 2), bin);
    assert_eq!(param_format(&[bin, text, bin], 1), text);
    assert_eq!(param_format(&[bin, text, bin], 2), bin);
}

#[test]
fn cursor_name_collision_precedes_parameter_decoding() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("BEGIN; DECLARE c CURSOR FOR SELECT 1")?;
    s.parse("s", "SELECT $1::int", &[])?;
    let err = s.bind("c", "s", &[], &[Some(b"invalid integer".to_vec())], &[]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P03");
    assert_eq!(err.message, "cursor \"c\" already exists");
    Ok(())
}

#[test]
fn parse_bind_execute_sync_round_trip() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.parse("", "SELECT $1::int + 1", &[]).unwrap();
    s.bind("", "", &[], &[Some(b"41".to_vec())], &[]).unwrap();
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"42".to_vec())]]);
    assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
    assert!(!s.in_error_state());
}

#[test]
fn zero_move_on_a_row_reports_it_without_moving() {
    // PG PerformPortalFetch: `MOVE FORWARD 0` on a NO SCROLL cursor sitting on a row gives MOVE 1.
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    assert!(s.simple_query_raw("BEGIN").error.is_none());
    s.parse("s", "SELECT g FROM generate_series(1, 3) g", &[]).unwrap();
    s.bind("p", "s", &[], &[], &[]).unwrap();
    let first = s.execute("p", 1).unwrap();
    assert_eq!(first.rows, vec![vec![Some(b"1".to_vec())]]);
    let moved = s.simple_query_raw("MOVE FORWARD 0 FROM p");
    assert!(moved.error.is_none(), "{:?}", moved.error.as_ref().map(|e| e.message.clone()));
    assert_eq!(moved.statements[0].result.tag(), "MOVE 1");
    let rest = s.execute("p", 0).unwrap();
    assert_eq!(rest.rows, vec![vec![Some(b"2".to_vec())], vec![Some(b"3".to_vec())]]);
}

#[test]
fn parse_rejects_multiple_commands() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    let e = s.parse("", "select 1; select 2", &[]).unwrap_err();
    assert_eq!(e.sqlstate.code(), "42601");
    assert_eq!(e.message, "cannot insert multiple commands into a prepared statement");
}

#[test]
fn duplicate_named_statement_is_42p05() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.parse("s", "select 1", &[]).unwrap();
    let e = s.parse("s", "select 1", &[]).unwrap_err();
    assert_eq!(e.sqlstate.code(), "42P05");
    assert_eq!(e.message, "prepared statement \"s\" already exists");
}

#[test]
fn bind_wrong_count_is_08p01() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.parse("s", "select $1::int + $2::int", &[]).unwrap();
    let e = s.bind("", "s", &[], &[Some(b"1".to_vec())], &[]).unwrap_err();
    assert_eq!(e.sqlstate.code(), "08P01");
    assert_eq!(e.message, "bind message supplies 1 parameters, but prepared statement \"s\" requires 2");
}

#[test]
fn execute_with_row_limit_suspends_then_completes() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.parse("", "SELECT x FROM (VALUES (1),(2),(3),(4),(5)) t(x)", &[]).unwrap();
    s.bind("p", "", &[], &[], &[]).unwrap();
    let first = s.execute("p", 2).unwrap();
    assert_eq!(first.rows.len(), 2);
    assert_eq!(first.status, PortalStatus::Suspended);
    let rest = s.execute("p", 0).unwrap();
    assert_eq!(rest.rows.len(), 3);
    assert!(matches!(rest.status, PortalStatus::Complete { .. }));
    s.close_statement("missing").unwrap();
    s.close_portal("missing").unwrap();
    s.sync().unwrap();
}

#[test]
fn execute_error_aborts_until_sync() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    // A constant 1/0 already fails at bind, as in PostgreSQL; a column keeps it to execution.
    s.parse("", "SELECT 1/x FROM generate_series(0, 0) x", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    let e = s.execute("", 0).unwrap_err();
    assert_eq!(e.sqlstate.code(), "22012");
    assert!(s.in_error_state());
    assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
    assert!(!s.in_error_state());
}

/// Parse of a non-exit statement in a failed block is 25P02 before analysis; COMMIT, ROLLBACK and
/// ROLLBACK TO SAVEPOINT parse there and leave the block (PG `exec_parse_message`/`exec_bind_message`).
#[test]
fn parse_in_failed_block_accepts_only_exit_statements() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.parse("", "BEGIN", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    s.parse("", "SAVEPOINT a", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    assert_eq!(s.simple_query("SELECT 1/0").unwrap_err().sqlstate.code(), "22012");
    // Syntax errors still come first; analysis errors (unknown table) do not.
    assert_eq!(s.parse("", "SELECT 1 +", &[]).unwrap_err().sqlstate.code(), "42601");
    assert_eq!(s.parse("", "SELECT * FROM no_such_table", &[]).unwrap_err().sqlstate.code(), "25P02");
    assert_eq!(s.parse("p", "SELECT 1", &[]).unwrap_err().sqlstate.code(), "25P02");
    s.parse("rb", "ROLLBACK TO SAVEPOINT a", &[]).unwrap();
    s.bind("", "rb", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    s.sync().unwrap();
    s.parse("", "ROLLBACK", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
}

/// Parse of SET TRANSACTION after BEGIN takes no snapshot, so it can execute (PG: FirstSnapshotSet).
#[test]
fn parse_set_transaction_after_begin_executes() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.parse("", "BEGIN", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    s.parse("", "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    s.sync().unwrap();
    s.parse("", "ROLLBACK", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
}

#[test]
fn extended_caches_zero_param_generic_plan_on_first_execute_and_invalidates() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE ext_fast (id int PRIMARY KEY); INSERT INTO ext_fast VALUES (1), (2), (3);").unwrap();

    let sql = "SELECT max(id) FROM ext_fast";
    let (h0, m0) = s.plan_cache_stats();
    s.parse("", sql, &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"3".to_vec())]]);
    s.sync().unwrap();
    assert!(
        s.lookup_extended_plan(sql, &[]).is_some_and(|(_, e)| e.generic_plan.is_some()),
        "0-param generic plan should be cached on first execute"
    );

    s.parse("", sql, &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"3".to_vec())]]);
    s.sync().unwrap();
    let (h1, m1) = s.plan_cache_stats();
    assert_eq!(m1 - m0, 1);
    assert_eq!(h1 - h0, 1);

    // Dropping the table invalidates the cached statement cleanly.
    s.simple_query("DROP TABLE ext_fast;").unwrap();
    assert_eq!(s.parse("", sql, &[]).unwrap_err().sqlstate.code(), "42P01");
}

#[test]
fn named_prepared_bind_populates_env_guc_epoch_and_invalidates_on_ddl() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    let mut other = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE named_fast (id int PRIMARY KEY, val int); INSERT INTO named_fast VALUES (1, 10), (2, 20);").unwrap();

    s.parse("q_pt", "SELECT id, val FROM named_fast WHERE id = $1", &[]).unwrap();
    s.bind("", "q_pt", &[], &[Some(b"1".to_vec())], &[]).unwrap();
    assert!(s.env_guc_epoch().is_some(), "named Bind should populate env_guc_epoch for fast path");
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"1".to_vec()), Some(b"10".to_vec())]]);
    s.sync().unwrap();

    let guc_snap = s.plan_cache_guc_snapshot();
    assert!(
        s.prepared_is_current_with_guc("q_pt", &guc_snap),
        "second Bind should observe prepared statement as current without re-cloning"
    );

    s.bind("", "q_pt", &[], &[Some(b"2".to_vec())], &[]).unwrap();
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"2".to_vec()), Some(b"20".to_vec())]]);
    s.sync().unwrap();

    // DDL from another session must still invalidate the named prepared statement.
    other.simple_query("DROP TABLE named_fast;").unwrap();
    let err = s.bind("", "q_pt", &[], &[Some(b"1".to_vec())], &[]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P01");
    s.sync().unwrap();
}
