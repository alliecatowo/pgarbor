//! `pgarbor shell` (lease CLI-08): a small psql-like REPL over the EMBEDDED engine (no network).
//!
//! The terminal loop deliberately uses only standard input/output. See the CLI contract for the
//! prompt and command behavior.
use std::io::{BufRead, IsTerminal, Read, Write};
use std::time::Instant;

use pgarbor::{Session, SessionOptions, TxnStatus};
use pgarbor_common::PgError;

use crate::cli::ShellArgs;
use crate::line_edit;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, render, sql_script};
use rustyline::error::ReadlineError;
use crate::cmd::shell_meta::{self, MetaOutcome, ShellSettings};
use crate::sql_script::{ItemKind, ScriptItem, ScriptSplitter, SplitState};

pub fn run(ctx: &mut Ctx, args: &ShellArgs) -> CliResult<Exit> {
    if args.command.is_some() && args.script.is_some() {
        return Err(CliError::usage("cannot use -c and -f together"));
    }
    let interactive = args.command.is_none() && args.script.is_none() && std::io::stdin().is_terminal();
    if interactive && ctx.json {
        return Err(CliError::usage("--json is not supported for the interactive shell"));
    }

    let target = paths::resolve_target(args.file.as_deref(), &args.target)?;
    let spec = open::OpenSpec { read_only: args.read_only, ..open::OpenSpec::existing() };
    let db = open::open_database(&target.db_path, &spec)?;
    let branch = match paths::bind_branch(&db, &target) {
        Ok(branch) => branch,
        Err(error) => { let _ = db.close(); return Err(error); }
    };
    let mut session = match db.session(&branch, SessionOptions {
        user: args.user.clone(),
        database: args.database.clone(),
        application_name: "pgarbor shell".to_string(),
        ..SessionOptions::default()
    }) {
        Ok(session) => session,
        Err(error) => { let _ = db.close(); return Err(CliError::from(error)); }
    };

    let result = run_mode(ctx, args, &mut session, &branch, interactive);
    close_after(result, || {
        session.close();
        db.close().map_err(CliError::from)
    })
}

fn run_mode(ctx: &mut Ctx, args: &ShellArgs, session: &mut Session, branch: &str, interactive: bool) -> CliResult<Exit> {
    if let Some(sql) = &args.command {
        Ok(run_script(ctx, session, sql, crate::cli::FormatArg::Table, false))
    } else if let Some(path) = &args.script {
        Ok(match std::fs::read_to_string(path) {
            Ok(text) => run_script(ctx, session, &text, crate::cli::FormatArg::Table, false),
            Err(e) => {
                let err = CliError::io(&format!("could not read {}", path.display()), &e);
                let status = err.exit;
                err.render(ctx);
                status
            }
        })
    } else if interactive && line_edit::terminal_supports_editing() {
        edit_loop(ctx, session, &args.database, branch)
    } else if interactive {
        interactive_loop(ctx, session, &args.database, branch)
    } else {
        let mut text = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut text) {
            let err = CliError::io("could not read stdin", &e);
            let status = err.exit;
            err.render(ctx);
            return Ok(status);
        }
        Ok(run_script(ctx, session, &text, crate::cli::FormatArg::Table, false))
    }
}

/// Always run `close` after the shell body finished, even when the body failed. The body's error
/// takes precedence; a close error is reported only when the body succeeded.
fn close_after(result: CliResult<Exit>, close: impl FnOnce() -> CliResult<()>) -> CliResult<Exit> {
    let closed = close();
    match (result, closed) {
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
        (Ok(exit), Ok(())) => Ok(exit),
    }
}

fn run_script(ctx: &mut Ctx, session: &mut Session, text: &str, fmt: crate::cli::FormatArg, continue_on_error: bool) -> Exit {
    let items = match sql_script::split_script(text) {
        Ok(items) => items,
        Err(e) => { e.render(ctx); return e.exit; }
    };
    let mut failed = false;
    let mut settings = ShellSettings::default();
    for item in items {
        match item.kind {
            ItemKind::Statement | ItemKind::CopyFromStdin { .. } => {
                let started = Instant::now();
                let copy = crate::copy_io::install(session, &item);
                let out = session.simple_query_raw(&item.text);
                session.set_copy_channel(None);
                if ctx.out.write_all(&copy.take()).is_err() { return Exit::FAILURE; }
                for statement in &out.statements {
                    if let Err(e) = render::print_result(ctx, session, statement, fmt) {
                        e.render(ctx);
                        failed = true;
                    }
                }
                if settings.timing {
                    ctx.info(&format!("Time: {:.3} ms", started.elapsed().as_secs_f64() * 1000.0));
                }
                if let Some(err) = out.error {
                    let _ = render::print_error(ctx, &item.text, &err);
                    failed = true;
                    if !continue_on_error { return Exit::FAILURE; }
                }
            }
            ItemKind::Meta => {
                let branch = session.branch_name();
                match shell_meta::run_meta(ctx, session, &mut settings, &branch, &item.text) {
                    Ok(MetaOutcome::Continue) => (),
                    Ok(MetaOutcome::Quit) => return if failed { Exit::FAILURE } else { Exit::OK },
                    Err(e) => { e.render(ctx); failed = true; if !continue_on_error { return e.exit; } }
                }
            }
        }
    }
    if failed { Exit::FAILURE } else { Exit::OK }
}

fn interactive_loop(ctx: &mut Ctx, session: &mut Session, database: &str, branch: &str) -> CliResult<Exit> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut splitter = ScriptSplitter::new();
    let mut settings = ShellSettings::default();
    let mut line = String::new();
    loop {
        let superuser = session.setting("is_superuser").map(|s| s != "off").unwrap_or(true);
        let prompt = prompt(splitter.state(), database, branch, session.txn_status(), superuser);
        write!(ctx.err, "{prompt}").map_err(CliError::from)?;
        ctx.err.flush().map_err(CliError::from)?;
        line.clear();
        let count = input.read_line(&mut line).map_err(CliError::from)?;
        if count == 0 {
            match splitter.finish() {
                Ok(items) => if process_items(ctx, session, &mut settings, branch, items)? { return Ok(Exit::OK); },
                Err(e) => { e.render(ctx); return Ok(e.exit); }
            }
            writeln!(ctx.err).map_err(CliError::from)?;
            return Ok(Exit::OK);
        }
        let items = match splitter.push_line(&line) {
            Ok(v) => v,
            Err(e) => { e.render(ctx); return Ok(e.exit); }
        };
        if process_items(ctx, session, &mut settings, branch, items)? { return Ok(Exit::OK); }
    }
}

/// Interactive input through the line editor (terminals only): same splitting and execution as
/// [`interactive_loop`], plus history, highlighting and completion.
fn edit_loop(ctx: &mut Ctx, session: &mut Session, database: &str, branch: &str) -> CliResult<Exit> {
    let mut editor = line_edit::editor()?;
    let history = line_edit::history_path();
    if let Some(path) = &history {
        // A missing history file is the normal first run.
        let _ = editor.load_history(path);
    }
    let mut splitter = ScriptSplitter::new();
    let mut settings = ShellSettings::default();
    let mut names = line_edit::Names::default();
    // Lines of the statement being typed, stored as one history entry like psql.
    let mut entry = String::new();
    let result = loop {
        // Only look at the catalog outside a transaction block: a query inside one would take
        // the transaction's snapshot before the user's first statement.
        if session.txn_status() == TxnStatus::Idle && splitter.state() == SplitState::Empty {
            names.refresh(session);
        }
        if let Some(helper) = editor.helper_mut() {
            helper.update(names.clone(), splitter.state());
        }
        let superuser = session.setting("is_superuser").map(|s| s != "off").unwrap_or(true);
        let prompt = prompt(splitter.state(), database, branch, session.txn_status(), superuser);
        let mut line: String = match editor.readline(prompt.as_str()) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                splitter = ScriptSplitter::new();
                entry.clear();
                continue;
            }
            Err(ReadlineError::Eof) => {
                // Leave the prompt line, as the plain loop does.
                writeln!(ctx.err).map_err(CliError::from)?;
                break match splitter.finish() {
                Ok(items) => process_items(ctx, session, &mut settings, branch, items).map(|_| Exit::OK),
                    Err(e) => { e.render(ctx); Ok(e.exit) }
                };
            }
            Err(e) => break Err(CliError::usage(format!("could not read from terminal: {e}"))),
        };
        line.push('\n');
        // A paste can return many lines at once, COPY data among them.
        let mut stop = None;
        for piece in line.split_inclusive('\n') {
            let before = splitter.state();
            let items = match splitter.push_line(piece) {
                Ok(items) => items,
                Err(e) => { e.render(ctx); stop = Some(Ok(e.exit)); break; }
            };
            if let Some(done) = history_entry(&mut entry, piece, &before, &splitter.state()) {
                // Losing a history entry must not stop the session.
                let _ = editor.add_history_entry(done);
            }
            match process_items(ctx, session, &mut settings, branch, items) {
                Ok(true) => { stop = Some(Ok(Exit::OK)); break; }
                Ok(false) => (),
                Err(e) => { stop = Some(Err(e)); break; }
            }
        }
        if let Some(result) = stop {
            break result;
        }
    };
    if let Some(path) = &history {
        if let Err(e) = editor.save_history(path) {
            writeln!(ctx.err, "could not save history to file \"{}\": {e}", path.display()).map_err(CliError::from)?;
        }
    }
    result
}

/// Add an input line, which took the splitter from `before` to `after`, to the pending `entry`,
/// and return the entry once its command is complete. As in psql, COPY data and its terminator
/// stay out of history.
fn history_entry(entry: &mut String, line: &str, before: &SplitState, after: &SplitState) -> Option<String> {
    if *before == SplitState::InCopyData {
        return None;
    }
    entry.push_str(line);
    if !matches!(after, SplitState::Empty | SplitState::InCopyData) {
        return None;
    }
    let done = std::mem::take(entry);
    let done = done.strip_suffix('\n').unwrap_or(&done);
    (!done.trim().is_empty()).then(|| done.to_string())
}

fn process_items(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, items: Vec<ScriptItem>) -> CliResult<bool> {
    for item in items {
        match item.kind {
            ItemKind::Statement | ItemKind::CopyFromStdin { .. } => {
                let start = Instant::now();
                let copy = crate::copy_io::install(session, &item);
                let out = session.simple_query_raw(&item.text);
                session.set_copy_channel(None);
                ctx.out.write_all(&copy.take()).map_err(|e| CliError::io("could not write COPY data", &e))?;
                for statement in &out.statements {
                    render::print_result(ctx, session, statement, crate::cli::FormatArg::Table)?;
                }
                if let Some(err) = out.error {
                    render::print_error(ctx, &item.text, &err)?;
                }
                if settings.timing { ctx.info(&format!("Time: {:.3} ms", start.elapsed().as_secs_f64() * 1000.0)); }
            }
            ItemKind::Meta => if shell_meta::run_meta(ctx, session, settings, branch, &item.text)? == MetaOutcome::Quit { return Ok(true); },
        }
    }
    Ok(false)
}

fn prompt(state: SplitState, database: &str, branch: &str, txn_status: TxnStatus, superuser: bool) -> String {
    let txn = match txn_status { TxnStatus::Idle => "", TxnStatus::InTransaction => "*", TxnStatus::Failed => "!" };
    let marker = if superuser { "=# " } else { "=> " };
    match state {
        SplitState::Empty => format!("{database}[{branch}]{txn}{marker}"),
        SplitState::InStatement => format!("{database}[{branch}]{txn}-# "),
        SplitState::InSingleQuote | SplitState::InDoubleQuote => format!("{database}[{branch}]{txn}...'# "),
        SplitState::InDollarQuote(_) => format!("{database}[{branch}]{txn}...$# "),
        SplitState::InBlockComment(_) => format!("{database}[{branch}]{txn}...*# "),
        SplitState::InParen(_) => format!("{database}[{branch}]{txn}...(# "),
        SplitState::InCopyData => format!("{database}[{branch}]{txn}COPY> "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
