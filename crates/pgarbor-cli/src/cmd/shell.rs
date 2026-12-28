//! `pgarbor shell` (lease CLI-08): a small psql-like REPL over the EMBEDDED engine (no network).
//!
//! The terminal loop deliberately uses only standard input/output. See the CLI contract for the
//! prompt and command behavior.
use std::io::{BufRead, IsTerminal, Read, Write};
use std::time::Instant;

use pgarbor::{Session, SessionOptions, TxnStatus};

use crate::cli::{ShellArgs, ShellSource};
use crate::cmd::shell_options;
use crate::config::{self, Config};
use crate::line_edit;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, pset, render, sql_script};
use rustyline::error::ReadlineError;
use crate::cmd::shell_meta::{self, MetaOutcome, ShellSettings};
use crate::cmd::shell_send;
use crate::cmd::shell_tools;
use crate::sql_script::{ItemKind, ScriptItem, ScriptSplitter, SplitState};

pub fn run(ctx: &mut Ctx, args: &ShellArgs) -> CliResult<Exit> {
    let interactive = args.sources.is_empty() && !args.list && std::io::stdin().is_terminal();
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
        Err(error) => {
            let error = crate::paths::terminal_branch_hint(&db, CliError::from(error));
            let _ = db.close();
            return Err(error);
        }
    };

    // The file is read only for an interactive shell: scripted and piped runs never depend on it.
    let config = if interactive { load_config(ctx) } else { Config::default() };
    let result = run_mode(ctx, args, &mut session, &branch, interactive, &config);
    close_after(result, || {
        session.close();
        db.close().map_err(CliError::from)
    })
}

/// Read the configuration file and print its warnings. Warnings never stop the shell.
fn load_config(ctx: &mut Ctx) -> Config {
    let (config, warnings) = config::load();
    for warning in warnings {
        let _ = writeln!(ctx.err, "warning: {warning}");
    }
    config
}

/// The settings a new interactive session starts with.
/// Settings as psql starts them (`startup.c`): the last-error variables exist before any query.
pub(crate) fn startup_settings() -> ShellSettings {
    let mut settings = ShellSettings::default();
    settings.variables.insert("LAST_ERROR_MESSAGE".into(), String::new());
    settings.variables.insert("LAST_ERROR_SQLSTATE".into(), "00000".into());
    settings
}

/// Run the startup file (`~/.pgarborrc`) once, before the first prompt. Returns `true` when it
/// quit the shell. A missing file is normal; an unreadable one is a warning.
fn run_startup(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str) -> CliResult<bool> {
    let Some(path) = config::rc_path() else { return Ok(false) };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            writeln!(ctx.err, "warning: could not read startup file {}: {e}", path.display()).map_err(CliError::from)?;
            return Ok(false);
        }
    };
    // Run as `\i` runs a file: `ON_ERROR_STOP` ends the startup file, and `\q` ends the shell. A failed `\c`
    // ends the file too, not the shell.
    let name = path.display().to_string();
    settings.include_depth += 1;
    let flow = run_lines(ctx, session, settings, branch, &text, Some(&name));
    settings.include_depth -= 1;
    settings.connect_failed = false;
    Ok(flow? == Flow::Quit)
}

fn run_mode(ctx: &mut Ctx, args: &ShellArgs, session: &mut Session, branch: &str, interactive: bool, config: &Config) -> CliResult<Exit> {
    if args.list {
        return Ok(run_command(ctx, session, "\\l", branch));
    }
    let mut settings = shell_options::settings_for(args, ctx.quiet)?;
    if !args.no_psqlrc {
        run_psqlrc(ctx, session, &mut settings, branch);
    }
    if !args.sources.is_empty() {
        Ok(run_sources(ctx, args, session, branch, settings))
    } else if interactive && line_edit::terminal_supports_editing() && !args.no_readline {
        merge_interactive_defaults(config, args, &mut settings);
        edit_loop(ctx, session, &args.database, branch, config, settings)
    } else if interactive {
        merge_interactive_defaults(config, args, &mut settings);
        interactive_loop(ctx, session, &args.database, branch, settings)
    } else {
        let mut text = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut text) {
            let err = CliError::io("could not read stdin", &e);
            let status = err.exit;
            err.render(ctx);
            return Ok(status);
        }
        Ok(run_script(ctx, session, settings, &text, branch, None, None))
    }
}

/// psql reads its startup file before the first action, unless `-X` is given. A missing file is
/// normal; the file's own errors are printed as they are for a script.
fn run_psqlrc(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str) {
    let Some(path) = shell_options::psqlrc_path() else { return };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            let _ = writeln!(ctx.err, "psql: error: {}: {}", path.display(), crate::cmd::shell_meta::io_reason(&e));
            return;
        }
    };
    let name = path.display().to_string();
    let _ = run_lines(ctx, session, settings, branch, &text, Some(&name));
}

/// Runs the `-c` and `-f` actions in the order they were given, as psql's main does. `-1` wraps
/// them in one transaction. The status is that of the last action; with `ON_ERROR_STOP` the run
/// ends at the first failed action.
fn run_sources(ctx: &mut Ctx, args: &ShellArgs, session: &mut Session, branch: &str, mut settings: ShellSettings) -> Exit {
    let status = run_sources_with(ctx, args, session, branch, &mut settings);
    // psql closes an open `\o` pipe when the run ends, and its command finishes first.
    shell_meta::close_output(ctx, &mut settings);
    status
}

fn run_sources_with(ctx: &mut Ctx, args: &ShellArgs, session: &mut Session, branch: &str, settings: &mut ShellSettings) -> Exit {
    if let Some(path) = &args.output {
        let command = format!("\\o {}", path.display());
        if let Err(e) = shell_meta::run_meta(ctx, session, settings, branch, &command) {
            e.render(ctx);
            return Exit::FAILURE;
        }
    }
    if args.single_transaction && !transaction_step(ctx, session, "BEGIN") {
        return if stops_on_error(settings) { Exit(3) } else { Exit::FAILURE };
    }
    let mut status = Exit::OK;
    for source in &args.sources {
        status = match source {
            ShellSource::Command(text) => run_action_command(ctx, session, settings, branch, text),
            ShellSource::File(path) => run_action_file(ctx, session, settings, branch, path),
        };
        if status != Exit::OK && stops_on_error(settings) {
            break;
        }
    }
    if args.single_transaction {
        let end = if status != Exit::OK && stops_on_error(settings) { "ROLLBACK" } else { "COMMIT" };
        // Without a connection the step cannot be sent, and it counts as failed.
        let sent = if settings.disconnected {
            let _ = writeln!(ctx.err, "{}", shell_meta::NOT_CONNECTED);
            false
        } else {
            transaction_step(ctx, session, end)
        };
        if !sent && stops_on_error(settings) {
            return Exit(3);
        }
    }
    status
}

/// One `-c` action: a backslash command or a query string, sent as one query as psql sends it.
fn run_action_command(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, text: &str) -> Exit {
    ctx.failed = false;
    let failed_before = settings.connect_failed;
    // psql keeps the previous query per input source, and each -c is its own source: a bare `\g` sends nothing.
    settings.previous_query = None;
    if settings.echo_all {
        ctx.out_line(text);
    }
    let (name, _, _) = crate::meta::parse(text.trim_start());
    let result = if matches!(name.as_str(), "g" | "gx" | "gset" | "gexec" | "watch") {
        // A send command with no statement before it sends the empty buffer, which prints nothing (psql -c).
        let item = ScriptItem { kind: ItemKind::Sent { command: text.to_string() }, text: String::new(), line: 1, index: 1 };
        shell_send::run_sent(ctx, session, settings, branch, &item, text)
    } else if text.trim_start().starts_with('\\') {
        shell_meta::run_meta(ctx, session, settings, branch, text).map(drop)
    } else {
        let item = ScriptItem { kind: ItemKind::Statement, text: text.to_string(), line: 1, index: 1 };
        run_statement(ctx, session, settings, &item, text)
    };
    match result {
        Err(e) => {
            e.render(ctx);
            Exit::FAILURE
        }
        // A `\c` that fails in a file this action included also fails the action.
        Ok(()) if ctx.failed || (settings.connect_failed && !failed_before) => Exit::FAILURE,
        Ok(()) => Exit::OK,
    }
}

/// One `-f` action. `-` reads standard input.
fn run_action_file(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, path: &std::path::Path) -> Exit {
    // Each file is its own input source, so a bare `\g` in it has no previous query (as psql).
    settings.previous_query = None;
    let text = if path == std::path::Path::new("-") {
        let mut text = String::new();
        match std::io::stdin().read_to_string(&mut text) {
            Ok(_) => text,
            Err(e) => {
                CliError::io("could not read stdin", &e).render(ctx);
                return Exit::FAILURE;
            }
        }
    } else {
        match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                // psql's words for a file it cannot open.
                let _ = writeln!(ctx.err, "psql: error: {}: {}", path.display(), crate::cmd::shell_meta::io_reason(&e));
                return Exit::FAILURE;
            }
        }
    };
    let script = (path != std::path::Path::new("-")).then(|| path.to_path_buf());
    let name = if path == std::path::Path::new("-") { "<stdin>".to_string() } else { path.display().to_string() };
    run_script_in(ctx, session, settings, &text, branch, script, Some(&name))
}

/// Runs `BEGIN`, `COMMIT` or `ROLLBACK` for `-1`. Prints the error if there is one; false on error.
fn transaction_step(ctx: &mut Ctx, session: &mut Session, sql: &str) -> bool {
    let out = session.simple_query_raw(sql);
    match out.error {
        None => true,
        Some(err) => {
            let _ = render::print_error_in(ctx, session, sql, &err);
            false
        }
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

/// Runs `-c`: a backslash command, or the whole string sent as one query, as psql does.
fn run_command(ctx: &mut Ctx, session: &mut Session, text: &str, branch: &str) -> Exit {
    let mut settings = startup_settings();
    ctx.failed = false;
    if text.trim_start().starts_with('\\') {
        if let Err(e) = shell_meta::run_meta(ctx, session, &mut settings, branch, text) {
            e.render(ctx);
            return e.exit;
        }
    } else {
        let item = ScriptItem { kind: ItemKind::Statement, text: text.to_string(), line: 1, index: 1 };
        if let Err(e) = run_statement(ctx, session, &mut settings, &item, text) {
            e.render(ctx);
            return e.exit;
        }
    }
    // As in psql, `-c` exits 1 when its command fails, also when a `\c` in an included file did.
    if ctx.failed || settings.connect_failed { Exit::FAILURE } else { Exit::OK }
}

/// psql's `ON_ERROR_STOP`: off unless it holds a true value. `\set` refuses values that are not
/// booleans, so the stored value is one `pset::parse_bool` reads; anything else counts as off.
pub(crate) fn stops_on_error(settings: &ShellSettings) -> bool {
    settings.variables.get("ON_ERROR_STOP").is_some_and(|value| pset::parse_bool(value, None).unwrap_or(false))
}

/// How [`run_lines`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flow {
    Done,
    Quit,
    /// An error with `ON_ERROR_STOP` set.
    Stop,
    /// A `\c` in the script could not connect: psql ends the script there, whatever `ON_ERROR_STOP` says.
    Abort,
}

/// Runs a script (a file, `\i` or piped input) line by line as psql reads it. `file` names the
/// script in messages.
/// Runs the lines of one input, a script or a file that `\i` includes. As in psql, each input has its own
/// conditional stack: an `\if` that the input leaves open does not reach the input that included it, and
/// an open one at the end of the input is an error.
pub(crate) fn run_lines(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, text: &str, file: Option<&str>) -> CliResult<Flow> {
    let outer = std::mem::take(&mut settings.conditionals);
    let result = run_input(ctx, session, settings, branch, text, file);
    let open = std::mem::replace(&mut settings.conditionals, outer);
    let flow = result?;
    if flow != Flow::Quit && !open.is_empty() {
        let at = match file {
            Some(file) => format!("psql:{file}:{}: ", text.lines().count()),
            None => "psql: ".to_owned(),
        };
        let _ = writeln!(ctx.err, "{at}error: reached EOF without finding closing \\endif(s)");
        // A script that a failed `\c` ended keeps that ending: it stopped before its `\endif`.
        return Ok(match flow {
            Flow::Abort => Flow::Abort,
            _ if stops_on_error(settings) => Flow::Stop,
            _ => Flow::Done,
        });
    }
    Ok(flow)
}

fn sync_standard_conforming_strings(session: &Session, splitter: &mut ScriptSplitter) {
    let on = session.setting("standard_conforming_strings").map(|v| v != "off").unwrap_or(true);
    splitter.set_standard_conforming_strings(on);
}

fn run_input(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, text: &str, file: Option<&str>) -> CliResult<Flow> {
    let mut splitter = ScriptSplitter::new();
    sync_standard_conforming_strings(session, &mut splitter);
    let outer = std::mem::take(&mut ctx.at);
    let mut lines = text.split_inclusive('\n');
    let mut number = 0u64;
    let flow = 'script: loop {
        let (items, terminated) = match lines.next() {
            Some(line) => {
                number += 1;
                // psql -a prints the line as it is read, and its own newline follows it.
                if settings.echo_all {
                    let _ = write!(ctx.out, "{}\n", line.strip_suffix('\n').unwrap_or(line));
                }
                (splitter.push_line(line), true)
            }
            None => {
                // At the end of its input psql sends what it holds, complete or not: the server
                // then reports an open quote or comment.
                let held = splitter.unfinished().map(|query| {
                    vec![ScriptItem { kind: ItemKind::Statement, text: query, line: number, index: 0 }]
                });
                (held.map_or_else(|| splitter.finish(), Ok), false)
            }
        };
        ctx.at = file.map(|file| format!("psql:{file}:{number}: ")).unwrap_or_default();
        let items = match items {
            Ok(items) => items,
            Err(e) => {
                e.render(ctx);
                ctx.failed = true;
                break if stops_on_error(settings) { Flow::Stop } else { Flow::Done };
            }
        };
        for item in items {
            ctx.failed = false;
            match item.kind {
                ItemKind::Statement | ItemKind::CopyFromStdin { .. } if settings.skipping() => {}
                ItemKind::Statement | ItemKind::CopyFromStdin { .. } => {
                    let query = if terminated && item.kind == ItemKind::Statement { sql_script::query_text(&item.text) } else { item.text.clone() };
                    run_statement(ctx, session, settings, &item, &query)?;
                }
                ItemKind::Sent { .. } if settings.skipping() => {}
                ItemKind::Sent { ref command } => {
                    if let Err(e) = shell_send::run_sent(ctx, session, settings, branch, &item, command) { e.render(ctx); ctx.failed = true; }
                }
                ItemKind::Meta => match shell_meta::run_meta(ctx, session, settings, branch, &item.text) {
                    Ok(MetaOutcome::Continue) => (),
                    Ok(MetaOutcome::Quit) => break 'script Flow::Quit,
                    Err(e) => { e.render(ctx); ctx.failed = true; }
                },
            }
            sync_standard_conforming_strings(session, &mut splitter);
            if settings.connect_failed {
                break 'script Flow::Abort;
            }
            if ctx.failed && stops_on_error(settings) {
                break 'script Flow::Stop;
            }
        }
        if !terminated {
            break Flow::Done;
        }
    };
    ctx.at = outer;
    Ok(flow)
}

/// Runs piped input. `settings` carries the flags the run was started with.
fn run_script(ctx: &mut Ctx, session: &mut Session, settings: ShellSettings, text: &str, branch: &str, script: Option<std::path::PathBuf>, name: Option<&str>) -> Exit {
    let mut settings = settings;
    let status = run_script_in(ctx, session, &mut settings, text, branch, script, name);
    shell_meta::close_output(ctx, &mut settings);
    status
}

/// Runs one script with `settings`. As in psql the status is 0 after SQL errors, and 3 when
/// `ON_ERROR_STOP` ends the script.
fn run_script_in(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, text: &str, branch: &str, script: Option<std::path::PathBuf>, name: Option<&str>) -> Exit {
    settings.current_script = script;
    let flow = match run_lines(ctx, session, settings, branch, text, name) {
        Ok(flow) => flow,
        Err(e) => { e.render(ctx); return e.exit; }
    };
    script_exit(flow, &settings)
}

/// The status of a script that ended as `flow` says: 3 when `ON_ERROR_STOP` ended it, and 2 when a
/// failed `\c` did (psql's bad-connection status), with 3 instead when `ON_ERROR_STOP` is set.
pub(crate) fn script_exit(flow: Flow, settings: &ShellSettings) -> Exit {
    match flow {
        Flow::Stop => Exit(3),
        Flow::Abort if stops_on_error(settings) => Exit(3),
        Flow::Abort => Exit(2),
        Flow::Done | Flow::Quit => Exit::OK,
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
fn run_statement(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, query: &str) -> CliResult<()> {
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
    ctx.out.write_all(&copy.take()).map_err(|e| CliError::io("could not write COPY data", &e))?;
    let format = settings.format.unwrap_or(crate::cli::FormatArg::Table);
    for statement in &out.statements {
        // psql -q prints no command tag (`INSERT 0 1`); rows and notices still print.
        let tag_only = matches!(statement.result, pgarbor::StatementResult::Command { .. } | pgarbor::StatementResult::Empty);
        if settings.quiet && tag_only && statement.earlier.is_empty() && statement.notices.is_empty() {
            continue;
        }
        render::print_result_with(ctx, session, statement, format, &settings.display)?;
    }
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

fn merge_interactive_defaults(config: &Config, args: &ShellArgs, settings: &mut ShellSettings) {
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

fn interactive_loop(ctx: &mut Ctx, session: &mut Session, database: &str, branch: &str, mut settings: ShellSettings) -> CliResult<Exit> {
    let result = interactive_turns(ctx, session, &mut settings, database, branch);
    // A `\o` redirection still open when the session ends is finished here, as psql closes it at exit.
    shell_meta::close_output(ctx, &mut settings);
    result
}

fn interactive_turns(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, database: &str, branch: &str) -> CliResult<Exit> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut splitter = ScriptSplitter::new();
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
fn edit_loop(ctx: &mut Ctx, session: &mut Session, database: &str, branch: &str, config: &Config, mut settings: ShellSettings) -> CliResult<Exit> {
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

fn prompt(state: SplitState, database: &str, branch: &str, txn_status: TxnStatus, superuser: bool) -> String {
    prompt_styled(state, database, branch, txn_status, superuser, false)
}

/// The prompt, with the transaction marker colored when `color` is set: yellow `*` inside a
/// transaction block, red `!` after a failed statement. Without color the text is `prompt`'s.
fn prompt_styled(state: SplitState, database: &str, branch: &str, txn_status: TxnStatus, superuser: bool, color: bool) -> String {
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

#[cfg(test)]
mod tests {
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
