//! End-to-end tests for Wave 86: `debug_print_*`, `debug_pretty_print`, `log_*_stats`,
//! `check_log_stats` mutual exclusion (incl. `RESET`), session-level `log_min_messages`
//! suppression, `sanitize_debug_tree` hardening, `gin_fuzzy_search_limit`, and
//! `max_parallel_maintenance_workers`.
use std::sync::{Arc, Mutex};

use pgarbor_common::{PgError, Result};

use super::scalar_text;
use crate::stmt_log::sanitize_debug_tree;
use crate::{Database, SessionOptions};

fn attach_log(db: &Database) -> Arc<Mutex<Vec<String>>> {
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        if let Ok(mut buf) = sink.lock() {
            buf.push(msg.to_owned());
        }
    });
    logs
}

fn take_logs(logs: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    let mut guard = logs.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

#[test]
fn wave86_tcop_debug_stats_gin_fuzzy_and_vacuum_parallel_e2e() -> Result<()> {
    let db = Database::in_memory()?;
    let logs = attach_log(&db);
    let mut s = db.session("main", SessionOptions::default())?;

    // 1. Default-off GUCs stay 100% silent (including default debug_pretty_print = on).
    s.simple_query("SELECT 1;")?;
    assert!(take_logs(&logs).is_empty(), "expected zero logs at defaults");

    // 2. debug_print_parse, debug_print_rewritten, debug_print_plan with pretty on/off.
    s.simple_query("SET debug_print_parse = on; SET debug_print_rewritten = on; SET debug_print_plan = on;")?;
    let _ = take_logs(&logs);
    s.simple_query("SELECT 1 + 2;")?;
    let pretty = take_logs(&logs);
    assert!(pretty.iter().any(|l| l.starts_with("LOG:  parse tree:\nDETAIL:  ")), "{pretty:?}");
    assert!(pretty.iter().any(|l| l.starts_with("LOG:  rewritten parse tree:\nDETAIL:  ")), "{pretty:?}");
    assert!(pretty.iter().any(|l| l.starts_with("LOG:  plan:\nDETAIL:  ")), "{pretty:?}");

    s.simple_query("SET debug_pretty_print = off;")?;
    let _ = take_logs(&logs);
    s.simple_query("SELECT 1 + 2;")?;
    let compact = take_logs(&logs);
    let plan_line = compact.iter().find(|l| l.starts_with("LOG:  plan:\nDETAIL:  ")).ok_or_else(|| PgError::internal("missing compact plan log"))?;
    let detail = plan_line.split_once("\nDETAIL:  ").map_or("", |(_, d)| d);
    assert!(!detail.contains('\n'), "compact debug_pretty_print=off should be single-line: {detail:?}");

    // 3. Session-level SET log_min_messages = 'fatal' suppresses LOG: from debug_print_plan.
    s.simple_query("SET log_min_messages = 'fatal';")?;
    let _ = take_logs(&logs);
    s.simple_query("SELECT 1 + 2;")?;
    assert!(take_logs(&logs).is_empty(), "session log_min_messages=fatal must suppress LOG:");
    s.simple_query("RESET log_min_messages; RESET debug_print_parse; RESET debug_print_rewritten; RESET debug_print_plan; RESET debug_pretty_print;")?;

    // 4. log_*_stats emit headers and check_log_stats rejects mutual exclusion with 22023.
    s.simple_query("SET log_parser_stats = on; SET log_planner_stats = on; SET log_executor_stats = on;")?;
    let _ = take_logs(&logs);
    s.simple_query("SELECT 42;")?;
    let st = take_logs(&logs);
    assert!(st.iter().any(|l| l.starts_with("LOG:  PARSER STATISTICS")), "{st:?}");
    assert!(st.iter().any(|l| l.starts_with("LOG:  PARSE ANALYSIS STATISTICS")), "{st:?}");
    assert!(st.iter().any(|l| l.starts_with("LOG:  PLANNER STATISTICS")), "{st:?}");
    assert!(st.iter().any(|l| l.starts_with("LOG:  EXECUTOR STATISTICS")), "{st:?}");

    let err = s.simple_query("SET log_statement_stats = on;").err();
    assert!(err.is_some_and(|e| e.sqlstate.code() == "22023"), "expected 22023 enabling log_statement_stats");
    s.simple_query("RESET log_parser_stats; RESET log_planner_stats; RESET log_executor_stats;")?;
    s.simple_query("SET log_statement_stats = on;")?;
    let err2 = s.simple_query("SET log_planner_stats = on;").err();
    assert!(err2.is_some_and(|e| e.sqlstate.code() == "22023"), "expected 22023 enabling log_planner_stats");
    let _ = take_logs(&logs);
    s.simple_query("SELECT 99;")?;
    assert!(take_logs(&logs).iter().any(|l| l.starts_with("LOG:  QUERY STATISTICS")));
    s.simple_query("RESET log_statement_stats;")?;

    // 5. sanitize_debug_tree strips ANSI CSI/OSC, bidi/line-sep, and \r; compact turns \n into space.
    let dirty = "ok\x1b[31mred\x1b]0;title\x07\u{202E}\u{2028}\r\nnext".to_string();
    assert_eq!(sanitize_debug_tree(dirty.clone(), true), "okred\nnext");
    assert_eq!(sanitize_debug_tree(dirty, false), "okred next");

    // 6. gin_fuzzy_search_limit caps real GIN-indexed search when >0 and is unlimited when 0.
    s.simple_query("CREATE TABLE w86_gin (id int, tags int[]);")?;
    s.simple_query("INSERT INTO w86_gin SELECT g, ARRAY[1, g] FROM generate_series(1, 25) g;")?;
    s.simple_query("CREATE INDEX w86_gin_idx ON w86_gin USING gin (tags);")?;
    s.simple_query("SET enable_seqscan = off;")?;
    assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM w86_gin WHERE tags @> ARRAY[1];")?, "25");
    s.simple_query("SET gin_fuzzy_search_limit = 5;")?;
    assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM w86_gin WHERE tags @> ARRAY[1];")?, "5");
    s.simple_query("RESET gin_fuzzy_search_limit; RESET enable_seqscan;")?;

    // 7. max_parallel_maintenance_workers + VACUUM (PARALLEL 4) on normal and temp tables.
    s.simple_query("SET max_parallel_maintenance_workers = 1;")?;
    s.simple_query("VACUUM (PARALLEL 4) w86_gin;")?;
    s.simple_query("CREATE TEMP TABLE w86_tmp (x int);")?;
    let tmp_res = s.simple_query("VACUUM (PARALLEL 4) w86_tmp;")?;
    assert!(
        tmp_res
            .iter()
            .flat_map(|st| &st.notices)
            .any(|n| n.message.contains("cannot vacuum temporary tables in parallel")),
        "expected temp parallel vacuum warning: {tmp_res:?}"
    );
    s.simple_query("RESET max_parallel_maintenance_workers;")?;

    // 8. Extended protocol honors debug_print_parse + log_executor_stats + cache bypass.
    s.simple_query("SET debug_print_parse = on; SET log_executor_stats = on;")?;
    let _ = take_logs(&logs);
    s.parse("", "SELECT 7 + 8", &[])?;
    s.bind("", "", &[], &[], &[])?;
    let _ = s.execute("", 0)?;
    let ext_logs = take_logs(&logs);
    assert!(ext_logs.iter().any(|l| l.starts_with("LOG:  parse tree:\nDETAIL:  ")), "{ext_logs:?}");
    assert!(ext_logs.iter().any(|l| l.starts_with("LOG:  EXECUTOR STATISTICS")), "{ext_logs:?}");
    s.simple_query("RESET debug_print_parse; RESET log_executor_stats;")?;

    // 9. apply_command_line and ALTER SYSTEM (file_value) enforce check_log_stats (22023).
    let guc = crate::guc::GucTable::new(true);
    guc.apply_command_line("log_statement_stats", "on")?;
    let cli_err = guc.apply_command_line("log_parser_stats", "on").err();
    assert!(cli_err.is_some_and(|e| e.sqlstate.code() == "22023"), "expected 22023 from apply_command_line");
    let sys_err = guc.file_value("log_planner_stats", &["on".to_string()]).err();
    assert!(sys_err.is_some_and(|e| e.sqlstate.code() == "22023"), "expected 22023 from file_value");
    Ok(())
}

#[path = "session_utility_wave87_tests.rs"]
mod session_utility_wave87_tests;
