//! `pgarbor import` (lease CLI-28): run a SQL script / dump into a branch.
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use pgarbor::{SessionOptions, StatementResult};

use crate::cli::ImportArgs;
use crate::cmd::{shell_meta::ShellSettings, shell_send};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::display::Display;
use crate::exit::Exit;
use crate::open::{self, OpenSpec};
use crate::paths;
use crate::reports::{ImportReport, ScriptErrorJson};
use crate::sql_script::{ItemKind, RestrictedMode, ScriptItem, ScriptSplitter};

pub fn run(ctx: &mut Ctx, args: &ImportArgs) -> CliResult<Exit> {
    if args.single_transaction && args.continue_on_error {
        return Err(CliError::usage("--single-transaction and --continue-on-error cannot be used together"));
    }
    let target = paths::resolve_target(None, &args.target)?;
    // Open the input before the database so a bad input path never creates a database file.
    let input: Box<dyn BufRead> = if args.input == Path::new("-") {
        Box::new(BufReader::new(std::io::stdin()))
    } else {
        let file = File::open(&args.input).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                CliError::not_found(format!("input file \"{}\" does not exist", args.input.display()))
            } else { CliError::io("cannot read import input", &e) }
        })?;
        Box::new(BufReader::new(file))
    };

    let mut spec = OpenSpec::existing();
    spec.create = args.create;
    spec.initial_branch = target.branch.clone().or_else(|| target.env_branch.clone()).unwrap_or_else(|| "main".to_string());
    let db = open::open_database(&target.db_path, &spec)?;
    let branch = match paths::bind_branch(&db, &target) {
        Ok(branch) => branch,
        Err(error) => { let _ = db.close(); return Err(error); }
    };
    let mut session = match db.session(&branch, SessionOptions {
        application_name: "pgarbor import".to_string(),
        ..SessionOptions::default()
    }) {
        Ok(session) => session,
        Err(error) => { let _ = db.close(); return Err(CliError::from(error)); }
    };

    let result = import_items(ctx, args, &mut session, &branch, input);
    session.close();
    let close_result = db.close().map_err(CliError::from);
    match (result, close_result) {
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
        (Ok(exit), Ok(())) => {
            if exit.code() == 0 { ctx.hint(&crate::next_steps::next_after_import(&target.db_path.display().to_string(), &branch)); }
            Ok(exit)
        }
    }
}

/// The progress line of a running import (terminal only, see `Ctx::progress`).
fn import_progress(statements: u64, rows: u64) -> String {
    format!("importing: {}, {} copied", plural(statements, "statement"), plural(rows, "row"))
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 { format!("{n} {word}") } else { format!("{n} {word}s") }
}

fn import_items(ctx: &mut Ctx, args: &ImportArgs, session: &mut pgarbor::Session, branch: &str,
                input: Box<dyn BufRead>) -> CliResult<Exit> {
    let mut splitter = ScriptSplitter::new();
    let mut statements_run = 0u64;
    let mut copy_rows = 0u64;
    let mut errors = Vec::new();
    let mut failed = false;
    let mut committed = false;
    if args.single_transaction {
        let out = session.simple_query_raw("BEGIN");
        if let Some(e) = out.error { return Err(CliError::from(e)); }
    }

    let mut script_controls_transaction = false;
    let mut restricted = RestrictedMode::default();
    let mut send_settings = ShellSettings { display: Display::plain(), ..ShellSettings::default() };
    if !args.continue_on_error {
        send_settings.variables.insert("ON_ERROR_STOP".into(), "on".into());
    }
    let mut process = |item: ScriptItem, session: &mut pgarbor::Session, ctx: &mut Ctx,
                       statements_run: &mut u64, copy_rows: &mut u64, errors: &mut Vec<ScriptErrorJson>,
                       failed: &mut bool| -> CliResult<bool> {
        match item.kind {
            ItemKind::Meta => {
                match restricted.command(&item.text) {
                    Ok(true) => Ok(true),
                    Ok(false) => {
                        if !matches!(item.text.trim(), "\\connect" | "\\c") {
                            ctx.info(&format!("ignoring psql meta-command {}", item.text));
                        }
                        Ok(true)
                    }
                    Err(message) => {
                        if !ctx.json { let _ = writeln!(ctx.err, "{message}"); }
                        errors.push(ScriptErrorJson { statement: item.index, line: item.line,
                            sqlstate: pgarbor::SqlState::SYNTAX_ERROR.code().to_string(), message, context: None });
                        *failed = true;
                        Ok(args.continue_on_error)
                    }
                }
            }
            ItemKind::Sent { ref command } if command.trim() != "\\g" => {
                if let Err(message) = restricted.command(command) {
                    if !ctx.json { let _ = writeln!(ctx.err, "{message}"); }
                    errors.push(ScriptErrorJson { statement: item.index, line: item.line,
                        sqlstate: pgarbor::SqlState::SYNTAX_ERROR.code().to_string(), message, context: None });
                    *failed = true;
                    return Ok(args.continue_on_error);
                }
                if ctx.json {
                    return Err(CliError::usage(format!("{command} cannot be used with --json")));
                }
                let prev_failed = ctx.failed;
                ctx.failed = false;
                let command_text = command.clone();
                let sent_res = shell_send::run_sent(ctx, session, &mut send_settings, branch, &item, &command_text);
                let item_failed = ctx.failed || sent_res.is_err();
                ctx.failed = prev_failed;
                sent_res?;
                if (session.txn_status().byte() == b'I') == args.single_transaction {
                    script_controls_transaction = true;
                }
                if item_failed {
                    errors.push(ScriptErrorJson { statement: item.index, line: item.line,
                        sqlstate: pgarbor::SqlState::SYNTAX_ERROR.code().to_string(),
                        message: format!("{command_text} failed"), context: None });
                    *failed = true;
                    Ok(args.continue_on_error)
                } else {
                    *statements_run += 1;
                    Ok(true)
                }
            }
            ItemKind::CopyFromStdin { .. } | ItemKind::Statement | ItemKind::Sent { .. } => {
                let query_text = crate::sql_script::sent_query_text(&item.text);
                if !query_text.is_empty() {
                    send_settings.previous_query = Some(query_text);
                }
                let copy = crate::copy_io::install(session, &item);
                let out = session.simple_query_raw(&item.text);
                session.set_copy_channel(None);
                let copied = copy.take();
                // With `--json` stdout holds the report, so COPY data goes to stderr.
                let sink = if ctx.json { &mut ctx.err } else { &mut ctx.out };
                sink.write_all(&copied).map_err(|e| CliError::io("could not write COPY data", &e))?;
                // Explicit transaction boundaries invalidate a count of durable statements.
                if (out.status.byte() == b'I') == args.single_transaction {
                    script_controls_transaction = true;
                }
                if let Some(e) = out.error {
                    errors.push(ScriptErrorJson { statement: item.index, line: item.line,
                        sqlstate: e.sqlstate.code().to_string(), message: e.message.clone(), context: e.context.clone() });
                    if !ctx.json { crate::render::print_error_in(ctx, session, &item.text, &e)?; }
                    *failed = true;
                    Ok(args.continue_on_error)
                } else {
                    *statements_run += 1;
                    for result in out.statements {
                        if let StatementResult::Command { tag } = result.result
                            && let Some(n) = tag.strip_prefix("COPY ").and_then(|s| s.parse::<u64>().ok()) { *copy_rows += n; }
                    }
                    Ok(true)
                }
            }
        }
    };

    let mut line = String::new();
    let mut stop = false;
    let mut reader = input;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| CliError::io("cannot read import input", &e))?;
        if n == 0 { break; }
        let items = splitter.push_line(&line)?;
        for item in items {
            if !process(item, &mut *session, ctx, &mut statements_run, &mut copy_rows, &mut errors, &mut failed)? { stop = true; break; }
            ctx.progress(|| import_progress(statements_run, copy_rows));
        }
        if stop { break; }
    }
    if !stop {
        for item in splitter.finish()? {
            if !process(item, &mut *session, ctx, &mut statements_run, &mut copy_rows, &mut errors, &mut failed)? { stop = true; break; }
            ctx.progress(|| import_progress(statements_run, copy_rows));
        }
    }
    ctx.progress_clear();
    let mut rollback_failed = false;
    if args.single_transaction {
        if !failed && !stop {
            let out = session.simple_query_raw("COMMIT");
            committed = out.error.is_none();
            if let Some(e) = out.error {
                errors.push(ScriptErrorJson { statement: statements_run + 1, line: 1,
                    sqlstate: e.sqlstate.code().to_string(), message: e.message.clone(), context: e.context.clone() });
                failed = true;
            }
        }
        if (failed || stop)
            && let Some(e) = session.simple_query_raw("ROLLBACK").error {
                rollback_failed = true;
                errors.push(ScriptErrorJson { statement: statements_run + 1, line: 1,
                    sqlstate: e.sqlstate.code().to_string(), message: e.message.clone(), context: e.context.clone() });
            }
    } else { committed = !failed; }
    if ctx.json {
        ctx.emit_json(&ImportReport { branch: branch.to_string(), statements_run, copy_rows, errors, committed })?;
    } else if failed {
        let summary = if rollback_failed {
            format!("import failed: rollback failed on branch \"{branch}\". Check its contents before retrying.")
        } else if script_controls_transaction {
            format!("import failed: {} completed on branch \"{branch}\". Check the script's transaction boundaries and saved data before retrying.",
                    plural(statements_run, "statement"))
        } else if args.single_transaction {
            format!("import failed: rolled back, no statements were applied to branch \"{branch}\"")
        } else {
            format!("import failed: {} applied to branch \"{branch}\", {} failed; \
                     check saved data before retrying. Use --single-transaction for atomic imports",
                    plural(statements_run, "statement"), errors.len())
        };
        let _ = writeln!(ctx.err, "{summary}");
        let _ = ctx.err.flush();
    } else if !ctx.quiet {
        ctx.out_line(&format!("imported {}, {} copied into branch \"{branch}\"",
                              plural(statements_run, "statement"), plural(copy_rows, "row")));
    }
    Ok(if failed { Exit::FAILURE } else { Exit::OK })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::TargetFlags;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    #[test]
    fn dispatches_non_plain_g_commands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = pgarbor::Database::create(dir.path().join("import.pga"), pgarbor::OpenOptions::default()).expect("db");
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let args = ImportArgs { target: TargetFlags::default(), input: Path::new("-").to_path_buf(), create: false, single_transaction: false, continue_on_error: false };
        let script = "SELECT 1 AS a, 2 AS b \\gx\nSELECT 1 AS a, 2 AS b \\g (format=csv)\nSELECT 1 AS a \\gdesc\n";
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = import_items(&mut ctx, &args, &mut session, "main", Box::new(Cursor::new(script.as_bytes()))).expect("import_items");
        let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock")).into_owned();
        let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned();
        assert_eq!(exit, Exit::OK, "stderr: {stderr}");
        assert!(stdout.contains("-[ RECORD 1 ]"), "expected expanded output: {stdout}");
        assert!(stdout.contains("a,b\n1,2\n"), "expected csv output: {stdout}");
        assert!(stdout.contains("Column") && stdout.contains("integer"), "expected gdesc output: {stdout}");
        assert!(stdout.contains("imported 3 statements"), "expected count: {stdout}");

        // Continue-on-error keeps running after a bad \g option.
        let coe = ImportArgs { target: TargetFlags::default(), input: Path::new("-").to_path_buf(), create: false, single_transaction: false, continue_on_error: true };
        let bad_script = "SELECT 1 \\g (bogus=1)\nSELECT 2 AS ok \\g (format=csv)\n";
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = import_items(&mut ctx, &coe, &mut session, "main", Box::new(Cursor::new(bad_script.as_bytes()))).expect("import_items");
        let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock")).into_owned();
        let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned();
        assert_eq!(exit, Exit::FAILURE);
        assert!(stderr.contains("unknown option: bogus"), "stderr: {stderr}");
        assert!(stdout.contains("ok\n2\n"), "expected second query to run: {stdout}");

        // \crosstabview pivots 3-column results and reports PG 18.7 diagnostics on invalid ones.
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = import_items(&mut ctx, &args, &mut session, "main", Box::new(Cursor::new("VALUES ('r1','c1',1),('r2','c2',2) \\crosstabview\n".as_bytes()))).expect("crosstabview ok");
        let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock")).into_owned();
        let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned();
        assert_eq!(exit, Exit::OK, "stderr: {stderr}");
        assert!(stdout.contains("c1") && stdout.contains("c2"), "stdout: {stdout}");

        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let exit = import_items(&mut ctx, &args, &mut session, "main", Box::new(Cursor::new("SELECT 1 \\crosstabview\n".as_bytes()))).expect("crosstabview diag");
        let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned();
        assert_eq!(exit, Exit::FAILURE);
        assert!(stderr.contains("\\crosstabview: query must return at least three columns"), "stderr: {stderr}");

        session.close();
        db.close().expect("close");
    }
}
