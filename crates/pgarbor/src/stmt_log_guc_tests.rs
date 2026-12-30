//! Tests for Wave 88 logging & notification GUCs (`log_timezone`, `log_line_prefix`,
//! `log_min_error_statement`, `log_parameter_max_length_on_error`, `trace_notify`).
use super::*;
use std::sync::{Arc, Mutex};

use crate::{Database, OpenOptions, SessionOptions};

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
    assert_eq!(db_utc.log_timezone_setting(), "etc/utc");

    let opts_bad = OpenOptions {
        settings: vec![("log_timezone".to_string(), "No/Such_Zone".to_string())],
        ..OpenOptions::in_memory()
    };
    let err = Database::create("memory.pga", opts_bad).expect_err("bad log_timezone");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.contains("\"log_timezone\""), "got: {}", err.message);
    assert!(!err.message.contains("\"TimeZone\""), "got: {}", err.message);

    // Ensure a value literally containing "TimeZone" is not rewritten in the error message.
    let opts_literal = OpenOptions {
        settings: vec![("log_timezone".to_string(), "\"TimeZone\"".to_string())],
        ..OpenOptions::in_memory()
    };
    let err_lit = Database::create("memory.pga", opts_literal).expect_err("bad literal tz");
    assert_eq!(err_lit.sqlstate.code(), "22023");
    assert!(err_lit.message.starts_with("invalid value for parameter \"log_timezone\":"), "got: {}", err_lit.message);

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
    // Trailing newline must not produce a dangling "\n\t".
    assert_eq!(
        db.format_stderr_log_line("ERROR:  boom\nDETAIL:  why\n"),
        format!("[{pid}] ERROR:  boom\n\tDETAIL:  why\n")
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
    assert_eq!(StmtLogConfig::default().parameter_max_length_on_error, 0);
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
fn portal_params_detail_respects_on_error_limit() {
    let (db, _logs) = captured_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.parse("p_err", "SELECT $1::text", &[]).expect("parse");
    s.bind("", "p_err", &[], &[Some(b"secret123".to_vec())], &[]).expect("bind");
    // Default log_parameter_max_length_on_error = 0 -> must NOT leak parameters.
    assert_eq!(s.portal_params_detail(""), None);

    s.simple_query("SET log_parameter_max_length_on_error = 6").expect("set limit");
    s.bind("", "p_err", &[], &[Some(b"secret123".to_vec())], &[]).expect("rebind");
    assert_eq!(s.portal_params_detail(""), Some("$1 = 'secret...'".to_string()));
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
