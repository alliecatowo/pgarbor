//! End-to-end tests for Wave 88: `vacuum_cost_*`, `vacuum_max_eager_freeze_failure_rate`,
//! `trace_sort`, `log_checkpoints`, `log_timezone`, `log_line_prefix`, `log_min_error_statement`,
//! `log_parameter_max_length_on_error` (no default leak on error), and `trace_notify`
//! (incl. control-char sanitization).
use std::sync::{Arc, Mutex};

use pgarbor_common::Result;

use super::scalar_text;
use crate::{Database, OpenOptions, SessionOptions};

#[test]
fn wave88_gucs_end_to_end() -> Result<()> {
    let db = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![
                ("log_timezone".to_string(), "America/New_York".to_string()),
                ("log_line_prefix".to_string(), "[%p] %q".to_string()),
            ],
            ..OpenOptions::in_memory()
        },
    )?;
    assert_eq!(db.log_timezone_setting(), "America/New_York");
    assert_eq!(db.log_line_prefix_template(), "[%p] %q");

    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(msg.to_owned());
        }
    });
    let take_logs = |buf: &Arc<Mutex<Vec<String>>>| -> Vec<String> {
        buf.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
    };

    let mut s = db.session("main", SessionOptions::default())?;

    // 1. log_timezone is SIGHUP (55P02 on SET), and invalid startup value raises 22023 naming "log_timezone".
    let tz_set_err = s.simple_query("SET log_timezone = 'Invalid/Zone'").err();
    assert!(
        tz_set_err.as_ref().is_some_and(|e| e.sqlstate.code() == "55P02"),
        "expected 55P02 for SET log_timezone, got {tz_set_err:?}"
    );
    let tz_err = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![("log_timezone".to_string(), "Invalid/Zone".to_string())],
            ..OpenOptions::in_memory()
        },
    )
    .err();
    assert!(
        tz_err.as_ref().is_some_and(|e| e.sqlstate.code() == "22023" && e.message.contains("log_timezone")),
        "expected 22023 for log_timezone, got {tz_err:?}"
    );

    // 2. log_checkpoints defaults to on (SIGHUP: 55P02 on SET) and emits PG 18.7 8-hex-digit LSNs; off is silent.
    s.simple_query("CHECKPOINT;")?;
    let cp_on = take_logs(&logs);
    assert!(cp_on.iter().any(|l| l == "LOG:  checkpoint starting: immediate force wait"), "{cp_on:?}");
    assert!(cp_on.iter().any(|l| l.contains("lsn=0/00000000, redo lsn=0/00000000")), "{cp_on:?}");

    let cp_set_err = s.simple_query("SET log_checkpoints = off;").err();
    assert!(
        cp_set_err.as_ref().is_some_and(|e| e.sqlstate.code() == "55P02"),
        "expected 55P02 for SET log_checkpoints, got {cp_set_err:?}"
    );
    let db_quiet = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![("log_checkpoints".to_string(), "off".to_string())],
            ..OpenOptions::in_memory()
        },
    )?;
    let quiet_logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let qsink = Arc::clone(&quiet_logs);
    db_quiet.on_server_log(move |msg| {
        if let Ok(mut guard) = qsink.lock() {
            guard.push(msg.to_owned());
        }
    });
    let mut sq = db_quiet.session("main", SessionOptions::default())?;
    sq.simple_query("CHECKPOINT;")?;
    assert!(take_logs(&quiet_logs).is_empty());

    // 3. trace_sort off is silent; on logs begin and ended.
    s.simple_query("CREATE TABLE w88_t (id int); INSERT INTO w88_t VALUES (3), (1), (2);")?;
    assert_eq!(scalar_text(&mut s, "SELECT string_agg(id::text, ',' ORDER BY id) FROM w88_t")?, "1,2,3");
    assert!(take_logs(&logs).is_empty());

    s.simple_query("SET trace_sort = on;")?;
    assert_eq!(scalar_text(&mut s, "SELECT string_agg(id::text, ',' ORDER BY id) FROM w88_t")?, "1,2,3");
    let sort_logs = take_logs(&logs);
    assert!(sort_logs.iter().any(|l| l.starts_with("LOG:  begin tuple sort: ")), "{sort_logs:?}");
    assert!(sort_logs.iter().any(|l| l.contains(" ended, Memory: ")), "{sort_logs:?}");
    s.simple_query("RESET trace_sort;")?;

    // 4. vacuum_cost_* and vacuum_max_eager_freeze_failure_rate execute cleanly for VACUUM & VACUUM FULL.
    s.simple_query("SET vacuum_cost_delay = 0; SET vacuum_cost_limit = 200; SET vacuum_max_eager_freeze_failure_rate = 0.05;")?;
    s.simple_query("VACUUM w88_t;")?;
    s.simple_query("VACUUM FULL w88_t;")?;
    s.simple_query("RESET vacuum_cost_delay; RESET vacuum_cost_limit; RESET vacuum_max_eager_freeze_failure_rate;")?;

    // 5. trace_notify sanitizes control characters in quoted channel names.
    s.simple_query("SET trace_notify = on;")?;
    let _ = take_logs(&logs);
    s.simple_query("LISTEN \"w88\nch\";")?;
    let notify_logs = take_logs(&logs);
    assert!(notify_logs.iter().any(|l| l.contains("Async_Listen(\"") && !l.contains('\n')), "{notify_logs:?}");
    s.simple_query("UNLISTEN *; RESET trace_notify;")?;

    // 6. log_parameter_max_length_on_error defaults to 0 (no leak) and works when raised.
    s.parse("w88_p", "SELECT $1::text", &[])?;
    s.bind("", "w88_p", &[], &[Some(b"topsecret".to_vec())], &[])?;
    assert_eq!(s.portal_params_detail(""), None);
    s.simple_query("SET log_parameter_max_length_on_error = -1;")?;
    s.bind("", "w88_p", &[], &[Some(b"topsecret".to_vec())], &[])?;
    assert_eq!(s.portal_params_detail(""), Some("$1 = 'topsecret'".to_string()));
    Ok(())
}
