use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use clap::{CommandFactory, FromArgMatches};
use pgarbor::{Database, SessionOptions};

use super::*;
use crate::cli::{Cli, Command};
use crate::cmd::{shell, shell_log, shell_meta};
use crate::ctx::Ctx;
use crate::table::Format;

#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn parse_shell_args(argv: &[&str]) -> crate::cli::ShellArgs {
    let matches = Cli::command().try_get_matches_from(argv).expect("flags parse");
    let cli = Cli::from_arg_matches(&matches).expect("matches convert");
    match cli.command {
        Command::Shell(args) => args,
        _ => panic!("expected shell command"),
    }
}

fn make_temp_path(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("pgarbor-wave71-{}-{nanos}-{name}", std::process::id()))
}

#[test]
fn cli29_html_record_sep_echo_hidden_and_single_line_flags_apply_in_order() {
    let args = parse_shell_args(&[
        "pgarbor", "shell", "-A", "--csv", "-H", "-t", "-x", "-P", "border=2", "-F", ";", "-R", "REC", "-E", "-S",
    ]);
    let settings = settings_for(&args, false).expect("settings apply");
    assert_eq!(settings.display.style.format, Format::Html);
    assert!(settings.display.style.tuples_only);
    assert_eq!(settings.display.style.expanded, crate::table::Expanded::On);
    assert_eq!(settings.display.style.border, 2);
    assert_eq!(settings.display.style.field_sep, Separator { text: ";".into(), zero: false });
    assert_eq!(settings.display.style.record_sep, Separator { text: "REC".into(), zero: false });
    assert!(settings.echo_hidden);
    assert!(settings.single_line);

    let zero_args = parse_shell_args(&["pgarbor", "shell", "-R", "REC", "-0", "-z", "-P", "format=aligned"]);
    let zero_settings = settings_for(&zero_args, false).expect("zero settings apply");
    assert_eq!(zero_settings.display.style.format, Format::Aligned);
    assert_eq!(zero_settings.display.style.field_sep, Separator { text: String::new(), zero: true });
    assert_eq!(zero_settings.display.style.record_sep, Separator { text: String::new(), zero: true });
}

#[test]
fn echo_hidden_variable_overrides_flag_and_prints_pg18_banner() {
    let mut settings = ShellSettings::default();
    assert!(!shell_log::echo_hidden_on(&settings));

    settings.echo_hidden = true;
    assert!(shell_log::echo_hidden_on(&settings));

    settings.variables.insert("ECHO_HIDDEN".into(), "off".into());
    assert!(!shell_log::echo_hidden_on(&settings));

    settings.variables.insert("ECHO_HIDDEN".into(), "on".into());
    assert!(shell_log::echo_hidden_on(&settings));

    let db = Database::in_memory().expect("db");
    let mut session = db.connect(None, SessionOptions::default()).expect("session");
    session.simple_query_raw("CREATE TABLE wave71_t (id int)");

    let out = SharedBuf::default();
    let err = SharedBuf::default();
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err));
    shell_meta::run_meta(&mut ctx, &mut session, &mut settings, "main", "\\dt wave71_t").expect("run \\dt");
    let printed = out.text();
    assert!(printed.starts_with("/******** QUERY *********/\nSELECT "), "got: {printed}");
    assert!(printed.contains("\n/************************/\n\n"), "got: {printed}");
    assert!(printed.contains("wave71_t"), "got: {printed}");

    let out2 = SharedBuf::default();
    let err2 = SharedBuf::default();
    let mut ctx2 = Ctx::with_sinks(false, Box::new(out2.clone()), Box::new(err2));
    shell_meta::run_meta(&mut ctx2, &mut session, &mut settings, "main", "\\d wave71_t").expect("run \\d");
    let desc = out2.text();
    assert!(desc.starts_with("/******** QUERY *********/\nSELECT "), "got: {desc}");
    assert!(desc.contains("\n/************************/\n\n"), "got: {desc}");
}

#[test]
fn echo_hidden_covers_describe_verbose_internal_queries() {
    let db = Database::in_memory().expect("db");
    let mut session = db.connect(None, SessionOptions::default()).expect("session");
    session.simple_query_raw("CREATE TABLE wave71_v (id int NOT NULL)");

    let mut settings = ShellSettings { echo_hidden: true, ..ShellSettings::default() };
    let out = SharedBuf::default();
    let err = SharedBuf::default();
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err));
    shell_meta::run_meta(&mut ctx, &mut session, &mut settings, "main", "\\d+ wave71_v").expect("run \\d+");
    let text = out.text();
    assert!(text.contains("pg_catalog.pg_constraint"), "verbose query banner missing: {text}");
    assert!(text.contains("/******** QUERY *********/\n"), "banner missing: {text}");
    assert!(text.contains("\n/************************/\n\n"), "banner end missing: {text}");
}

#[test]
fn session_log_appends_pg18_banner_and_output_and_reports_unwritable_path() {
    let bad_path = make_temp_path("missing-dir").join("shell.log");
    let err = shell_log::SessionLog::open(&bad_path).expect_err("unwritable path must fail");
    assert!(err.message.contains("could not open log file"), "unexpected message: {}", err.message);

    let log_path = make_temp_path("session.log");
    let db = Database::in_memory().expect("db");
    let mut session = db.connect(None, SessionOptions::default()).expect("session");

    let args = parse_shell_args(&["pgarbor", "shell", "-L", log_path.to_str().expect("utf8 path")]);
    let mut settings = settings_for(&args, false).expect("settings");
    let out = SharedBuf::default();
    let err = SharedBuf::default();
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err));
    shell_log::init_ctx(&mut ctx, &args, &settings).expect("open log");

    let item = crate::sql_script::ScriptItem {
        kind: crate::sql_script::ItemKind::Statement,
        text: "SELECT 42 AS answer".into(),
        line: 1,
        index: 1,
    };
    shell::print_query(&mut ctx, &mut session, &mut settings, &item, "SELECT 42 AS answer;", true).expect("query 1");

    // Reopen in append mode and run a second query.
    let out2 = SharedBuf::default();
    let err2 = SharedBuf::default();
    let mut ctx2 = Ctx::with_sinks(false, Box::new(out2.clone()), Box::new(err2));
    shell_log::init_ctx(&mut ctx2, &args, &settings).expect("reopen log");
    shell::print_query(&mut ctx2, &mut session, &mut settings, &item, "SELECT 7 AS n;", true).expect("query 2");

    let logged = std::fs::read_to_string(&log_path).expect("read log");
    let _ = std::fs::remove_file(&log_path);

    let expected_first = format!("{}{}", shell_log::format_query_banner("SELECT 42 AS answer;"), out.text());
    let expected_second = format!("{}{}", shell_log::format_query_banner("SELECT 7 AS n;"), out2.text());
    assert_eq!(logged, format!("{expected_first}{expected_second}"));
}

#[test]
fn single_line_mode_runs_statements_without_semicolons_through_shell_loop() {
    let db = Database::in_memory().expect("db");
    let mut session = db.connect(None, SessionOptions::default()).expect("session");
    let args = parse_shell_args(&["pgarbor", "shell", "-S", "-t", "-A"]);
    let mut settings = settings_for(&args, false).expect("settings");
    let out = SharedBuf::default();
    let err = SharedBuf::default();
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err));
    let flow = shell::run_lines(&mut ctx, &mut session, &mut settings, "main", "SELECT 11\nSELECT 22\n", None).expect("run");
    assert_eq!(flow, shell::Flow::Done);
    assert_eq!(out.text(), "11\n22\n");
}
