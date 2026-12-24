//! Backslash commands of the shell (lease CLI-09). Text-level reimplementation of the useful part of
//! `psql` (`psql/command.c`, `psql/describe.c`); all catalog access is plain SQL through the session.
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::suggest::closest;

use pgarbor::Session;

use crate::cli::FormatArg;
use crate::cmd::shell_tools;
use crate::ctx::{CliError, Ctx};
use crate::display::Display;
use crate::cmd::shell_display;
use crate::sql_script::RestrictedMode;

/// What the shell loop should do next.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetaOutcome {
    Continue,
    Quit,
}

/// Mutable toggles owned by the shell loop.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct ShellSettings {
    /// A person is typing at a prompt: Ctrl-C cancels the running statement.
    pub interactive: bool,
    pub timing: bool,
    /// Table and pager options (`\pset`, `\x`, `\a`, `\t`); the plain output by default.
    pub display: Display,
    pub restricted: RestrictedMode,
    /// `\set` variables, substituted into statements and backslash arguments as `:name`.
    pub variables: BTreeMap<String, String>,
    /// The script file that `\i` or `\ir` is running; `\ir` resolves against its directory.
    pub current_script: Option<PathBuf>,
    /// How many `\i` / `\ir` levels are running.
    pub include_depth: u32,
    /// The saved queries that `\run` is inside of, so that none re-enters itself.
    pub running_saved: Vec<String>,
    /// Open `\if` blocks, innermost last.
    pub conditionals: Vec<Conditional>,
    /// Output format set by `\pset format` or `\csv`; `None` keeps the format the caller chose.
    pub format: Option<FormatArg>,
    /// Set when `\c` could not connect in a script: the script ends (psql's non-interactive rule).
    pub connect_failed: bool,
    /// Set when that script was run from a prompt: the session stays, without a connection.
    pub disconnected: bool,
    /// The most recent statement text (`\e`, `\save`, `\watch` use it).
    pub last_sql: Option<String>,
    /// The result of the most recent statement, for `\export`.
    pub last_result: Option<pgarbor::StatementResult>,
}

/// One open `\if` block: whether its current branch runs, and whether a branch of it has run
/// already (so later `\elif` and `\else` branches are skipped).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Conditional {
    pub active: bool,
    pub taken: bool,
    /// `\else` was read, so no other branch may follow.
    pub seen_else: bool,
}

impl ShellSettings {
    /// True inside a block whose branch does not run: statements and most commands are skipped.
    pub fn skipping(&self) -> bool {
        self.conditionals.iter().any(|block| !block.active)
    }

    /// True while the commands come from a file or a saved query, not from the prompt or `-c`.
    pub fn reads_a_file(&self) -> bool {
        self.include_depth > 0 || !self.running_saved.is_empty()
    }
}

/// What psql prints for a statement or command that needs a connection it does not have.
pub(crate) const NOT_CONNECTED: &str = "You are currently not connected to a database.";

/// The commands that look at the database, and so need a connection.
fn reads_the_database(command: &str) -> bool {
    matches!(
        command,
        "conninfo" | "du" | "dg" | "dx" | "dT" | "dD" | "dm" | "dE" | "df" | "sf" | "sv" | "ef" | "copy"
            | "branch" | "l" | "dn" | "dt" | "di" | "dv" | "ds" | "d"
    )
}

/// Deepest `\i` nesting before the command refuses (a script that includes itself).
pub const MAX_INCLUDE_DEPTH: u32 = 64;

/// Run one backslash line (`line` starts with `\\`, no trailing newline).
pub fn run_meta(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    branch: &str,
    line: &str,
) -> Result<MetaOutcome, CliError> {
    match settings.restricted.command(line) {
        Ok(true) => return Ok(MetaOutcome::Continue),
        Ok(false) => {}
        Err(message) => { write_diagnostic(ctx, &message); return Ok(MetaOutcome::Continue); }
    }
    let (command, plus, arg) = crate::meta::parse(line);
    let arg = arg.trim();
    if matches!(command.as_str(), "if" | "elif" | "else" | "endif") {
        conditional(ctx, settings, &command, &interpolate(arg, &settings.variables));
        return Ok(MetaOutcome::Continue);
    }
    if settings.skipping() {
        return Ok(MetaOutcome::Continue);
    }
    // The `+` modifier (extra columns) is only implemented for `\du` and `\dg`; elsewhere it is refused.
    if plus && !matches!(command.as_str(), "du" | "dg") {
        return Err(CliError::from(pgarbor_common::PgError::unimplemented("CLI-09", &format!("\\{command}+"))));
    }
    if settings.disconnected && reads_the_database(&command) {
        // psql's words: its definition commands fail inside libpq, the others check first.
        let message = if matches!(command.as_str(), "sf" | "sv" | "ef") { "ERROR:  (not available)" } else { NOT_CONNECTED };
        write_diagnostic(ctx, message);
        ctx.failed = true;
        return Ok(MetaOutcome::Continue);
    }
    match command.as_str() {
        "q" | "quit" => Ok(MetaOutcome::Quit),
        "?" => {
            for row in crate::meta::help_lines() {
                ctx.out_line(&row);
            }
            Ok(MetaOutcome::Continue)
        }
        "conninfo" => {
            ctx.out_line(&format!(
                "You are connected to database \"{}\" as user \"{}\" on branch \"{}\" (file {}).",
                session.database_name(), session.user_name(), session.branch_name(), session.database().path().display()
            ));
            Ok(MetaOutcome::Continue)
        }
        "timing" | "x" | "pset" | "a" | "t" | "csv" => {
            shell_display::run(ctx, settings, &command, arg);
            Ok(MetaOutcome::Continue)
        }
        "echo" => {
            ctx.out_line(&interpolate(arg, &settings.variables));
            Ok(MetaOutcome::Continue)
        }
        "set" => {
            set_variable(ctx, settings, &interpolate(arg, &settings.variables));
            Ok(MetaOutcome::Continue)
        }
        "unset" => {
            if arg.is_empty() {
                write_diagnostic(ctx, "\\unset: missing required argument");
            } else {
                settings.variables.remove(arg);
            }
            Ok(MetaOutcome::Continue)
        }
        "i" | "ir" => {
            let target = interpolate(arg, &settings.variables);
            include_script(ctx, session, settings, branch, &target, command == "ir")
        }
        "o" => {
            redirect_output(ctx, arg);
            Ok(MetaOutcome::Continue)
        }
        "du" | "dg" | "dx" | "dT" | "dD" | "dm" | "dE" | "df" => {
            use crate::cmd::shell_describe::{run_listing, Listing};
            let listing = match command.as_str() {
                "du" | "dg" => Listing::Roles,
                "dx" => Listing::Extensions,
                "dT" => Listing::Types,
                "dD" => Listing::Domains,
                "dm" => Listing::MaterializedViews,
                "dE" => Listing::ForeignTables,
                _ => Listing::Functions,
            };
            run_listing(ctx, session, settings, listing, plus, arg)?;
            Ok(MetaOutcome::Continue)
        }
        "sf" | "sv" => {
            use crate::cmd::shell_describe::{show_definition, Definition};
            if arg.is_empty() {
                write_diagnostic(ctx, &format!("\\{command}: missing required argument"));
            } else {
                let definition = if command == "sf" { Definition::Function } else { Definition::View };
                show_definition(ctx, session, definition, arg)?;
            }
            Ok(MetaOutcome::Continue)
        }
        "copy" => {
            crate::copy_io::meta_copy(ctx, session, &interpolate(arg, &settings.variables))?;
            Ok(MetaOutcome::Continue)
        }
        "h" => {
            sql_help(ctx, arg);
            Ok(MetaOutcome::Continue)
        }
        "c" => switch_branch(ctx, session, settings, arg),
        "!" => {
            run_shell_command(ctx, arg);
            Ok(MetaOutcome::Continue)
        }
        "cd" => {
            change_directory(ctx, arg);
            Ok(MetaOutcome::Continue)
        }
        "branch" if arg.is_empty() => {
            ctx.out_line(&format!("Branch: {}", session.branch_name()));
            Ok(MetaOutcome::Continue)
        }
        "branch" if arg == "list" => {
            let branches = session.database().list_branches(false).map_err(CliError::from)?;
            ctx.out_line("Name | Parent | Head | Default");
            for item in branches {
                ctx.out_line(&format!("{} | {} | {} | {}", item.name, item.parent.as_deref().unwrap_or(""), item.head_seq, item.is_default));
            }
            Ok(MetaOutcome::Continue)
        }
        "l" | "dn" | "dt" | "di" | "dv" | "ds" | "d" => {
            use crate::cmd::shell_describe::{describe_relation, run_listing, Listing};
            if command == "d" && !arg.is_empty() {
                describe_relation(ctx, session, arg)?;
                return Ok(MetaOutcome::Continue);
            }
            let listing = match command.as_str() {
                "l" => Listing::Databases,
                "dn" => Listing::Schemas,
                "dt" => Listing::Tables,
                "di" => Listing::Indexes,
                "dv" => Listing::Views,
                "ds" => Listing::Sequences,
                _ => Listing::Relations,
            };
            run_listing(ctx, session, settings, listing, plus, arg)?;
            Ok(MetaOutcome::Continue)
        }
        "e" | "ef" | "save" | "run" | "saved" | "watch" | "export" => {
            shell_tools::run(ctx, session, settings, branch, &command, arg)
        }
        _ => {
            write_diagnostic(ctx, &unknown_command_message(&command));
            if crate::suggest::stderr_extras() {
                if let Some(near) = closest(&command, &crate::meta::all_names()) {
                    write_diagnostic(ctx, &format!("did you mean \\{near}?"));
                }
            }
            // psql adds this only at a prompt.
            if ctx.at.is_empty() && std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                write_diagnostic(ctx, "Try \\? for help.");
            }
            Ok(MetaOutcome::Continue)
        }
    }
}

/// Short SQL syntax help for `\h`: (command, one-line description, syntax). Written for this
/// shell; it covers common statements only, and `\h` says so for anything else.
const SQL_HELP: &[(&str, &str, &str)] = &[
    ("BEGIN", "start a transaction block", "BEGIN [WORK | TRANSACTION]"),
    ("COMMIT", "commit the current transaction", "COMMIT [WORK | TRANSACTION]"),
    ("ROLLBACK", "abort the current transaction", "ROLLBACK [WORK | TRANSACTION]"),
    ("SELECT", "retrieve rows from tables and views", "SELECT [DISTINCT] expression [, ...] [FROM from_item [, ...]] [WHERE condition] [GROUP BY expression [, ...]] [HAVING condition] [ORDER BY expression [ASC | DESC] [, ...]] [LIMIT count] [OFFSET start]"),
    ("INSERT", "create new rows in a table", "INSERT INTO table_name [ ( column_name [, ...] ) ] { VALUES ( expression [, ...] ) [, ...] | query } [RETURNING output_expression [, ...]]"),
    ("UPDATE", "change the values of rows in a table", "UPDATE table_name SET column_name = expression [, ...] [FROM from_item [, ...]] [WHERE condition] [RETURNING output_expression [, ...]]"),
    ("DELETE", "remove rows from a table", "DELETE FROM table_name [WHERE condition] [RETURNING output_expression [, ...]]"),
    ("CREATE TABLE", "define a new table", "CREATE TABLE table_name ( column_name data_type [column_constraint [...]] [, ...] [table_constraint [, ...]] )"),
    ("ALTER TABLE", "change the definition of a table", "ALTER TABLE [IF EXISTS] name action [, ...]"),
    ("DROP TABLE", "remove a table", "DROP TABLE [IF EXISTS] name [, ...] [CASCADE | RESTRICT]"),
    ("CREATE INDEX", "define a new index", "CREATE [UNIQUE] INDEX [name] ON table_name [USING method] ( { column_name | ( expression ) } [, ...] ) [WHERE predicate]"),
    ("CREATE VIEW", "define a new view", "CREATE [OR REPLACE] VIEW name AS query"),
];

/// `\h` lists the commands with help; `\h COMMAND` prints the syntax of one of them.
fn sql_help(ctx: &mut Ctx, arg: &str) {
    if arg.is_empty() {
        ctx.out_line("Available help:");
        for (command, _, _) in SQL_HELP {
            ctx.out_line(&format!("  {command}"));
        }
        return;
    }
    let wanted = arg.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
    match SQL_HELP.iter().find(|(command, _, _)| *command == wanted) {
        Some((command, description, syntax)) => {
            ctx.out_line(&format!("Command:     {command}"));
            ctx.out_line(&format!("Description: {description}"));
            ctx.out_line("Syntax:");
            ctx.out_line(syntax);
        }
        None => {
            ctx.out_line(&format!("No help available for \"{arg}\"."));
            ctx.out_line("Try \\h with no arguments to see available help.");
        }
    }
}

pub(crate) fn pattern_to_regex(pattern: &str) -> String {
    // As psql: unquoted letters fold to lower case, and a quoted part is taken literally.
    let mut out = String::from("^");
    let mut quoted = false;
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                out.push('"');
            }
            '"' => quoted = !quoted,
            '*' if !quoted => out.push_str(".*"),
            '?' if !quoted => out.push('.'),
            c if "\\.+()|{}[]^$*?".contains(c) => { out.push('\\'); out.push(c); }
            c if !quoted => out.push(c.to_ascii_lowercase()),
            c => out.push(c),
        }
    }
    out.push('$');
    out
}

pub(crate) fn sql_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn unknown_command_message(command: &str) -> String {
    format!("invalid command \\{command}")
}

pub(crate) fn write_diagnostic(ctx: &mut Ctx, message: &str) {
    let label = if ctx.at.is_empty() { "" } else { "error: " };
    let _ = writeln!(ctx.err, "{}{label}{message}", ctx.at);
    let _ = ctx.err.flush();
    ctx.failed = true;
}

fn run_query(ctx: &mut Ctx, session: &mut Session, sql: &str, settings: &ShellSettings) -> Result<MetaOutcome, CliError> {
    let started = Instant::now();
    let output = session.simple_query_raw(sql);
    let format = settings.format.unwrap_or(FormatArg::Table);
    for statement in &output.statements {
        crate::render::print_result_with(ctx, session, statement, format, &settings.display)?;
    }
    if let Some(error) = output.error {
        crate::render::print_error_in(ctx, session, sql, &error)?;
    }
    if settings.timing {
        ctx.out_line(&crate::cmd::shell::timing_line(started.elapsed().as_secs_f64() * 1000.0));
    }
    Ok(MetaOutcome::Continue)
}


/// `\if`, `\elif`, `\else` and `\endif`. A block whose condition is not a boolean is skipped to its
/// `\endif`, after the error is printed.
fn conditional(ctx: &mut Ctx, settings: &mut ShellSettings, command: &str, arg: &str) {
    let evaluate = |ctx: &mut Ctx, arg: &str| -> Option<bool> {
        if arg.is_empty() {
            write_diagnostic(ctx, &format!("\\{command}: missing required argument"));
            return None;
        }
        let value = parse_bool(arg);
        if value.is_none() {
            write_diagnostic(ctx, &format!("\\{command}: invalid boolean expression \"{arg}\""));
        }
        value
    };
    match command {
        "if" => {
            let running = !settings.skipping();
            let value = if running { evaluate(ctx, arg) } else { Some(false) };
            settings.conditionals.push(match value {
                Some(value) => Conditional { active: value && running, taken: value || !running, seen_else: false },
                None => Conditional { active: false, taken: true, seen_else: false },
            });
        }
        "elif" => match settings.conditionals.last().copied() {
            None => write_diagnostic(ctx, "\\elif: no matching \\if"),
            Some(block) if block.seen_else => write_diagnostic(ctx, "\\elif: cannot occur after \\else"),
            Some(block) if block.taken => {
                if let Some(top) = settings.conditionals.last_mut() {
                    top.active = false;
                }
            }
            Some(_) => {
                let value = evaluate(ctx, arg);
                if let Some(top) = settings.conditionals.last_mut() {
                    *top = match value {
                        Some(value) => Conditional { active: value, taken: value, seen_else: false },
                        None => Conditional { active: false, taken: true, seen_else: false },
                    };
                }
            }
        },
        "else" => match settings.conditionals.last_mut() {
            None => write_diagnostic(ctx, "\\else: no matching \\if"),
            Some(top) if top.seen_else => write_diagnostic(ctx, "\\else: cannot occur after \\else"),
            Some(top) => *top = Conditional { active: !top.taken, taken: true, seen_else: true },
        },
        _ => {
            if settings.conditionals.pop().is_none() {
                write_diagnostic(ctx, "\\endif: no matching \\if");
            }
        }
    }
}

/// Reads a psql boolean: `true`, `false`, `yes`, `no`, `on`, `off`, `1` or `0`, or an unambiguous
/// prefix of the words (`t`, `f`, `y`, `n`).
pub fn parse_bool(text: &str) -> Option<bool> {
    const WORDS: &[(&str, bool)] = &[("true", true), ("yes", true), ("on", true), ("false", false), ("no", false), ("off", false)];
    let word = text.trim().to_ascii_lowercase();
    if word == "1" {
        return Some(true);
    }
    if word == "0" {
        return Some(false);
    }
    if word.is_empty() {
        return None;
    }
    let mut matches = WORDS.iter().filter(|(name, _)| name.starts_with(word.as_str())).map(|(_, value)| *value);
    let first = matches.next()?;
    if matches.all(|value| value == first) { Some(first) } else { None }
}

/// `\set NAME VALUE` sets a variable, `\set` alone lists them as psql does (`name = 'value'`).
fn set_variable(ctx: &mut Ctx, settings: &mut ShellSettings, arg: &str) {
    if arg.is_empty() {
        for (name, value) in &settings.variables {
            ctx.out_line(&format!("{name} = '{value}'"));
        }
        return;
    }
    let (name, value) = match arg.split_once(char::is_whitespace) {
        Some((name, value)) => (name, value.trim()),
        None => (arg, ""),
    };
    settings.variables.insert(name.to_owned(), value.to_owned());
}

/// `\i FILE` runs the commands of FILE as if they were typed here; `\ir` resolves a relative FILE
/// against the directory of the running script. `\q` ends only the included file, as in psql.
fn include_script(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    branch: &str,
    target: &str,
    relative: bool,
) -> Result<MetaOutcome, CliError> {
    let command = if relative { "\\ir" } else { "\\i" };
    if target.is_empty() {
        write_diagnostic(ctx, &format!("{command}: missing required argument"));
        return Ok(MetaOutcome::Continue);
    }
    if settings.include_depth >= MAX_INCLUDE_DEPTH {
        write_diagnostic(ctx, &format!("{command}: scripts are nested more than {MAX_INCLUDE_DEPTH} levels deep"));
        return Ok(MetaOutcome::Continue);
    }
    let path = include_path(unquote_argument(target), relative, settings.current_script.as_deref());
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            write_diagnostic(ctx, &format!("{}: {}", path.display(), io_reason(&error)));
            return Ok(MetaOutcome::Continue);
        }
    };
    let name = path.display().to_string();
    let previous = settings.current_script.replace(path);
    settings.include_depth += 1;
    let result = crate::cmd::shell::run_lines(ctx, session, settings, branch, &text, Some(&name));
    settings.include_depth -= 1;
    settings.current_script = previous;
    // A script stopped by ON_ERROR_STOP stops the script that included it.
    ctx.failed = matches!(result, Ok(crate::cmd::shell::Flow::Stop));
    result.map(|_| MetaOutcome::Continue)
}

/// The file a `\i` or `\ir` names. Only `\ir` with a relative name looks next to the running script.
pub fn include_path(target: &str, relative: bool, current: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(target);
    match current.and_then(Path::parent) {
        Some(directory) if relative && path.is_relative() => directory.join(path),
        _ => path,
    }
}

/// `\o FILE` sends the output that follows to FILE (created or truncated); `\o` alone returns it to
/// the terminal. A second `\o FILE` closes the first file.
fn redirect_output(ctx: &mut Ctx, target: &str) {
    let _ = ctx.out.flush();
    if target.is_empty() {
        if let Some(stdout) = ctx.saved_out.take() {
            ctx.out = stdout;
        }
        return;
    }
    let path = unquote_argument(target);
    match std::fs::File::create(path) {
        Ok(file) => {
            let previous = std::mem::replace(&mut ctx.out, Box::new(std::io::BufWriter::new(file)));
            if ctx.saved_out.is_none() {
                ctx.saved_out = Some(previous);
            }
        }
        Err(error) => write_diagnostic(ctx, &format!("could not open file \"{path}\": {}", io_reason(&error))),
    }
}

/// `\! COMMAND` runs COMMAND in `sh -c` with the terminal's standard streams; `\!` alone starts the
/// shell. Output from the command goes to the real terminal, as in psql.
fn run_shell_command(ctx: &mut Ctx, command: &str) {
    let _ = ctx.out.flush();
    let mut process = if command.is_empty() {
        Command::new(std::env::var("SHELL").unwrap_or_else(|_| "sh".to_owned()))
    } else {
        let mut process = Command::new("sh");
        process.arg("-c").arg(command);
        process
    };
    if !std::io::stdin().is_terminal() {
        process.stdin(std::process::Stdio::null());
    }
    if let Err(error) = process.status() {
        write_diagnostic(ctx, &format!("could not run command: {}", io_reason(&error)));
    }
}

/// `\cd [DIR]` changes the working directory of the shell; without DIR it goes to `$HOME`.
fn change_directory(ctx: &mut Ctx, target: &str) {
    let target = if target.is_empty() {
        std::env::var("HOME").unwrap_or_else(|_| ".".to_owned())
    } else {
        unquote_argument(target).to_owned()
    };
    if let Err(error) = std::env::set_current_dir(&target) {
        write_diagnostic(ctx, &format!("\\cd: could not change directory to \"{target}\": {}", io_reason(&error)));
    }
}

/// `\c BRANCH` (`\c` alone reconnects to the current branch): the session moves to another branch
/// of this file, and the old session is closed. A branch that cannot be opened is reported: typed at
/// a prompt it leaves the current session, and in a script it ends the script.
fn switch_branch(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, target: &str) -> Result<MetaOutcome, CliError> {
    // psql takes what it needs to connect from the connection it has; after losing it, none works.
    if settings.disconnected {
        write_diagnostic(ctx, "No database connection exists to re-use parameters from");
        ctx.failed = true;
        return Ok(MetaOutcome::Continue);
    }
    let target = if target.is_empty() { session.branch_name() } else { unquote_argument(target).to_owned() };
    let options = pgarbor::SessionOptions {
        user: session.user_name().to_owned(),
        database: session.database_name().to_owned(),
        application_name: "pgarbor shell".to_owned(),
        ..pgarbor::SessionOptions::default()
    };
    match session.database().session(&target, options) {
        Ok(fresh) => {
            let previous = std::mem::replace(session, fresh);
            previous.close();
            ctx.out_line(&format!("You are now connected to branch \"{target}\"."));
        }
        Err(error) => {
            CliError::from(error).render(ctx);
            // As in psql: a script ends when `\c` cannot connect, and nothing after it runs on the old
            // connection. A `\c` typed at a prompt keeps the connection it has.
            if !settings.interactive || settings.reads_a_file() {
                ctx.failed = true;
                settings.connect_failed = true;
                if settings.interactive {
                    // The session stays at its prompt with no connection, so its transaction ends.
                    if session.txn_status() != pgarbor::TxnStatus::Idle {
                        session.simple_query_raw("rollback");
                    }
                    settings.disconnected = true;
                }
            }
        }
    }
    Ok(MetaOutcome::Continue)
}

/// Strips one pair of matching surrounding quotes from a file argument.
fn unquote_argument(text: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = text.strip_prefix(quote).and_then(|rest| rest.strip_suffix(quote)) {
            return inner;
        }
    }
    text
}

/// An I/O error without Rust's `(os error N)` suffix, the way psql prints `strerror` text.
fn io_reason(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.find(" (os error") {
        Some(index) => text[..index].to_owned(),
        None => text,
    }
}

/// Replaces psql-style variable references in SQL or backslash arguments: `:name`, `:'name'` (a
/// string literal), `:"name"` (a quoted identifier) and `:{?name}` (TRUE or FALSE). Text inside
/// quotes, dollar quotes and comments is left alone, `::` is a cast, and a name that is not set
/// stays as typed.
pub fn interpolate(text: &str, variables: &BTreeMap<String, String>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        let next = chars.get(at + 1).copied();
        let end = match (c, next) {
            ('\'' | '"', _) => Some(find_closing(&chars, at + 1, c)),
            ('e' | 'E', Some('\'')) if at == 0 || !is_word(chars[at - 1]) => Some(escape_string_end(&chars, at + 1)),
            ('-', Some('-')) => Some(chars[at..].iter().position(|&ch| ch == '\n').map_or(chars.len(), |p| at + p)),
            ('/', Some('*')) => Some(block_comment_end(&chars, at)),
            ('$', _) => dollar_quote_end(&chars, at),
            (':', Some(':')) => {
                out.push_str("::");
                at += 2;
                continue;
            }
            (':', _) => match variable_reference(&chars[at..], variables) {
                Some((value, length)) => {
                    out.push_str(&value);
                    at += length;
                    continue;
                }
                None => None,
            },
            _ => None,
        };
        match end {
            Some(end) => {
                out.extend(&chars[at..end]);
                at = end;
            }
            None => {
                out.push(c);
                at += 1;
            }
        }
    }
    out
}

/// Index just past the quote that closes a quoted run opened before `from`, or the end of text.
fn find_closing(chars: &[char], from: usize, quote: char) -> usize {
    chars[from..].iter().position(|&ch| ch == quote).map_or(chars.len(), |p| from + p + 1)
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Index of the first occurrence of `needle` at or after `from`.
fn find_text(chars: &[char], from: usize, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    (from..chars.len()).find(|&i| chars[i..].starts_with(&needle))
}

/// The index just past the escape string (`E'...'`) whose opening quote is at `quote`: a backslash takes the
/// next character with it, so `E'it\'s'` does not close at the escaped quote.
fn escape_string_end(chars: &[char], quote: usize) -> usize {
    let mut i = quote + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '\'' if chars.get(i + 1) == Some(&'\'') => i += 2,
            '\'' => return i + 1,
            _ => i += 1,
        }
    }
    chars.len()
}

/// The index just past the block comment that opens at `at`. Block comments nest, as in PostgreSQL.
fn block_comment_end(chars: &[char], at: usize) -> usize {
    let mut depth = 0usize;
    let mut i = at;
    while i < chars.len() {
        if chars[i..].starts_with(&['/', '*']) {
            depth += 1;
            i += 2;
        } else if chars[i..].starts_with(&['*', '/']) {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    chars.len()
}

/// If a dollar quote (`$$` or `$tag$`) opens at `at`, the index just past its closing delimiter.
fn dollar_quote_end(chars: &[char], at: usize) -> Option<usize> {
    if at > 0 && is_word(chars[at - 1]) {
        return None;
    }
    let mut close = at + 1;
    while chars.get(close).is_some_and(|&ch| is_word(ch)) {
        close += 1;
    }
    if chars.get(close) != Some(&'$') || chars.get(at + 1).is_some_and(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let delimiter: String = chars[at..=close].iter().collect();
    Some(find_text(chars, close + 1, &delimiter).map_or(chars.len(), |p| p + delimiter.chars().count()))
}

/// Parses the variable reference at the start of `rest` (which begins with `:`). Returns the text
/// to put in its place and how many characters the reference used.
fn variable_reference(rest: &[char], variables: &BTreeMap<String, String>) -> Option<(String, usize)> {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let word_at = |from: usize| -> String {
        rest[from.min(rest.len())..].iter().take_while(|&&ch| is_word(ch)).collect()
    };
    match rest.get(1)? {
        '{' if rest.get(2) == Some(&'?') => {
            let close = rest.iter().position(|&ch| ch == '}')?;
            let name: String = rest[3..close].iter().collect();
            if name.is_empty() || !name.chars().all(is_word) {
                return None;
            }
            let flag = if variables.contains_key(&name) { "TRUE" } else { "FALSE" };
            Some((flag.to_owned(), close + 1))
        }
        quote @ ('\'' | '"') => {
            let name = word_at(2);
            let after = 2 + name.chars().count();
            if name.is_empty() || rest.get(after) != Some(quote) {
                return None;
            }
            let value = variables.get(&name)?;
            let text = if *quote == '\'' {
                format!("'{}'", value.replace('\'', "''"))
            } else {
                format!("\"{}\"", value.replace('"', "\"\""))
            };
            Some((text, after + 1))
        }
        first if is_word(*first) => {
            let name = word_at(1);
            let value = variables.get(&name)?;
            Some((value.clone(), 1 + name.chars().count()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{include_path, interpolate, parse_bool, pattern_to_regex, unknown_command_message};
    use crate::meta::{all_names, help_lines};
    use super::closest;

    #[test]
    fn booleans_follow_psql_words_and_prefixes() {
        assert_eq!(parse_bool("On"), Some(true));
        assert_eq!(parse_bool("f"), Some(false));
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool("o"), None);
        assert_eq!(parse_bool("maybe"), None);
    }
    use std::collections::BTreeMap;
    use std::path::Path;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn interpolation_substitutes_plain_quoted_and_flag_forms() {
        let v = vars(&[("t", "users"), ("who", "O'Neil"), ("col", "a b")]);
        assert_eq!(interpolate("select * from :t", &v), "select * from users");
        assert_eq!(interpolate("select :'who'", &v), "select 'O''Neil'");
        assert_eq!(interpolate("select :\"col\"", &v), "select \"a b\"");
        assert_eq!(interpolate("select :{?t}, :{?nope}", &v), "select TRUE, FALSE");
    }

    #[test]
    fn interpolation_leaves_quotes_comments_casts_and_unset_names_alone() {
        let v = vars(&[("t", "x")]);
        assert_eq!(interpolate("select ':t', \":t\" -- :t\n, :t", &v), "select ':t', \":t\" -- :t\n, x");
        assert_eq!(interpolate("/* :t */ select 1::int, :missing", &v), "/* :t */ select 1::int, :missing");
        assert_eq!(interpolate("select $$:t$$, $f$ :t $f$, :t", &v), "select $$:t$$, $f$ :t $f$, x");
    }

    #[test]
    fn include_path_resolves_relative_only_for_ir_inside_a_script() {
        let script = Path::new("/work/run/main.sql");
        assert_eq!(include_path("part.sql", true, Some(script)), Path::new("/work/run/part.sql"));
        assert_eq!(include_path("part.sql", false, Some(script)), Path::new("part.sql"));
        assert_eq!(include_path("/abs/x.sql", true, Some(script)), Path::new("/abs/x.sql"));
        assert_eq!(include_path("part.sql", true, None), Path::new("part.sql"));
    }

    #[test]
    fn help_lists_every_supported_command_once() {
        let rows: Vec<String> = help_lines().collect();
        let mut listed: Vec<&str> = rows.iter().filter_map(|row| row.split_whitespace().next()).collect();
        listed.sort_unstable();
        let mut expected = vec![
            "\\?",
            "\\!",
            "\\branch",
            "\\c",
            "\\cd",
            "\\conninfo",
            "\\copy",
            "\\d",
            "\\dD",
            "\\dE",
            "\\df",
            "\\dm",
            "\\dn",
            "\\dt",
            "\\di",
            "\\ds",
            "\\dT",
            "\\dv",
            "\\du",
            "\\dx",
            "\\echo",
            "\\h",
            "\\i",
            "\\if",
            "\\ir",
            "\\l",
            "\\o",
            "\\q",
            "\\set",
            "\\sf",
            "\\sv",
            "\\timing",
            "\\unset",
            "\\x",
            "\\a",
            "\\pset",
            "\\t",
            "\\csv",
            "\\e",
            "\\ef",
            "\\export",
            "\\run",
            "\\save",
            "\\saved",
            "\\watch",
            "\\restrict",
            "\\unrestrict",
        ];
        expected.sort_unstable();
        assert_eq!(listed, expected);
    }

    #[test]
    fn pattern_conversion_escapes_regex_syntax() {
        assert_eq!(pattern_to_regex("foo*"), "^foo.*$");
        assert_eq!(pattern_to_regex("a?b"), "^a.b$");
        assert_eq!(pattern_to_regex("a+b"), "^a\\+b$");
        assert_eq!(pattern_to_regex("public.foo"), "^public\\.foo$");
    }

    #[test]
    fn unknown_command_diagnostic() {
        assert_eq!(unknown_command_message("foo"), "invalid command \\foo");
    }

    #[test]
    fn mistyped_command_suggests_the_nearest_command() {
        assert_eq!(closest("dtt", &all_names()).as_deref(), Some("dt"));
        assert_eq!(closest("conninfo", &all_names()), None);
        assert_eq!(closest("qq", &all_names()).as_deref(), Some("q"));
    }
}

#[cfg(test)]
mod interpolation_tests {
    use super::interpolate;
    use std::collections::BTreeMap;

    #[test]
    fn an_escape_string_and_a_nested_comment_keep_their_variables_as_psql_does() {
        // PostgreSQL 18.6, psql with \set v 1: the backslash-quote does not close E'...', and the comment
        // nests, so :v is substituted only after the comment has closed.
        let vars = BTreeMap::from([("v".to_owned(), "1".to_owned())]);
        assert_eq!(interpolate("SELECT E'it\\'s :v' AS s, :v AS n", &vars), "SELECT E'it\\'s :v' AS s, 1 AS n");
        assert_eq!(interpolate("/* outer /* inner */ :v */ SELECT :v", &vars), "/* outer /* inner */ :v */ SELECT 1");
        // A name that ends in e is an identifier, so the quote after it is a standard string.
        assert_eq!(interpolate("SELECT ne':v', :v", &vars), "SELECT ne':v', 1");
    }
}
