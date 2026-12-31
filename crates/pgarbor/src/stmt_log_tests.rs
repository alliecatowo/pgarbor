use super::*;
use std::sync::{Arc, Mutex};

use crate::{Database, GucScope, SessionOptions};

fn captured_db() -> (Database, Arc<Mutex<Vec<String>>>) {
    let db = Database::in_memory().expect("db");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        sink.lock().expect("lock").push(msg.to_owned());
    });
    (db, logs)
}

#[test]
fn default_settings_emit_no_logs() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int); INSERT INTO t VALUES (1); SELECT * FROM t;").expect("ok");
    s.parse("p1", "SELECT $1::int", &[]).expect("parse");
    s.bind("", "p1", &[], &[Some(b"42".to_vec())], &[]).expect("bind");
    let _ = s.execute("", 0).expect("exec");
    let _ = s.sync().expect("sync");
    assert!(logs.lock().expect("lock").is_empty());
}

#[test]
fn log_statement_filters_ddl_mod_all() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");

    s.simple_query("SET log_statement = 'ddl'").expect("set ddl");
    logs.lock().expect("lock").clear();
    s.simple_query("CREATE TABLE t1(id int)").expect("ddl");
    s.simple_query("INSERT INTO t1 VALUES (1)").expect("dml");
    s.simple_query("SELECT * FROM t1").expect("select");
    let ddl_logs = std::mem::take(&mut *logs.lock().expect("lock"));
    assert_eq!(ddl_logs, vec!["LOG:  statement: CREATE TABLE t1(id int)"]);

    s.simple_query("SET log_statement = 'mod'").expect("set mod");
    logs.lock().expect("lock").clear();
    s.simple_query("INSERT INTO t1 VALUES (2)").expect("insert");
    s.simple_query("SELECT * FROM t1").expect("select");
    let mod_logs = std::mem::take(&mut *logs.lock().expect("lock"));
    assert_eq!(mod_logs, vec!["LOG:  statement: INSERT INTO t1 VALUES (2)"]);

    s.simple_query("SET log_statement = 'all'").expect("set all");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 1").expect("select");
    let all_logs = std::mem::take(&mut *logs.lock().expect("lock"));
    assert_eq!(all_logs, vec!["LOG:  statement: SELECT 1"]);
}

#[test]
fn log_min_duration_statement_and_log_duration_format() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");

    s.simple_query("SET log_min_duration_statement = 0").expect("set");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 42").expect("select");
    let min_logs = std::mem::take(&mut *logs.lock().expect("lock"));
    assert_eq!(min_logs.len(), 1);
    assert!(min_logs[0].starts_with("LOG:  duration: "), "got: {}", min_logs[0]);
    assert!(min_logs[0].ends_with(" ms  statement: SELECT 42"), "got: {}", min_logs[0]);

    s.simple_query("SET log_min_duration_statement = -1; SET log_duration = on").expect("set");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 7").expect("select");
    let dur_logs = std::mem::take(&mut *logs.lock().expect("lock"));
    assert_eq!(dur_logs.len(), 1);
    assert!(dur_logs[0].starts_with("LOG:  duration: "), "got: {}", dur_logs[0]);
    assert!(!dur_logs[0].contains("statement:"), "got: {}", dur_logs[0]);
}

#[test]
fn log_statement_and_min_duration_do_not_duplicate_text() {
    let (db, logs) = captured_db();
    let cfg = StmtLogConfig {
        statement: LogStatement::All,
        min_duration_ms: 0,
        ..StmtLogConfig::default()
    };
    let logged = cfg.log_before_text(&db, "SELECT 99");
    assert!(logged);
    let rng = Cell::new(1);
    let event = StmtLogEvent {
        elapsed_ms: 1.25,
        sql: "SELECT 99",
        already_logged: logged,
        txn_sampled: false,
        params_detail: None,
    };
    cfg.log_after(&db, event, &rng);
    let out = logs.lock().expect("lock").clone();
    assert_eq!(out, vec!["LOG:  statement: SELECT 99", "LOG:  duration: 1.250 ms"]);
}

#[test]
fn guc_table_accepts_all_log_statement_and_duration_values() {
    let g = GucTable::new(true);
    assert_eq!(StmtLogConfig::from_guc(&g), StmtLogConfig::default());
    assert!(!StmtLogConfig::from_guc(&g).is_active());
    g.set("log_statement", &["mod".to_string()], GucScope::Session).expect("set");
    g.set("log_min_duration_statement", &["50ms".to_string()], GucScope::Session).expect("set");
    g.set("log_duration", &["on".to_string()], GucScope::Session).expect("set");
    g.set("log_min_duration_sample", &["25ms".to_string()], GucScope::Session).expect("set");
    g.set("log_statement_sample_rate", &["0.5".to_string()], GucScope::Session).expect("set");
    g.set("log_transaction_sample_rate", &["0.25".to_string()], GucScope::Session).expect("set");
    g.set("log_parameter_max_length", &["128B".to_string()], GucScope::Session).expect("set");
    g.set("log_error_verbosity", &["verbose".to_string()], GucScope::Session).expect("set");
    g.set("track_cost_delay_timing", &["on".to_string()], GucScope::Session).expect("set");
    g.set("track_wal_io_timing", &["on".to_string()], GucScope::Session).expect("set");
    assert_eq!(
        StmtLogConfig::from_guc(&g),
        StmtLogConfig {
            statement: LogStatement::Mod,
            min_duration_ms: 50,
            duration: true,
            min_duration_sample_ms: 25,
            statement_sample_rate: 0.5,
            transaction_sample_rate: 0.25,
            parameter_max_length: 128,
            error_verbosity: LogErrorVerbosity::Verbose,
            track_cost_delay_timing: true,
            track_wal_io_timing: true,
            ..StmtLogConfig::default()
        }
    );
    assert!(StmtLogConfig::default().debug_pretty_print);
    assert!(!StmtLogConfig::default().any_debug_or_stats());
    assert_eq!(StmtLogConfig::default().track_activity_query_size, 1024);
    assert!(!StmtLogConfig::default().track_cost_delay_timing);
    assert!(!StmtLogConfig::default().track_wal_io_timing);
    assert!(!StmtLogConfig::default().log_recovery_conflict_waits);
}

#[test]
fn extended_execute_logs_when_enabled() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET log_statement = 'all'").expect("set");
    logs.lock().expect("lock").clear();
    s.parse("q1", "SELECT $1::int", &[]).expect("parse");
    s.bind("", "q1", &[], &[Some(b"5".to_vec())], &[]).expect("bind");
    let _ = s.execute("", 0).expect("exec");
    let _ = s.sync().expect("sync");
    let out = logs.lock().expect("lock").clone();
    assert!(
        out.iter().any(|l| l == "LOG:  statement: SELECT $1::int\nDETAIL:  parameters: $1 = '5'"),
        "got: {out:?}"
    );
}

#[test]
fn log_lock_waits_emits_still_waiting_and_acquired() {
    let (db, logs) = captured_db();
    let mut holder = db.session("main", SessionOptions::default()).expect("holder");
    holder.simple_query("CREATE TABLE lw_t(id int)").expect("create");
    holder.simple_query("BEGIN; LOCK TABLE lw_t IN ACCESS EXCLUSIVE MODE").expect("lock");

    let db2 = db.clone();
    let waiter = std::thread::spawn(move || {
        let mut s = db2.session("main", SessionOptions::default()).expect("waiter");
        s.simple_query("SET log_lock_waits = on; SET deadlock_timeout = '30ms'").expect("set");
        s.simple_query("SELECT * FROM lw_t").expect("select");
    });

    std::thread::sleep(std::time::Duration::from_millis(120));
    holder.simple_query("COMMIT").expect("commit");
    waiter.join().expect("join");

    let out = logs.lock().expect("lock").clone();
    assert!(
        out.iter().any(|l| l.starts_with("LOG:  process ") && l.contains("still waiting for AccessShareLock")),
        "expected still waiting log, got: {out:?}"
    );
    assert!(
        out.iter().any(|l| l.starts_with("LOG:  process ") && l.contains("acquired AccessShareLock")),
        "expected acquired log, got: {out:?}"
    );
}

#[test]
fn log_lock_waits_off_emits_no_lock_logs() {
    let (db, logs) = captured_db();
    let mut holder = db.session("main", SessionOptions::default()).expect("holder");
    holder.simple_query("CREATE TABLE lw_off(id int)").expect("create");
    holder.simple_query("BEGIN; LOCK TABLE lw_off IN ACCESS EXCLUSIVE MODE").expect("lock");

    let db2 = db.clone();
    let waiter = std::thread::spawn(move || {
        let mut s = db2.session("main", SessionOptions::default()).expect("waiter");
        s.simple_query("SET deadlock_timeout = '30ms'").expect("set");
        s.simple_query("SELECT * FROM lw_off").expect("select");
    });

    std::thread::sleep(std::time::Duration::from_millis(100));
    holder.simple_query("COMMIT").expect("commit");
    waiter.join().expect("join");

    let out = logs.lock().expect("lock").clone();
    assert!(out.is_empty(), "expected no logs when log_lock_waits is off, got: {out:?}");
}

#[test]
fn copy_from_scanner_handles_comments_quotes_and_tight_parens() {
    assert!(!is_copy_from("COPY t -- from\n TO '/tmp/out'"));
    assert!(!is_copy_from("COPY t /* from */ TO '/tmp/out'"));
    assert!(!is_copy_from("COPY \"from\" TO '/tmp/out'"));
    assert!(is_copy_from("COPY t(a)FROM '/tmp/in'"));
    assert!(is_copy_from("COPY t(a, /* to */ b) FROM STDIN"));
}

#[test]
fn stmt_log_config_cache_tracks_generation_set_reset_and_rollback() {
    let (db, _logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(s.stmt_log_cache.get().0, 0);
    let c1 = s.stmt_log_config();
    let g1 = s.stmt_log_cache.get().0;
    assert_eq!(c1.statement, LogStatement::None);
    assert_eq!(g1, s.guc.generation());
    assert_eq!(s.stmt_log_config(), c1);
    assert_eq!(s.stmt_log_cache.get().0, g1);

    s.simple_query("SET log_statement = 'all'").expect("set");
    let c2 = s.stmt_log_config();
    assert_ne!(s.stmt_log_cache.get().0, g1);
    assert_eq!(c2.statement, LogStatement::All);

    s.simple_query("RESET log_statement").expect("reset");
    let c3 = s.stmt_log_config();
    assert_eq!(c3.statement, LogStatement::None);

    s.simple_query("BEGIN; SET LOCAL log_min_duration_sample = 0;").expect("begin");
    assert_eq!(s.stmt_log_config().min_duration_sample_ms, 0);
    s.simple_query("ROLLBACK").expect("rollback");
    assert_eq!(s.stmt_log_config().min_duration_sample_ms, -1);
}

#[test]
fn log_min_duration_sample_respects_statement_sample_rate() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET log_statement_sample_rate = 0.0; SET log_min_duration_sample = 0;").expect("set 0");
    assert!(!s.stmt_log_config().is_active());
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 1").expect("select");
    assert!(logs.lock().expect("lock").is_empty());

    s.simple_query("SET log_statement_sample_rate = 1.0;").expect("set 1");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 2").expect("select");
    let out = logs.lock().expect("lock").clone();
    assert!(out.iter().any(|l| l.contains("duration:") && l.contains("statement: SELECT 2")), "got: {out:?}");

    let rng = Cell::new(42);
    let hits = (0..100).filter(|_| sample_rate(&rng, 0.5)).count();
    assert!(hits > 20 && hits < 80, "expected ~50% sample, got {hits}/100");
}

#[test]
fn log_transaction_sample_rate_logs_and_resets_on_commit_and_rollback() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET log_transaction_sample_rate = 1.0;").expect("set");
    logs.lock().expect("lock").clear();

    s.simple_query("BEGIN").expect("begin");
    assert!(s.txn_sampled.get());
    s.simple_query("SELECT 10").expect("s1");
    s.simple_query("SELECT 20").expect("s2");
    s.simple_query("COMMIT").expect("commit");
    assert!(!s.txn_sampled.get());
    let tx_logs = std::mem::take(&mut *logs.lock().expect("lock"));
    assert!(tx_logs.iter().any(|l| l.contains("statement: SELECT 10")), "got: {tx_logs:?}");
    assert!(tx_logs.iter().any(|l| l.contains("statement: SELECT 20")), "got: {tx_logs:?}");

    s.simple_query("BEGIN").expect("begin");
    assert!(s.txn_sampled.get());
    s.simple_query("SELECT 30").expect("s3");
    s.simple_query("ROLLBACK").expect("rollback");
    assert!(!s.txn_sampled.get());
    logs.lock().expect("lock").clear();

    s.simple_query("SET log_transaction_sample_rate = 0.0;").expect("set 0");
    logs.lock().expect("lock").clear();
    s.simple_query("BEGIN; SELECT 40; COMMIT;").expect("tx2");
    assert!(!s.txn_sampled.get());
    assert!(logs.lock().expect("lock").is_empty());

    // No duplication when log_statement = 'all' already logged text.
    s.simple_query("SET log_statement = 'all'; SET log_transaction_sample_rate = 1.0;").expect("set both");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 50").expect("s50");
    let both = logs.lock().expect("lock").clone();
    assert_eq!(both.len(), 2, "got: {both:?}");
    assert_eq!(both[0], "LOG:  statement: SELECT 50");
    assert!(both[1].starts_with("LOG:  duration: ") && !both[1].contains("statement:"), "got: {both:?}");
}

#[test]
fn log_parameter_max_length_formats_extended_params() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET log_statement = 'all';").expect("set");
    let run = |s: &mut crate::Session, logs: &Arc<Mutex<Vec<String>>>| {
        logs.lock().expect("lock").clear();
        s.parse("p", "SELECT $1::text, $2::int", &[]).expect("parse");
        s.bind("", "p", &[], &[Some(b"hello world".to_vec()), None], &[]).expect("bind");
        let _ = s.execute("", 0).expect("exec");
        let _ = s.sync().expect("sync");
        s.close_statement("p").expect("close");
        logs.lock().expect("lock").clone()
    };
    let full = run(&mut s, &logs);
    assert!(full.iter().any(|l| l.contains("DETAIL:  parameters: $1 = 'hello world', $2 = NULL")), "got: {full:?}");
    s.simple_query("SET log_parameter_max_length = 5;").expect("set 5");
    let cut = run(&mut s, &logs);
    assert!(cut.iter().any(|l| l.contains("DETAIL:  parameters: $1 = 'hello...', $2 = NULL")), "got: {cut:?}");
    s.simple_query("SET log_parameter_max_length = 0;").expect("set 0");
    let zero = run(&mut s, &logs);
    assert!(zero.iter().all(|l| !l.contains("DETAIL:  parameters:")), "got: {zero:?}");
    // Control chars / newlines in bound parameters cannot forge log lines.
    logs.lock().expect("lock").clear();
    s.simple_query("SET log_parameter_max_length = -1;").expect("set -1");
    s.parse("p", "SELECT $1::text", &[]).expect("p");
    s.bind("", "p", &[], &[Some(b"ok\nLOG:  forged".to_vec())], &[]).expect("b");
    let (_, _) = (s.execute("", 0).expect("e"), s.sync().expect("sy"));
    s.close_statement("p").expect("c");
    let inj = logs.lock().expect("lock").clone();
    assert!(inj.iter().any(|l| l.contains("ok\\nLOG:  forged")) && inj.iter().all(|l| !l.contains("\nLOG:  forged")), "got: {inj:?}");

    s.simple_query("SET log_statement = 'none'; SET log_min_duration_statement = 0; SET log_parameter_max_length = -1;").expect("set dur");
    let dur = run(&mut s, &logs);
    assert!(dur.iter().any(|l| l.contains("duration:") && l.contains("statement:") && l.contains("DETAIL:  parameters: $1 = 'hello world', $2 = NULL")), "got: {dur:?}");
}

#[test]
fn format_server_error_respects_log_error_verbosity() {
    let err = PgError::new(pgarbor_common::SqlState::DIVISION_BY_ZERO, "division by zero")
        .with_detail("divisor was 0")
        .with_hint("check denominator")
        .with_context_line("autovacuum");
    assert_eq!(format_server_error(&err, LogErrorVerbosity::Terse), "ERROR:  division by zero");
    assert_eq!(
        format_server_error(&err, LogErrorVerbosity::Default),
        "ERROR:  division by zero\nDETAIL:  divisor was 0\nHINT:  check denominator\nCONTEXT:  autovacuum"
    );
    assert_eq!(
        format_server_error(&err, LogErrorVerbosity::Verbose),
        "ERROR:  22012: division by zero\nDETAIL:  divisor was 0\nHINT:  check denominator\nCONTEXT:  autovacuum"
    );
    assert_eq!(LogErrorVerbosity::parse("terse"), LogErrorVerbosity::Terse);
    assert_eq!(LogErrorVerbosity::parse("verbose"), LogErrorVerbosity::Verbose);
    assert_eq!(LogErrorVerbosity::parse("default"), LogErrorVerbosity::Default);
}

#[path = "stmt_log_tests_more.rs"]
mod more;
