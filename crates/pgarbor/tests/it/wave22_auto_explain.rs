//! Wave 22: `LOAD 'auto_explain'`, `LOAD 'pgoutput'`, `LOAD 'pg_stat_statements'`, and
//! `auto_explain.*` GUCs with real EXPLAIN notice emission.

use pgarbor::Database;
use pgarbor_common::Severity;
use pgarbor_types::Datum;

use crate::support::{assert_fails, execute, open_main, rows};

#[test]
fn load_builtin_libraries_auto_explain_pgoutput_pg_stat_statements() {
    let (_db, mut s) = open_main();
    for lib in ["auto_explain", "pgoutput", "pg_stat_statements", "$libdir/auto_explain.so"] {
        let out = s.simple_query(&format!("LOAD '{lib}'")).expect("LOAD succeeds");
        assert_eq!(out[0].result.tag(), "LOAD");
    }
    assert!(pgarbor::pg_stat_statements::global().is_enabled());
}

#[test]
fn auto_explain_defaults_off_and_gucs_registered() {
    let (_db, mut s) = open_main();
    // Before LOAD 'auto_explain', auto_explain.log_min_duration is unknown.
    assert_fails(
        &mut s,
        "SHOW auto_explain.log_min_duration",
        "42704",
        "unrecognized configuration parameter \"auto_explain.log_min_duration\"",
    );

    execute(&mut s, "LOAD 'auto_explain'");
    let expected = [
        ("auto_explain.log_min_duration", "-1"),
        ("auto_explain.log_analyze", "off"),
        ("auto_explain.log_verbose", "off"),
        ("auto_explain.log_buffers", "off"),
        ("auto_explain.log_format", "text"),
        ("auto_explain.log_nested_statements", "off"),
        ("auto_explain.sample_rate", "1"),
        ("auto_explain.log_level", "log"),
    ];
    for (name, val) in expected {
        let got = rows(&mut s, &format!("SHOW {name}"));
        assert_eq!(got, [[Datum::Text(val.into())]], "default for {name}");
    }

    // Off by default: no EXPLAIN notice emitted.
    let out = s.simple_query("SELECT 1").expect("select 1");
    assert!(
        out[0].notices.is_empty(),
        "expected no auto_explain notices when log_min_duration = -1, got {:?}",
        out[0].notices
    );

    // Appears in pg_settings after LOAD.
    let settings = rows(
        &mut s,
        "SELECT name FROM pg_settings WHERE name LIKE 'auto_explain.%' ORDER BY name",
    );
    assert_eq!(settings.len(), 8, "expected 8 auto_explain GUCs in pg_settings, got {settings:?}");
}

#[test]
fn auto_explain_emits_text_and_json_analyze_notices() {
    let (_db, mut s) = open_main();
    execute(&mut s, "CREATE TABLE ae_items (id int PRIMARY KEY, val text)");
    execute(&mut s, "INSERT INTO ae_items VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    execute(&mut s, "LOAD 'auto_explain'");
    execute(&mut s, "SET auto_explain.log_min_duration = 0");
    execute(&mut s, "SET auto_explain.log_level = 'notice'");

    // Text format.
    let out = s.simple_query("SELECT * FROM ae_items WHERE id = 2").expect("select");
    let ae_notices: Vec<_> = out[0]
        .notices
        .iter()
        .filter(|n| n.severity == Severity::Notice && n.message.contains("plan:"))
        .collect();
    assert_eq!(ae_notices.len(), 1, "expected 1 auto_explain notice, got {:?}", out[0].notices);
    let msg = &ae_notices[0].message;
    assert!(msg.starts_with("duration: "), "unexpected header: {msg}");
    assert!(msg.contains("Query Text: SELECT * FROM ae_items WHERE id = 2"), "missing query text: {msg}");
    assert!(msg.contains("ae_items"), "missing table name in plan: {msg}");

    // JSON format + ANALYZE.
    execute(&mut s, "SET auto_explain.log_format = 'json'");
    execute(&mut s, "SET auto_explain.log_analyze = on");
    let out = s.simple_query("SELECT count(*) FROM ae_items").expect("count");
    let json_notice = out[0]
        .notices
        .iter()
        .find(|n| n.severity == Severity::Notice && n.message.contains("plan:"))
        .expect("expected json auto_explain notice");
    let jmsg = &json_notice.message;
    assert!(jmsg.contains("\"Query Text\":"), "missing Query Text in JSON plan: {jmsg}");
    assert!(jmsg.contains("\"Plan\":"), "missing Plan object in JSON plan: {jmsg}");
    assert!(jmsg.contains("\"Actual Rows\":"), "missing Actual Rows with log_analyze=on: {jmsg}");

    // log_analyze = on on DML must execute INSERT exactly once!
    execute(&mut s, "INSERT INTO ae_items VALUES (4, 'd')");
    let cnt = rows(&mut s, "SELECT count(*) FROM ae_items");
    assert_eq!(cnt, [[Datum::Int8(4)]], "DML must run exactly once with auto_explain.log_analyze=on");

    // sample_rate = 0 suppresses logging.
    execute(&mut s, "SET auto_explain.sample_rate = 0");
    let out = s.simple_query("SELECT 1").expect("select suppressed");
    assert!(out[0].notices.is_empty(), "sample_rate=0 should suppress notices: {:?}", out[0].notices);

    // RESET restores defaults.
    execute(&mut s, "RESET auto_explain.log_min_duration");
    execute(&mut s, "RESET auto_explain.log_format");
    execute(&mut s, "RESET auto_explain.log_analyze");
    assert_eq!(rows(&mut s, "SHOW auto_explain.log_min_duration"), [[Datum::Text("-1".into())]]);
    assert_eq!(rows(&mut s, "SHOW auto_explain.log_format"), [[Datum::Text("text".into())]]);
    assert_eq!(rows(&mut s, "SHOW auto_explain.log_analyze"), [[Datum::Text("off".into())]]);
}

#[test]
fn auto_explain_invalid_guc_values_and_permissions() {
    let (_db, mut s) = open_main();
    execute(&mut s, "LOAD 'auto_explain'");

    let err = s.simple_query("SET auto_explain.log_format = 'bogus'").expect_err("invalid format");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.hint.as_deref(), Some("Available values: text, xml, json, yaml."));

    let err = s.simple_query("SET auto_explain.sample_rate = 1.5").expect_err("invalid sample_rate");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.contains("outside the valid range"), "unexpected msg: {}", err.message);

    let err = s.simple_query("SET auto_explain.log_min_duration = -2").expect_err("invalid min_duration");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.contains("outside the valid range"), "unexpected msg: {}", err.message);

    let err = s.simple_query("SET auto_explain.log_level = 'severe'").expect_err("invalid log_level");
    assert_eq!(err.sqlstate.code(), "22023");

    let err = s.simple_query("SET auto_explain.no_such_guc = 1").expect_err("reserved prefix");
    assert_eq!(err.sqlstate.code(), "42602");

    // Non-superuser cannot LOAD or modify auto_explain GUCs.
    execute(&mut s, "CREATE ROLE ae_user");
    execute(&mut s, "SET ROLE ae_user");
    assert_fails(&mut s, "LOAD 'auto_explain'", "42501", "access to library \"auto_explain\" is not allowed");
    assert_fails(
        &mut s,
        "SET auto_explain.log_min_duration = 0",
        "42501",
        "permission denied to set parameter \"auto_explain.log_min_duration\"",
    );

    let db = Database::in_memory().expect("in-memory");
    let mut s2 = db.session("main", Default::default()).expect("session");
    execute(&mut s2, "SET auto_explain.log_format = 'yaml'");
    execute(&mut s2, "LOAD 'auto_explain'");
    assert_eq!(rows(&mut s2, "SHOW auto_explain.log_format"), [[Datum::Text("yaml".into())]]);
}
