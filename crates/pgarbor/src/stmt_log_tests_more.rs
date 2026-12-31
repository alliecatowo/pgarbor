use super::super::*;
use super::captured_db;
use std::sync::{Arc, Mutex};

use crate::{Database, OpenOptions, SessionOptions};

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
