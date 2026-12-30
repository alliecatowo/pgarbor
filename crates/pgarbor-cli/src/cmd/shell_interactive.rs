//! Interactive terminal loops, history recording, and prompts for `pgarbor shell`.
use std::time::Instant;

use pgarbor::TxnStatus;
use rustyline::error::ReadlineError;

use super::*;
use crate::cmd::shell_tools;
use crate::sql_script::SplitState;

pub(super) fn merge_interactive_defaults(config: &Config, args: &ShellArgs, settings: &mut ShellSettings) {
    settings.interactive = true;
    settings.timing = config.timing;
    let sets_pset = |name: &str| {
        args.pset.iter().any(|p| p.split('=').next().is_some_and(|k| k.trim().eq_ignore_ascii_case(name)))
    };
    if !sets_pset("pager") {
        settings.display.pager = config.pager;
    }
    if !sets_pset("null") {
        settings.display.style.null = config.null.clone();
    }
    if config.expanded && !args.expanded && !sets_pset("expanded") {
        settings.display.style.expanded = crate::table::Expanded::On;
    }
}

pub(super) fn interactive_loop(ctx: &mut Ctx, session: &mut Session, database: &str, branch: &str, mut settings: ShellSettings) -> CliResult<Exit> {
    let result = interactive_turns(ctx, session, &mut settings, database, branch);
    // A `\o` redirection still open when the session ends is finished here, as psql closes it at exit.
    shell_meta::close_output(ctx, &mut settings);
    result
}

fn interactive_turns(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, database: &str, branch: &str) -> CliResult<Exit> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut splitter = ScriptSplitter::new();
    splitter.set_single_line(settings.single_line);
    if run_startup(ctx, session, settings, branch)? { return Ok(Exit::OK); }
    sync_standard_conforming_strings(session, &mut splitter);
    let mut line = String::new();
    loop {
        let superuser = session.setting("is_superuser").map(|s| s != "off").unwrap_or(true);
        let prompt = if settings.disconnected {
            DISCONNECTED_PROMPT.to_owned()
        } else {
            prompt(splitter.state(), database, &session.branch_name(), session.txn_status(), superuser)
        };
        write!(ctx.err, "{prompt}").map_err(CliError::from)?;
        ctx.err.flush().map_err(CliError::from)?;
        line.clear();
        let count = input.read_line(&mut line).map_err(CliError::from)?;
        if count == 0 {
            match splitter.finish() {
                Ok(items) => if process_items(ctx, session, settings, branch, items)? { return Ok(Exit::OK); },
                Err(e) => { e.render(ctx); return Ok(e.exit); }
            }
            writeln!(ctx.err).map_err(CliError::from)?;
            return Ok(Exit::OK);
        }
        let items = match splitter.push_line(&line) {
            Ok(v) => v,
            Err(e) => { e.render(ctx); return Ok(e.exit); }
        };
        if process_items(ctx, session, settings, branch, items)? { return Ok(Exit::OK); }
        sync_standard_conforming_strings(session, &mut splitter);
    }
}

/// Interactive input through the line editor (terminals only): same splitting and execution as
/// [`interactive_loop`], plus history, highlighting and completion.
pub(super) fn edit_loop(ctx: &mut Ctx, session: &mut Session, database: &str, branch: &str, config: &Config, mut settings: ShellSettings) -> CliResult<Exit> {
    let result = edit_turns(ctx, session, &mut settings, database, branch, config);
    // A `\o` redirection still open when the session ends is finished here, as psql closes it at exit.
    shell_meta::close_output(ctx, &mut settings);
    result
}

fn edit_turns(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, database: &str, branch: &str, config: &Config) -> CliResult<Exit> {
    let mut editor = line_edit::editor(config, ctx.color_out)?;
    let history = line_edit::history_path();
    if let Some(path) = &history {
        // A missing history file is the normal first run.
        let _ = editor.load_history(path);
    }
    let mut splitter = ScriptSplitter::new();
    splitter.set_single_line(settings.single_line);
    if run_startup(ctx, session, settings, branch)? { return Ok(Exit::OK); }
    sync_standard_conforming_strings(session, &mut splitter);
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
            helper.update(names.clone(), splitter.state(), entry.clone());
        }
        let superuser = session.setting("is_superuser").map(|s| s != "off").unwrap_or(true);
        let prompt = if settings.disconnected {
            DISCONNECTED_PROMPT.to_owned()
        } else {
            prompt_styled(splitter.state(), database, &session.branch_name(), session.txn_status(), superuser, ctx.color_out)
        };
        let mut line: String = match editor.readline(prompt.as_str()) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                splitter = ScriptSplitter::new();
                splitter.set_single_line(settings.single_line);
                sync_standard_conforming_strings(session, &mut splitter);
                entry.clear();
                continue;
            }
            Err(ReadlineError::Eof) => {
                // Leave the prompt line, as the plain loop does.
                writeln!(ctx.err).map_err(CliError::from)?;
                break match splitter.finish() {
                Ok(items) => process_items(ctx, session, settings, branch, items).map(|_| Exit::OK),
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
            match process_items(ctx, session, settings, branch, items) {
                Ok(true) => { stop = Some(Ok(Exit::OK)); break; }
                Ok(false) => sync_standard_conforming_strings(session, &mut splitter),
                Err(e) => { stop = Some(Err(e)); break; }
            }
        }
        if let Some(result) = stop {
            break result;
        }
    };
    if let Some(path) = &history
        && let Err(e) = editor.save_history(path) {
            writeln!(ctx.err, "could not save history to file \"{}\": {e}", path.display()).map_err(CliError::from)?;
        }
    result
}

/// Add an input line, which took the splitter from `before` to `after`, to the pending `entry`,
/// and return the entry once its command is complete. As in psql, COPY data and its terminator
/// stay out of history.
pub(super) fn history_entry(entry: &mut String, line: &str, before: &SplitState, after: &SplitState) -> Option<String> {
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

/// Runs the items typed at a prompt in order. Returns `true` when a `\q` asked to stop.
pub(crate) fn process_items(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, items: Vec<ScriptItem>) -> CliResult<bool> {
    for item in items {
        match item.kind {
            ItemKind::Statement | ItemKind::CopyFromStdin { .. } if settings.skipping() => {}
            ItemKind::Statement | ItemKind::CopyFromStdin { .. } => {
                let query = if item.kind == ItemKind::Statement { sql_script::query_text(&item.text) } else { item.text.clone() };
                run_statement(ctx, session, settings, &item, &query)?;
            }
            ItemKind::Sent { .. } if settings.skipping() => {}
            ItemKind::Sent { ref command } => shell_send::run_sent(ctx, session, settings, branch, &item, command)?,
            ItemKind::Meta => if shell_meta::run_meta(ctx, session, settings, branch, &item.text)? == MetaOutcome::Quit { return Ok(true); },
        }
        // Not a `\q`: the caller sees the flag and ends its script with the status of the failure.
        if settings.connect_failed {
            // At a prompt the failed script has ended, and what was typed after it goes on.
            if !settings.interactive || settings.reads_a_file() {
                break;
            }
            settings.connect_failed = false;
        }
    }
    Ok(false)
}

/// psql's default prompt without a connection.
const DISCONNECTED_PROMPT: &str = "!?> ";

pub(super) fn prompt(state: SplitState, database: &str, branch: &str, txn_status: TxnStatus, superuser: bool) -> String {
    prompt_styled(state, database, branch, txn_status, superuser, false)
}

/// The prompt, with the transaction marker colored when `color` is set: yellow `*` inside a
/// transaction block, red `!` after a failed statement. Without color the text is `prompt`'s.
pub(super) fn prompt_styled(state: SplitState, database: &str, branch: &str, txn_status: TxnStatus, superuser: bool, color: bool) -> String {
    let txn = match (txn_status, color) {
        (TxnStatus::Idle, _) => "",
        (TxnStatus::InTransaction, false) => "*",
        (TxnStatus::Failed, false) => "!",
        (TxnStatus::InTransaction, true) => "\x1b[33m*\x1b[0m",
        (TxnStatus::Failed, true) => "\x1b[1;31m!\x1b[0m",
    };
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

/// psql `-s`: prints the query and reads one byte of standard input; `x` cancels the query.
fn single_step_confirmed(ctx: &mut Ctx, query: &str) -> bool {
    let _ = write!(
        ctx.out,
        "/**(Single step mode: verify command)******************************************/\n{query}\n/**(press return to proceed or enter x and return to cancel)*******************/\n"
    );
    let mut answer = [0u8; 1];
    !matches!(std::io::stdin().read(&mut answer), Ok(1) if answer[0] == b'x')
}

/// Runs a statement typed at a prompt: Ctrl-C cancels it, as in psql, and the shell goes on.
/// Runs `sql`; a Ctrl-C while it runs cancels it on the server instead of waiting for its end.
pub(crate) fn query_until_interrupted(session: &mut Session, sql: &str) -> pgarbor::SimpleQueryOutput {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Without a handler Ctrl-C keeps its default, so a failure to install one is not fatal.
    let Ok(_guard) = crate::signals::guard_interrupt() else { return session.simple_query_raw(sql) };
    let token = session.cancel_token();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if crate::signals::shutdown_requested() {
                    token.cancel();
                    break;
                }
                std::thread::park_timeout(std::time::Duration::from_millis(50));
            }
        });
        let out = session.simple_query_raw(sql);
        done.store(true, Ordering::SeqCst);
        watcher.thread().unpark();
        out
    })
}

/// psql's `\timing` line: milliseconds, and from a second on also minutes and larger units.
pub(crate) fn timing_line(ms: f64) -> String {
    if ms < 1000.0 {
        return format!("Time: {ms:.3} ms");
    }
    let seconds = ms / 1000.0;
    let minutes = (seconds / 60.0).floor();
    let seconds = seconds - 60.0 * minutes;
    if minutes < 60.0 {
        return format!("Time: {ms:.3} ms ({minutes:02.0}:{seconds:06.3})");
    }
    let hours = (minutes / 60.0).floor();
    let minutes = minutes - 60.0 * hours;
    if hours < 24.0 {
        return format!("Time: {ms:.3} ms ({hours:02.0}:{minutes:02.0}:{seconds:06.3})");
    }
    let days = (hours / 24.0).floor();
    let hours = hours - 24.0 * days;
    format!("Time: {ms:.3} ms ({days:.0} d {hours:02.0}:{minutes:02.0}:{seconds:06.3})")
}

/// Runs one statement and prints what it returned.
pub(super) fn run_statement(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, query: &str) -> CliResult<()> {
    let text = shell_meta::interpolate(query, &settings.variables);
    if matches!(item.kind, ItemKind::Statement) { settings.previous_query = Some(text.clone()); }
    print_query(ctx, session, settings, item, &text, true)
}

/// psql's result variables after a query the user entered: ERROR, SQLSTATE, ROW_COUNT, and for an
/// error LAST_ERROR_SQLSTATE and LAST_ERROR_MESSAGE. Only the last result counts.
pub(crate) fn set_result_variables(settings: &mut ShellSettings, out: &pgarbor::SimpleQueryOutput) {
    let variables = &mut settings.variables;
    match &out.error {
        None => {
            let rows = match out.statements.last().map(|s| &s.result) {
                Some(result) => result.tag().split_whitespace().last().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0),
                None => 0,
            };
            variables.insert("ERROR".into(), "false".into());
            variables.insert("SQLSTATE".into(), "00000".into());
            variables.insert("ROW_COUNT".into(), rows.to_string());
        }
        Some(err) => {
            let code = err.sqlstate.code().to_owned();
            variables.insert("ERROR".into(), "true".into());
            variables.insert("SQLSTATE".into(), code.clone());
            variables.insert("ROW_COUNT".into(), "0".into());
            variables.insert("LAST_ERROR_SQLSTATE".into(), code);
            variables.insert("LAST_ERROR_MESSAGE".into(), err.message.clone());
        }
    }
}

/// Sends `text` as it is, and gives the outcome. Interactive use cancels it on Ctrl-C.
pub(crate) fn run_text(session: &mut Session, settings: &ShellSettings, text: &str) -> pgarbor::SimpleQueryOutput {
    if settings.interactive {
        query_until_interrupted(session, text)
    } else {
        session.simple_query_raw(text)
    }
}

/// Sends `text` (already with its variables substituted) and prints its results, timing and errors.
pub(crate) fn print_query(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, text: &str, user: bool) -> CliResult<()> {
    if settings.disconnected {
        writeln!(ctx.err, "{}", shell_meta::NOT_CONNECTED).map_err(CliError::from)?;
        ctx.failed = true;
        return Ok(());
    }
    let start = Instant::now();
    let copy = crate::copy_io::install(session, item);
    if settings.single_step && !single_step_confirmed(ctx, text) {
        return Ok(());
    }
    if settings.echo_queries {
        ctx.out_line(text);
    }
    let mut out = run_text(session, settings, text);
    session.set_copy_channel(None);
    crate::copy_io::hide_stdout_tags(text, &mut out);
    if user { set_result_variables(settings, &out); }
    let format = settings.format.unwrap_or(crate::cli::FormatArg::Table);
    crate::cmd::shell_log::with_query_log(ctx, text, |ctx| {
        ctx.out.write_all(&copy.take()).map_err(|e| CliError::io("could not write COPY data", &e))?;
        for statement in &out.statements {
            let tag_only = matches!(statement.result, pgarbor::StatementResult::Command { .. } | pgarbor::StatementResult::Empty);
            if settings.quiet && tag_only && statement.earlier.is_empty() && statement.notices.is_empty() { continue; }
            render::print_result_with(ctx, session, statement, format, &settings.display)?;
        }
        Ok(())
    })?;
    if matches!(item.kind, ItemKind::Statement | ItemKind::Sent { .. }) {
        shell_tools::remember(settings, &item.text, out.statements);
    }
    if let Some(err) = out.error {
        render::print_error_in(ctx, session, text, &err)?;
        if settings.echo_errors {
            let _ = writeln!(ctx.err, "{}STATEMENT:  {text}", ctx.at);
        }
    }
    if settings.timing { ctx.out_line(&timing_line(start.elapsed().as_secs_f64() * 1000.0)); }
    Ok(())
}
