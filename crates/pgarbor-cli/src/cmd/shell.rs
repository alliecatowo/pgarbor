//! `pgarbor shell` (lease CLI-08): a small psql-like REPL over the EMBEDDED engine (no network).
//!
//! The terminal loop deliberately uses only standard input/output. See the CLI contract for the
//! prompt and command behavior.
use std::io::{BufRead, IsTerminal, Read, Write};

use pgarbor::{Session, SessionOptions};
#[cfg(test)]
use pgarbor::TxnStatus;

use crate::cli::{ShellArgs, ShellSource};
use crate::cmd::shell_options;
use crate::config::{self, Config};
use crate::line_edit;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, pset, render, sql_script};
use crate::cmd::shell_meta::{self, MetaOutcome, ShellSettings};
use crate::cmd::shell_send;
use crate::sql_script::{ItemKind, ScriptItem, ScriptSplitter};
#[cfg(test)]
use crate::sql_script::SplitState;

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
    crate::cmd::shell_log::init_ctx(ctx, args, &settings)?;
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
    splitter.set_single_line(settings.single_line);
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
                    let _ = writeln!(ctx.out, "{}", line.strip_suffix('\n').unwrap_or(line));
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
    script_exit(flow, settings)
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

#[path = "shell_interactive.rs"]
mod interactive;
use interactive::{edit_loop, interactive_loop, merge_interactive_defaults, run_statement};
pub(crate) use interactive::{
    print_query, process_items, query_until_interrupted, run_text, set_result_variables,
};
#[cfg(test)]
use interactive::{history_entry, prompt, prompt_styled, timing_line};

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
