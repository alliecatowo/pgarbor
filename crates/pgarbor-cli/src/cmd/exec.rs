//! `pgarbor exec` (lease CLI-10): run SQL non-interactively over the embedded engine.
//!
//! SQL input, execution, rendering and exit behavior are specified by this module's contract.
use std::io::Write as _;
use std::io::{IsTerminal, Read};
use std::path::Path;

use pgarbor::{PgError, Session, SessionOptions, SqlState};

use crate::cli::{ExecArgs, FormatArg};
use crate::cmd::{shell_meta::ShellSettings, shell_send, shell_tools};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::display::Display;
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths::{bind_branch, resolve_target};
use crate::reports::{ErrorJson, ExecReport, ExecStatementJson};
use crate::sql_script::{split_script, ItemKind, RestrictedMode};

pub fn run(ctx: &mut Ctx, args: &ExecArgs) -> CliResult<Exit> {
    if args.command.is_some() && args.script.is_some() {
        return Err(CliError::usage("-c and -f cannot be used together"));
    }
    if args.single_transaction && args.continue_on_error {
        return Err(CliError::usage("--single-transaction and --continue-on-error cannot be used together"));
    }

    let sql = if let Some(command) = &args.command {
        command.clone()
    } else if let Some(path) = &args.script {
        read_input(path.as_path())?
    } else if std::io::stdin().is_terminal() {
        return Err(CliError::usage("no SQL given: use -c, -f or pipe SQL on stdin"));
    } else {
        read_stdin()?
    };

    // psql -c sends a query string as one query: its statements run in one implicit transaction.
    // --continue-on-error asks for the statements one by one, so the string is split as before.
    let items = if (args.command.is_some() || args.command_stdin) && !args.continue_on_error && !sql.trim_start().starts_with('\\') {
        vec![crate::sql_script::ScriptItem { kind: crate::sql_script::ItemKind::Statement, text: sql.clone(), line: 1, index: 1 }]
    } else {
        split_script(&sql)?
    };
    let interval = match args.watch {
        Some(seconds) => Some(shell_tools::watch_interval(seconds).map_err(CliError::usage)?),
        None => None,
    };
    let target = resolve_target(args.file.as_deref(), &args.target)?;
    let db = open_database(&target.db_path, &OpenSpec { read_only: args.read_only, ..OpenSpec::existing() })?;
    let branch = match bind_branch(&db, &target) {
        Ok(branch) => branch,
        Err(error) => { let _ = db.close(); return Err(error); }
    };
    let mut session = match db.session(
        &branch,
        SessionOptions { user: args.user.clone(), database: args.database.clone(), application_name: "pgarbor exec".into(), ..SessionOptions::default() },
    ) {
        Ok(session) => session,
        Err(error) => {
            let error = crate::paths::terminal_branch_hint(&db, CliError::from(error));
            let _ = db.close();
            return Err(error);
        }
    };

    let result = match interval {
        None => execute_items(ctx, args, &mut session, &branch, &items),
        Some(interval) => watch_items(ctx, args, &mut session, &branch, &items, interval),
    };
    session.close();
    let close_result = db.close().map_err(CliError::from);
    match (result, close_result) {
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
        (Ok(exit), Ok(())) => Ok(exit),
    }
}

fn read_input(path: &Path) -> CliResult<String> {
    if path == Path::new("-") { return read_stdin(); }
    std::fs::read_to_string(path).map_err(|e| CliError::io(&format!("could not read {}", path.display()), &e))
}

fn read_stdin() -> CliResult<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).map_err(|e| CliError::io("could not read stdin", &e))?;
    Ok(text)
}

/// `--watch`: run the items again every interval until Ctrl-C. A failed run does not stop it; the
/// exit status is that of the last run.
fn watch_items(ctx: &mut Ctx, args: &ExecArgs, session: &mut Session, branch: &str, items: &[crate::sql_script::ScriptItem], interval: std::time::Duration) -> CliResult<Exit> {
    let mut last = Exit::OK;
    shell_tools::watch_loop(ctx, interval, |ctx| {
        last = execute_items(ctx, args, session, branch, items)?;
        Ok(false)
    })?;
    Ok(last)
}

fn execute_items(ctx: &mut Ctx, args: &ExecArgs, session: &mut Session, branch: &str, items: &[crate::sql_script::ScriptItem]) -> CliResult<Exit> {
    if args.single_transaction {
        let begin = session.simple_query_raw("BEGIN");
        if let Some(error) = begin.error { return Err(CliError::from(error)); }
    }
    let mut report = ExecReport { branch: branch.to_string(), statements: Vec::new(), ok: true };
    let mut failed = false;
    let mut restricted = RestrictedMode::default();
    let mut send_settings = ShellSettings {
        display: Display::plain(),
        format: (args.format != FormatArg::Table).then_some(args.format),
        ..ShellSettings::default()
    };
    if !args.continue_on_error {
        send_settings.variables.insert("ON_ERROR_STOP".into(), "on".into());
    }
    for item in items {
        match &item.kind {
            ItemKind::Meta => match restricted.command(&item.text) {
                Ok(true) => {}
                Ok(false) => ctx.info(&format!("ignoring psql meta-command {}", item.text.trim())),
                Err(message) => {
                    failed = true;
                    if ctx.json {
                        let error = PgError::new(SqlState::SYNTAX_ERROR, message);
                        report.statements.push(ExecStatementJson {
                            index: report.statements.len() + 1,
                            sql: item.text.clone(), tag: None, earlier: Vec::new(), columns: None, rows: None, notices: Vec::new(), copy_data: None,
                            error: Some(ErrorJson::from(&error)),
                        });
                    } else { let _ = writeln!(ctx.err, "{message}"); }
                    if !args.continue_on_error { break; }
                }
            },
            ItemKind::Sent { command } if command.trim() != "\\g" => {
                if let Err(message) = restricted.command(command) {
                    failed = true;
                    if ctx.json {
                        let error = PgError::new(SqlState::SYNTAX_ERROR, message);
                        report.statements.push(ExecStatementJson {
                            index: report.statements.len() + 1,
                            sql: item.text.clone(), tag: None, earlier: Vec::new(), columns: None, rows: None, notices: Vec::new(), copy_data: None,
                            error: Some(ErrorJson::from(&error)),
                        });
                    } else { let _ = writeln!(ctx.err, "{message}"); }
                    if !args.continue_on_error { break; }
                    continue;
                }
                if ctx.json {
                    return Err(CliError::usage(format!("{command} cannot be used with --json")));
                }
                let prev_failed = ctx.failed;
                ctx.failed = false;
                let sent_res = shell_send::run_sent(ctx, session, &mut send_settings, branch, item, command);
                let item_failed = ctx.failed || sent_res.is_err();
                ctx.failed = prev_failed;
                sent_res?;
                if item_failed {
                    failed = true;
                    if !args.continue_on_error { break; }
                }
            }
            ItemKind::CopyFromStdin { .. } | ItemKind::Statement | ItemKind::Sent { .. } => {
                let query_text = crate::sql_script::sent_query_text(&item.text);
                if !query_text.is_empty() {
                    send_settings.previous_query = Some(query_text);
                }
                let copy = crate::copy_io::install(session, item);
                // Under --watch the loop owns Ctrl-C, so a Ctrl-C cancels the run in progress.
                let mut output = if args.watch.is_some() {
                    crate::cmd::shell::query_until_interrupted(session, &item.text)
                } else {
                    session.simple_query_raw(&item.text)
                };
                session.set_copy_channel(None);
                if !ctx.json { crate::copy_io::hide_stdout_tags(&item.text, &mut output); }
                let copied = copy.take();
                if !ctx.json {
                    ctx.out.write_all(&copied).map_err(|e| CliError::io("could not write COPY data", &e))?;
                }
                let first = report.statements.len();
                for statement in &output.statements {
                    let index = report.statements.len() + 1;
                    if ctx.json {
                        report.statements.push(crate::render::statement_json(session, index, &item.text, Ok(statement))?);
                    } else {
                        crate::render::print_result(ctx, session, statement, args.format)?;
                    }
                }
                // The JSON report carries COPY data on the item's first COPY statement.
                if ctx.json && !copied.is_empty()
                    && let Some(entry) = report.statements[first..].iter_mut().find(|s| s.tag.as_deref().is_some_and(|t| t.starts_with("COPY"))) {
                        entry.copy_data = Some(String::from_utf8_lossy(&copied).into_owned());
                    }
                if let Some(error) = output.error {
                    failed = true;
                    // Notices raised by the failing statement before it failed come before its error (PG sends them first).
                    if ctx.json {
                        report.statements.push(ExecStatementJson {
                            index: report.statements.len() + 1,
                            sql: item.text.clone(), tag: None, earlier: Vec::new(), columns: None, rows: None,
                            notices: output.error_notices.iter().map(|n| n.message.clone()).collect(), copy_data: None,
                            error: Some(ErrorJson::from(&error)),
                        });
                    } else {
                        crate::render::print_notices(ctx, &output.error_notices);
                        crate::render::print_error_in(ctx, session, &item.text, &error)?;
                    }
                    if !args.continue_on_error { break; }
                }
            }
        }
    }
    if args.single_transaction {
        if failed {
            let _ = session.simple_query_raw("ROLLBACK");
        } else {
            let output = session.simple_query_raw("COMMIT");
            if let Some(error) = output.error {
                failed = true;
                if ctx.json {
                    report.statements.push(ExecStatementJson { index: report.statements.len() + 1, sql: "COMMIT".into(), tag: None, earlier: Vec::new(), columns: None, rows: None, notices: Vec::new(), copy_data: None, error: Some(ErrorJson::from(&error)) });
                } else { crate::render::print_error_in(ctx, session, "COMMIT", &error)?; }
            } else if !ctx.json {
                for output in &output.statements { crate::render::print_result(ctx, session, output, args.format)?; }
            }
        }
    }
    report.ok = !failed;
    if ctx.json { ctx.emit_json(&report)?; }
    Ok(if failed { Exit::FAILURE } else { Exit::OK })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::FormatArg;
    use crate::cli::TargetFlags;
    use std::io::Cursor;

    #[test]
    fn exec_command_prints_table() {
        let args = ExecArgs { command_stdin: false, file: None, target: TargetFlags::default(), user: "postgres".into(), database: "postgres".into(), command: Some("select 1".into()), script: None, continue_on_error: false, single_transaction: false, format: FormatArg::Table, read_only: false, watch: None };
        let _ = args;
    }

    #[test]
    fn rejects_command_and_script_together() {
        let args = ExecArgs { command_stdin: false, file: None, target: TargetFlags::default(), user: "postgres".into(), database: "postgres".into(), command: Some("select 1".into()), script: Some("input.sql".into()), continue_on_error: false, single_transaction: false, format: FormatArg::Table, read_only: false, watch: None };
        let mut ctx = Ctx::with_sinks(false, Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Cursor::new(Vec::<u8>::new())));
        let error = run(&mut ctx, &args).err();
        assert!(error.map(|e| e.exit == Exit::USAGE).unwrap_or(false));
    }

    #[test]
    fn rejects_single_transaction_with_continue_on_error() {
        let args = ExecArgs { command_stdin: false, file: None, target: TargetFlags::default(), user: "postgres".into(), database: "postgres".into(), command: Some("select 1/0; select 2".into()), script: None, continue_on_error: true, single_transaction: true, format: FormatArg::Table, read_only: false, watch: None };
        let mut ctx = Ctx::with_sinks(false, Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Cursor::new(Vec::<u8>::new())));
        let error = run(&mut ctx, &args).err();
        assert_eq!(error.as_ref().map(|e| e.exit), Some(Exit::USAGE));
        let message = error.map(|e| e.message).unwrap_or_default();
        assert!(message.contains("--single-transaction") && message.contains("--continue-on-error"), "{message}");
    }

    #[test]
    fn dispatches_non_plain_g_commands() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("lock").extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let text = |b: &Buf| String::from_utf8_lossy(&b.0.lock().expect("lock")).into_owned();

        let dir = tempfile::tempdir().expect("tempdir");
        let db = pgarbor::Database::create(dir.path().join("exec.pga"), pgarbor::OpenOptions::default()).expect("db");
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let args = ExecArgs { command_stdin: false, file: None, target: TargetFlags::default(), user: "postgres".into(), database: "postgres".into(), command: None, script: None, continue_on_error: false, single_transaction: false, format: FormatArg::Table, read_only: false, watch: None };

        let items = split_script("SELECT 1 AS a, 2 AS b \\gx\nSELECT 1 AS a, 2 AS b \\g (format=csv)\nSELECT 1 AS a \\gdesc\n").expect("split");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = execute_items(&mut ctx, &args, &mut session, "main", &items).expect("execute_items");
        assert_eq!(exit, Exit::OK, "stderr: {}", text(&err));
        let stdout = text(&out);
        assert!(stdout.contains("-[ RECORD 1 ]"), "expected expanded output: {stdout}");
        assert!(stdout.contains("a,b\n1,2\n"), "expected csv output: {stdout}");
        assert!(stdout.contains("Column") && stdout.contains("integer"), "expected gdesc output: {stdout}");

        // \crosstabview pivots 3-column results and reports PG 18.7 diagnostics on invalid ones.
        let ctv_items = split_script("VALUES ('r1','c1',1),('r2','c2',2) \\crosstabview\n").expect("split");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = execute_items(&mut ctx, &args, &mut session, "main", &ctv_items).expect("crosstabview ok");
        assert_eq!(exit, Exit::OK, "stderr: {}", text(&err));
        assert!(text(&out).contains("c1") && text(&out).contains("c2"), "stdout: {}", text(&out));

        let bad_items = split_script("SELECT 1 \\crosstabview\n").expect("split");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = execute_items(&mut ctx, &args, &mut session, "main", &bad_items).expect("crosstabview diag");
        assert_eq!(exit, Exit::FAILURE);
        assert!(text(&err).contains("\\crosstabview: query must return at least three columns"), "stderr: {}", text(&err));

        session.close();
        db.close().expect("close");
    }
}
