//! Unit tests for `shell`.
use super::*;

#[test]
fn on_error_stop_reads_psql_booleans() {
    // psql: `\set ON_ERROR_STOP f` turns it off; `\set ON_ERROR_STOP x` is refused.
    let mut settings = ShellSettings::default();
    settings.variables.insert("ON_ERROR_STOP".into(), "f".into());
    assert!(!stops_on_error(&settings));
    settings.variables.insert("ON_ERROR_STOP".into(), "on".into());
    assert!(stops_on_error(&settings));
}

#[test]
fn merge_interactive_defaults_preserves_explicit_cli_flags() {
    use clap::{CommandFactory, FromArgMatches};
    let matches = crate::cli::Cli::command()
        .try_get_matches_from(["pgarbor", "shell", "-P", "null=<N>", "-x", "--set", "ON_ERROR_STOP=1"])
        .expect("parse args");
    let cli = crate::cli::Cli::from_arg_matches(&matches).expect("convert args");
    let crate::cli::Command::Shell(args) = cli.command else { unreachable!("shell") };
    let mut settings = shell_options::settings_for(&args, false).expect("settings");
    let cfg = Config { null: "CFG".into(), timing: true, expanded: false, ..Config::default() };
    merge_interactive_defaults(&cfg, &args, &mut settings);
    assert!(settings.interactive);
    assert!(settings.timing);
    assert_eq!(settings.display.style.null, "<N>");
    assert_eq!(settings.display.style.expanded, crate::table::Expanded::On);
    assert_eq!(settings.variables.get("ON_ERROR_STOP").map(String::as_str), Some("1"));
}

#[test]
fn timing_lines_are_psqls() {
    assert_eq!(timing_line(0.5), "Time: 0.500 ms");
    assert_eq!(timing_line(61_234.0), "Time: 61234.000 ms (01:01.234)");
    assert_eq!(timing_line(3_600_000.0), "Time: 3600000.000 ms (01:00:00.000)");
    assert_eq!(timing_line(90_000_000.0), "Time: 90000000.000 ms (1 d 01:00:00.000)");
}

#[test]
fn prompt_formats_primary_states() {
    assert_eq!(prompt(SplitState::Empty, "postgres", "main", TxnStatus::Idle, true), "postgres[main]=# ");
    assert_eq!(prompt(SplitState::Empty, "postgres", "main", TxnStatus::InTransaction, true), "postgres[main]*=# ");
    assert_eq!(prompt(SplitState::Empty, "postgres", "main", TxnStatus::Failed, false), "postgres[main]!=> ");
    assert_eq!(prompt(SplitState::InStatement, "db", "b", TxnStatus::Idle, true), "db[b]-# ");
    assert_eq!(prompt(SplitState::InSingleQuote, "db", "b", TxnStatus::Idle, true), "db[b]...'# ");
    assert_eq!(prompt(SplitState::InDoubleQuote, "db", "b", TxnStatus::Idle, true), "db[b]...'# ");
    assert_eq!(prompt(SplitState::InDollarQuote("tag".into()), "db", "b", TxnStatus::Idle, true), "db[b]...$# ");
    assert_eq!(prompt(SplitState::InBlockComment(1), "db", "b", TxnStatus::Idle, true), "db[b]...*# ");
    assert_eq!(prompt(SplitState::InParen(1), "db", "b", TxnStatus::Idle, true), "db[b]...(# ");
}

#[test]
fn styled_prompt_colors_only_the_transaction_marker() {
    let plain = prompt_styled(SplitState::Empty, "postgres", "main", TxnStatus::InTransaction, true, false);
    assert_eq!(plain, prompt(SplitState::Empty, "postgres", "main", TxnStatus::InTransaction, true));
    let styled = prompt_styled(SplitState::Empty, "postgres", "main", TxnStatus::InTransaction, true, true);
    assert_eq!(styled, "postgres[main]\x1b[33m*\x1b[0m=# ");
    let failed = prompt_styled(SplitState::Empty, "postgres", "main", TxnStatus::Failed, false, true);
    assert_eq!(failed, "postgres[main]\x1b[1;31m!\x1b[0m=> ");
    let idle = prompt_styled(SplitState::Empty, "postgres", "main", TxnStatus::Idle, true, true);
    assert_eq!(idle, "postgres[main]=# ");
}

#[test]
fn history_keeps_commands_and_drops_copy_data() {
    let mut splitter = ScriptSplitter::new();
    let mut entry = String::new();
    let mut history = Vec::new();
    for line in ["copy t\n", "from stdin;\n", "secret\n", "\\.\n", "select\n", "1;\n"] {
        let before = splitter.state();
        splitter.push_line(line).expect("valid script");
        history.extend(history_entry(&mut entry, line, &before, &splitter.state()));
    }
    assert_eq!(history, ["copy t\nfrom stdin;", "select\n1;"]);
}

#[test]
fn close_runs_even_when_loop_fails_and_loop_error_wins() {
    let mut closed = false;
    let result = close_after(Err(CliError::failure("stdin went away")), || { closed = true; Err(CliError::new(Exit::CORRUPT, "close failed")) });
    assert!(closed, "session/database close must run when the loop returns an error");
    let error = result.err();
    assert_eq!(error.as_ref().map(|e| e.exit), Some(Exit::FAILURE));
    assert_eq!(error.map(|e| e.message), Some("stdin went away".to_string()));
}

#[test]
fn close_error_is_reported_after_successful_loop() {
    let mut closed = false;
    let result = close_after(Ok(Exit::OK), || { closed = true; Err(CliError::new(Exit::CORRUPT, "close failed")) });
    assert!(closed);
    assert_eq!(result.err().map(|e| e.exit), Some(Exit::CORRUPT));
    let mut closed = false;
    let result = close_after(Ok(Exit::FAILURE), || { closed = true; Ok(()) });
    assert!(closed);
    assert_eq!(result.ok(), Some(Exit::FAILURE));
}

#[cfg(test)]
mod interrupt_tests {
    use super::*;

    // What Ctrl-C at the prompt does: the handler sets the flag and the statement is cancelled.
    #[test]
    fn an_interrupt_cancels_the_statement_and_the_session_goes_on() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("i.pga");
        let db = pgarbor::Database::create(&path, pgarbor::OpenOptions::default()).expect("create");
        let mut session = db.session("main", SessionOptions::default()).expect("session");
        let out = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(500));
                crate::signals::request_shutdown();
            });
            query_until_interrupted(&mut session, "select pg_sleep(30)")
        });
        assert_eq!(out.error.map(|e| e.into_inner().message), Some("canceling statement due to user request".to_string()));
        assert!(session.simple_query_raw("select 1").error.is_none());
        session.close();
        db.close().expect("close");
    }
}
