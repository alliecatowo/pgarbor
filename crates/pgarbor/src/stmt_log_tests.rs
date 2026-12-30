use super::*;
use std::sync::{Arc, Mutex};

use crate::{Database, GucScope, OpenOptions, SessionOptions};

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

#[test]
fn log_message_level_ordering_and_parsing() {
    let ordered = [
        LogMessageLevel::Debug5,
        LogMessageLevel::Debug4,
        LogMessageLevel::Debug3,
        LogMessageLevel::Debug2,
        LogMessageLevel::Debug1,
        LogMessageLevel::Info,
        LogMessageLevel::Notice,
        LogMessageLevel::Warning,
        LogMessageLevel::Error,
        LogMessageLevel::Log,
        LogMessageLevel::Fatal,
        LogMessageLevel::Panic,
    ];
    for pair in ordered.windows(2) {
        assert!(pair[0] < pair[1], "expected {:?} < {:?}", pair[0], pair[1]);
    }
    assert_eq!(LogMessageLevel::parse("debug"), LogMessageLevel::Debug2);
    assert_eq!(LogMessageLevel::parse("ERROR"), LogMessageLevel::Error);
    assert_eq!(LogMessageLevel::parse("log"), LogMessageLevel::Log);
    assert_eq!(LogMessageLevel::parse("unknown"), LogMessageLevel::Warning);
    assert_eq!(LogMessageLevel::from_prefix("WARNING:  heads up"), LogMessageLevel::Warning);
    assert_eq!(LogMessageLevel::from_prefix("ERROR:  boom"), LogMessageLevel::Error);
    assert_eq!(LogMessageLevel::from_prefix("LOG:  statement: SELECT 'ERROR: x'"), LogMessageLevel::Log);
    assert_eq!(LogMessageLevel::from_prefix("NOTICE:  fyi"), LogMessageLevel::Notice);
    assert_eq!(LogMessageLevel::from_prefix("FATAL:  bye"), LogMessageLevel::Fatal);
    assert_eq!(LogMessageLevel::from_prefix("PANIC:  halt"), LogMessageLevel::Panic);
    assert_eq!(LogMessageLevel::from_prefix("unprefixed message"), LogMessageLevel::Log);
    assert_eq!(LogMessageLevel::from_prefix("custom: value"), LogMessageLevel::Log);
}

#[test]
fn log_min_messages_default_warning_filters_below_warning() {
    let (db, logs) = captured_db();
    assert_eq!(db.log_min_messages(), LogMessageLevel::Warning);
    for msg in [
        "INFO:  hidden info",
        "NOTICE:  hidden notice",
        "WARNING:  shown warning",
        "ERROR:  shown error",
        "LOG:  shown log",
        "FATAL:  shown fatal",
        "PANIC:  shown panic",
    ] {
        db.server_log(msg);
    }
    db.server_log_at(LogMessageLevel::Debug1, "DEBUG1:  hidden debug");
    db.server_log_at(LogMessageLevel::Log, "explicit log");
    let out = logs.lock().expect("lock").clone();
    assert_eq!(
        out,
        vec![
            "WARNING:  shown warning",
            "ERROR:  shown error",
            "LOG:  shown log",
            "FATAL:  shown fatal",
            "PANIC:  shown panic",
            "explicit log",
        ]
    );
}

#[test]
fn log_min_messages_fatal_suppresses_log_and_error() {
    let opts = OpenOptions {
        settings: vec![("log_min_messages".to_string(), "fatal".to_string())],
        ..OpenOptions::in_memory()
    };
    let db = Database::create("memory.pga", opts).expect("db");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        sink.lock().expect("lock").push(msg.to_owned());
    });
    assert_eq!(db.log_min_messages(), LogMessageLevel::Fatal);
    for msg in ["WARNING:  w", "ERROR:  e", "LOG:  l", "FATAL:  f", "PANIC:  p"] {
        db.server_log(msg);
    }
    let out = logs.lock().expect("lock").clone();
    assert_eq!(out, vec!["FATAL:  f", "PANIC:  p"]);
}

#[test]
fn server_version_num_defaults_to_180007() {
    let db = Database::in_memory().expect("db");
    assert_eq!(db.server_version_num(), 180007);
}

#[test]
fn debug_print_trees_respect_pretty_print() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert!(!s.stmt_log_config().is_active());
    assert!(s.stmt_log_config().debug_pretty_print);

    s.simple_query("SET debug_print_parse = on; SET debug_print_rewritten = on; SET debug_print_plan = on;")
        .expect("set debug flags");
    assert!(s.stmt_log_config().is_active());
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 1").expect("select pretty");
    let pretty = std::mem::take(&mut *logs.lock().expect("lock"));
    for header in ["LOG:  parse tree:\nDETAIL:  ", "LOG:  rewritten parse tree:\nDETAIL:  ", "LOG:  plan:\nDETAIL:  "] {
        let entry = pretty.iter().find(|l| l.starts_with(header));
        assert!(
            entry.is_some_and(|e| e.matches('\n').count() > 1),
            "expected multi-line pretty tree for {header:?} in {pretty:?}"
        );
    }

    s.simple_query("SET debug_pretty_print = off").expect("set pretty off");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 1").expect("select compact");
    let compact = std::mem::take(&mut *logs.lock().expect("lock"));
    for header in ["LOG:  parse tree:\nDETAIL:  ", "LOG:  rewritten parse tree:\nDETAIL:  ", "LOG:  plan:\nDETAIL:  "] {
        let entry = compact.iter().find(|l| l.starts_with(header));
        assert!(
            entry.is_some_and(|e| e.matches('\n').count() == 1),
            "expected single-line compact tree for {header:?} in {compact:?}"
        );
    }
}

#[test]
fn log_stats_emit_headers_and_stay_silent_at_defaults() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SELECT 1").expect("default select");
    assert!(logs.lock().expect("lock").is_empty());

    s.simple_query("SET log_parser_stats = on; SET log_planner_stats = on; SET log_executor_stats = on;")
        .expect("set phase stats");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 42").expect("select with phase stats");
    let phase = std::mem::take(&mut *logs.lock().expect("lock"));
    for title in [
        "LOG:  PARSER STATISTICS\nDETAIL:  ! system usage stats:\n!       ",
        "LOG:  PARSE ANALYSIS STATISTICS\nDETAIL:  ! system usage stats:\n!       ",
        "LOG:  PLANNER STATISTICS\nDETAIL:  ! system usage stats:\n!       ",
        "LOG:  EXECUTOR STATISTICS\nDETAIL:  ! system usage stats:\n!       ",
    ] {
        assert!(
            phase.iter().any(|l| l.starts_with(title) && l.ends_with(" s elapsed")),
            "missing {title:?} in {phase:?}"
        );
    }

    s.simple_query(
        "SET log_parser_stats = off; SET log_planner_stats = off; SET log_executor_stats = off; SET log_statement_stats = on;",
    )
    .expect("switch to statement stats");
    logs.lock().expect("lock").clear();
    s.simple_query("SELECT 99").expect("select with statement stats");
    let stmt = logs.lock().expect("lock").clone();
    assert!(
        stmt.iter().any(|l| {
            l.starts_with("LOG:  QUERY STATISTICS\nDETAIL:  ! system usage stats:\n!       ")
                && l.ends_with(" s elapsed")
        }),
        "missing QUERY STATISTICS in {stmt:?}"
    );
}

#[test]
fn check_log_stats_enforces_mutual_exclusion() {
    let (db, _logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");

    s.simple_query("SET log_parser_stats = on").expect("enable parser stats");
    let err = s.simple_query_raw("SET log_statement_stats = on").error.expect("expected 22023");
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(
        err.detail.as_deref(),
        Some("Cannot enable \"log_statement_stats\" when \"log_parser_stats\", \"log_planner_stats\", or \"log_executor_stats\" is true.")
    );

    s.simple_query("SET log_parser_stats = off").expect("disable parser stats");
    s.simple_query("SET log_statement_stats = on").expect("enable statement stats");
    let err = s.simple_query_raw("SET log_planner_stats = on").error.expect("expected 22023");
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(
        err.detail.as_deref(),
        Some("Cannot enable parameter when \"log_statement_stats\" is true.")
    );

    s.simple_query("RESET log_statement_stats").expect("reset statement stats");
    s.simple_query("SET log_planner_stats = on").expect("enable planner stats after reset");
}

#[test]
fn truncate_utf8_bytes_respects_char_boundaries() {
    assert_eq!(truncate_utf8_bytes("abcdef", 10), "abcdef");
    assert_eq!(truncate_utf8_bytes("abcdef", 3), "abc");
    assert_eq!(truncate_utf8_bytes("abcdef", 0), "");
    // "é" is 2 bytes, "😀" is 4 bytes.
    assert_eq!(truncate_utf8_bytes("aé", 1), "a");
    assert_eq!(truncate_utf8_bytes("aé", 2), "a");
    assert_eq!(truncate_utf8_bytes("aé", 3), "aé");
    assert_eq!(truncate_utf8_bytes("😀x", 3), "");
    assert_eq!(truncate_utf8_bytes("😀x", 4), "😀");
    assert_eq!(truncate_utf8_bytes("😀x", 5), "😀x");
}

#[test]
fn track_activity_query_size_truncates_activity_and_stays_inactive() {
    let opts = OpenOptions {
        settings: vec![("track_activity_query_size".to_string(), "100".to_string())],
        ..OpenOptions::in_memory()
    };
    let db = Database::create("memory.pga", opts).expect("db");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let cfg = s.stmt_log_config();
    assert_eq!(cfg.track_activity_query_size, 100);
    assert!(!cfg.is_active());

    let sql = format!("SELECT '{}'", "x".repeat(150));
    s.simple_query(&sql).expect("select");
    let activity = s.handle.shared().activity();
    assert_eq!(activity.query.len(), 100);
    assert_eq!(activity.query, &sql[..100]);

    // Multi-byte UTF-8 boundary is respected without panicking.
    let mb_sql = format!("SELECT '{}é'", "a".repeat(91));
    assert_eq!(mb_sql.len(), 102);
    s.simple_query(&mb_sql).expect("select multibyte");
    let mb_activity = s.handle.shared().activity();
    assert!(mb_activity.query.len() <= 100);
    assert_eq!(mb_activity.query, truncate_utf8_bytes(&mb_sql, 100));
}

#[test]
fn timing_and_recovery_flags_do_not_activate_stmt_logging() {
    let opts = OpenOptions {
        settings: vec![
            ("track_cost_delay_timing".to_string(), "on".to_string()),
            ("track_wal_io_timing".to_string(), "on".to_string()),
            ("log_recovery_conflict_waits".to_string(), "on".to_string()),
        ],
        ..OpenOptions::in_memory()
    };
    let db = Database::create("memory.pga", opts).expect("db");
    let s = db.session("main", SessionOptions::default()).expect("session");
    let cfg = s.stmt_log_config();
    assert!(cfg.track_cost_delay_timing);
    assert!(cfg.track_wal_io_timing);
    assert!(cfg.log_recovery_conflict_waits);
    assert!(!cfg.is_active());
}

#[test]
fn log_recovery_conflict_wait_respects_guc() {
    let (db_off, logs_off) = captured_db();
    db_off.log_recovery_conflict_wait("conflict with tablespace", 42.5);
    assert!(logs_off.lock().expect("lock").is_empty());

    let opts = OpenOptions {
        settings: vec![("log_recovery_conflict_waits".to_string(), "on".to_string())],
        ..OpenOptions::in_memory()
    };
    let db_on = Database::create("memory.pga", opts).expect("db");
    let logs_on = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs_on);
    db_on.on_server_log(move |msg| {
        sink.lock().expect("lock").push(msg.to_owned());
    });
    db_on.log_recovery_conflict_wait("conflict with snapshot", 12.3456);
    assert_eq!(
        logs_on.lock().expect("lock").clone(),
        vec!["LOG:  recovery still waiting after 12.346 ms: conflict with snapshot"]
    );
}

#[test]
fn log_startup_progress_respects_interval_and_zero_disables() {
    let (db_default, logs_default) = captured_db();
    assert_eq!(db_default.startup_progress_interval_ms(), 10_000);
    db_default.log_startup_progress("syncing data directory", 9_999.0);
    assert!(logs_default.lock().expect("lock").is_empty());
    db_default.log_startup_progress("syncing data directory", 12_346.0);
    assert_eq!(
        logs_default.lock().expect("lock").clone(),
        vec!["LOG:  syncing data directory, elapsed time: 12.35 s"]
    );

    let opts_zero = OpenOptions {
        settings: vec![("log_startup_progress_interval".to_string(), "0".to_string())],
        ..OpenOptions::in_memory()
    };
    let db_zero = Database::create("memory.pga", opts_zero).expect("db");
    let logs_zero = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs_zero);
    db_zero.on_server_log(move |msg| {
        sink.lock().expect("lock").push(msg.to_owned());
    });
    assert_eq!(db_zero.startup_progress_interval_ms(), 0);
    db_zero.log_startup_progress("syncing data directory", 99_999.0);
    assert!(logs_zero.lock().expect("lock").is_empty());
}

#[test]
fn log_timezone_validation_and_canonical_storage() {
    let opts_ny = OpenOptions {
        settings: vec![("log_timezone".to_string(), "America/New_York".to_string())],
        ..OpenOptions::in_memory()
    };
    let db_ny = Database::create("memory.pga", opts_ny).expect("db ny");
    assert_eq!(db_ny.log_timezone_setting(), "America/New_York");

    let opts_utc = OpenOptions {
        settings: vec![("log_timezone".to_string(), "etc/utc".to_string())],
        ..OpenOptions::in_memory()
    };
    let db_utc = Database::create("memory.pga", opts_utc).expect("db utc");
    assert_eq!(db_utc.log_timezone_setting(), "UTC");

    let opts_bad = OpenOptions {
        settings: vec![("log_timezone".to_string(), "No/Such_Zone".to_string())],
        ..OpenOptions::in_memory()
    };
    let err = Database::create("memory.pga", opts_bad).expect_err("bad log_timezone");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.contains("\"log_timezone\""), "got: {}", err.message);
    assert!(!err.message.contains("\"TimeZone\""), "got: {}", err.message);

    let g = GucTable::new(true);
    g.apply_command_line("log_timezone", "utc+5").expect("posix tz");
    assert_eq!(g.show("log_timezone").expect("show"), "UTC+5");
}

#[test]
fn log_line_prefix_formats_stderr_without_changing_sink() {
    let (db_default, _logs_default) = captured_db();
    assert_eq!(db_default.log_line_prefix_template(), "%m [%p] ");
    assert_eq!(db_default.log_timezone_setting(), "UTC");

    let opts = OpenOptions {
        settings: vec![
            ("log_line_prefix".to_string(), "[%p] %q%u@%d ".to_string()),
            ("log_timezone".to_string(), "UTC".to_string()),
        ],
        ..OpenOptions::in_memory()
    };
    let db = Database::create("memory.pga", opts).expect("db");
    let pid = pgarbor_common::time::process_id();
    assert_eq!(
        db.format_stderr_log_line("ERROR:  boom\nDETAIL:  why"),
        format!("[{pid}] ERROR:  boom\n\tDETAIL:  why")
    );

    let logs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        sink.lock().expect("lock").push(msg.to_owned());
    });
    db.server_log("ERROR:  raw");
    assert_eq!(logs.lock().expect("lock").clone(), vec!["ERROR:  raw"]);
}

#[test]
fn log_min_error_statement_filters_and_formats() {
    assert_eq!(StmtLogConfig::default().log_min_error_statement, LogMessageLevel::Error);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Debug), LogMessageLevel::Debug1);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Info), LogMessageLevel::Info);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Notice), LogMessageLevel::Notice);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Warning), LogMessageLevel::Warning);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Error), LogMessageLevel::Error);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Log), LogMessageLevel::Log);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Fatal), LogMessageLevel::Fatal);
    assert_eq!(LogMessageLevel::from_severity(pgarbor_common::Severity::Panic), LogMessageLevel::Panic);

    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let err = PgError::new(pgarbor_common::SqlState::DIVISION_BY_ZERO, "division by zero");

    // Default: Error >= Error -> includes STATEMENT and DETAIL: parameters.
    s.log_error_statement(&err, "SELECT 1/$1", Some("$1 = '0'"));
    assert_eq!(
        std::mem::take(&mut *logs.lock().expect("lock")),
        vec!["ERROR:  division by zero\nSTATEMENT:  SELECT 1/$1\nDETAIL:  parameters: $1 = '0'"]
    );

    // Empty SQL omits STATEMENT line.
    s.log_error_statement(&err, "", Some("$1 = '0'"));
    assert_eq!(
        std::mem::take(&mut *logs.lock().expect("lock")),
        vec!["ERROR:  division by zero"]
    );

    // Raising log_min_error_statement to fatal omits STATEMENT but still logs ERROR.
    s.simple_query("SET log_min_error_statement = 'fatal'").expect("set fatal");
    s.log_error_statement(&err, "SELECT 1/0", None);
    assert_eq!(
        std::mem::take(&mut *logs.lock().expect("lock")),
        vec!["ERROR:  division by zero"]
    );

    // Raising log_min_messages to fatal suppresses ERROR altogether.
    s.simple_query("SET log_min_messages = 'fatal'").expect("set min fatal");
    s.log_error_statement(&err, "SELECT 1/0", None);
    assert!(logs.lock().expect("lock").is_empty());

    // Lowering both to warning logs warnings with STATEMENT; verbose includes SQLSTATE.
    s.simple_query(
        "SET log_min_messages = 'warning'; SET log_min_error_statement = 'warning'; SET log_error_verbosity = 'verbose';",
    )
    .expect("set warning verbose");
    let warn = PgError::new(pgarbor_common::SqlState::WARNING, "heads up")
        .with_severity(pgarbor_common::Severity::Warning);
    s.log_error_statement(&warn, "SELECT warn()", None);
    assert_eq!(
        std::mem::take(&mut *logs.lock().expect("lock")),
        vec!["WARNING:  01000: heads up\nSTATEMENT:  SELECT warn()"]
    );
}

#[test]
fn trace_notify_emits_only_when_enabled() {
    let (db, logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let pid = s.pid();

    s.simple_query("LISTEN ch; NOTIFY ch, 'hi'; UNLISTEN ch; UNLISTEN *;").expect("default off");
    assert!(logs.lock().expect("lock").is_empty());

    s.simple_query("SET trace_notify = on").expect("enable trace_notify");
    logs.lock().expect("lock").clear();
    s.simple_query("LISTEN ch").expect("listen");
    s.simple_query("NOTIFY ch, 'hi'").expect("notify");
    s.simple_query("UNLISTEN ch").expect("unlisten");
    s.simple_query("UNLISTEN *").expect("unlisten all");
    assert_eq!(
        std::mem::take(&mut *logs.lock().expect("lock")),
        vec![
            format!("LOG:  {pid}: Async_Listen(\"ch\")"),
            format!("LOG:  {pid}: Async_Notify(\"ch\")"),
            format!("LOG:  {pid}: AtCommit_Notify: committed 1 notification(s)"),
            format!("LOG:  {pid}: Async_Unlisten(\"ch\")"),
            format!("LOG:  {pid}: Async_UnlistenAll"),
        ]
    );

    // Aborted transaction emits Async_Notify but not AtCommit_Notify.
    s.simple_query("BEGIN; NOTIFY ch, 'aborted'; ROLLBACK;").expect("rollback notify");
    let rolled_back = std::mem::take(&mut *logs.lock().expect("lock"));
    assert_eq!(rolled_back, vec![format!("LOG:  {pid}: Async_Notify(\"ch\")")]);
}
