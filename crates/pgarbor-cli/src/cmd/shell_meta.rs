//! Backslash commands of the shell (lease CLI-09). Text-level reimplementation of the useful part of
//! `psql` (`psql/command.c`, `psql/describe.c`); all catalog access is plain SQL through the session.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use crate::suggest::closest;

use pgarbor::Session;

use crate::cli::FormatArg;
use crate::cmd::shell_echo;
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
    /// psql `-q`: the messages of `\pset` and the other settings are not printed.
    pub quiet: bool,
    /// psql `-e` / `-E` / `-a` / `-b`: echo queries, hidden queries, input lines, failed commands.
    pub echo_queries: bool,
    pub echo_hidden: bool,
    pub echo_all: bool,
    pub echo_errors: bool,
    /// `\setenv` values: `Some` sets the variable, `None` unsets it, for `\getenv` and `\!`.
    pub env: BTreeMap<String, Option<String>>,
    /// psql `-s` (single step) and `-S` (newline ends a statement).
    pub single_step: bool,
    pub single_line: bool,
    /// The query most recently sent, as psql keeps it: a send command with no statement before it
    /// sends this again.
    pub previous_query: Option<String>,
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
        "conninfo" | "du" | "dg" | "dx" | "dT" | "dD" | "dm" | "dE" | "df" | "dp" | "z" | "ddp" | "dy" | "sf" | "sv" | "ef" | "copy"
            | "branch" | "l" | "dn" | "dt" | "di" | "dv" | "ds" | "d"
    )
}

/// Deepest `\i` nesting before the command refuses (a script that includes itself).
pub const MAX_INCLUDE_DEPTH: u32 = 64;

#[path = "shell_meta_branch.rs"]
mod shell_meta_branch;
#[path = "shell_meta_io.rs"]
mod shell_meta_io;

use self::shell_meta_branch::run_branch_meta;
use self::shell_meta_io::{
    change_directory, include_script, redirect_output, run_shell_command,
    substitute_backticks, switch_branch,
};
pub use self::shell_meta_io::{include_path, interpolate};
pub(crate) use self::shell_meta_io::close_output;
#[cfg(test)]
use self::shell_meta_io::first_line_when_disconnected;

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
    // psql evaluates backticks in the argument before anything reads it, but not in a skipped branch.
    let substituted;
    let arg = if arg.contains('`') && !settings.skipping() {
        substituted = substitute_backticks(ctx, settings, arg, shell_echo::splits_words(&command));
        substituted.as_str()
    } else {
        arg
    };
    // The `S` modifier (system objects too) follows the kind letters: `\dtS`, `\dS`, `\zS`.
    let system = (command.len() >= 2 && command.len() <= 4 && command.starts_with('d') && command.ends_with('S'))
        || command == "zS";
    let command = if system { command[..command.len() - 1].to_owned() } else { command };
    if matches!(command.as_str(), "if" | "elif" | "else" | "endif") {
        conditional(ctx, settings, &command, &interpolate(arg, &settings.variables));
        return Ok(MetaOutcome::Continue);
    }
    if settings.skipping() {
        return Ok(MetaOutcome::Continue);
    }
    ctx.echo_hidden = crate::cmd::shell_log::echo_hidden_on(settings);
    if !crate::cmd::shell_describe_ext::validate_modifiers(ctx, &command, plus, system) {
        return Ok(MetaOutcome::Continue);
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
        "echo" | "qecho" => {
            // \qecho writes to the query output (\o), \echo to standard output.
            let (text, newline) = shell_echo::echo_text(&interpolate(arg, &settings.variables));
            let _ = write!(ctx.out, "{text}{}", if newline { "\n" } else { "" });
            let _ = ctx.out.flush();
            Ok(MetaOutcome::Continue)
        }
        "warn" => {
            let (text, newline) = shell_echo::echo_text(&interpolate(arg, &settings.variables));
            let _ = write!(ctx.err, "{text}{}", if newline { "\n" } else { "" });
            Ok(MetaOutcome::Continue)
        }
        "setenv" => {
            let words = shell_echo::words(&interpolate(arg, &settings.variables));
            match words.as_slice() {
                [] => write_diagnostic(ctx, "\\setenv: missing required argument"),
                [name] => { settings.env.insert(name.clone(), None); }
                [name, value] => { settings.env.insert(name.clone(), Some(value.clone())); }
                _ => write_diagnostic(ctx, "\\setenv: too many arguments"),
            }
            Ok(MetaOutcome::Continue)
        }
        "getenv" => {
            let words = shell_echo::words(&interpolate(arg, &settings.variables));
            match words.as_slice() {
                [var, env] => {
                    let value = match settings.env.get(env) {
                        Some(value) => value.clone(),
                        None => std::env::var(env).ok(),
                    };
                    if let Some(value) = value {
                        settings.variables.insert(var.clone(), value);
                    }
                }
                _ => write_diagnostic(ctx, "\\getenv: missing required argument"),
            }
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
            redirect_output(ctx, settings, arg);
            Ok(MetaOutcome::Continue)
        }
        "du" | "dg" | "dx" | "dT" | "dD" | "dm" | "dE" | "df" | "dp" | "z" | "ddp" | "dy" => {
            use crate::cmd::shell_describe::{run_listing, Listing};
            let listing = match command.as_str() {
                "du" | "dg" => Listing::Roles,
                "dx" => Listing::Extensions,
                "dT" => Listing::Types,
                "dD" => Listing::Domains,
                "dm" => Listing::MaterializedViews,
                "dp" | "z" => Listing::Privileges,
                "ddp" => Listing::DefaultPrivileges,
                "dy" => Listing::EventTriggers,
                "dE" => Listing::ForeignTables,
                _ => Listing::Functions,
            };
            run_listing(ctx, session, settings, listing, plus, system, arg)?;
            Ok(MetaOutcome::Continue)
        }
        "sf" | "sv" => {
            use crate::cmd::shell_describe::{show_definition, Definition};
            if arg.is_empty() {
                write_diagnostic(ctx, &format!("\\{command}: missing required argument"));
            } else {
                let definition = if command == "sf" { Definition::Function } else { Definition::View };
                show_definition(ctx, session, definition, arg, plus)?;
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
            run_shell_command(ctx, settings, arg);
            Ok(MetaOutcome::Continue)
        }
        "cd" => {
            change_directory(ctx, arg);
            Ok(MetaOutcome::Continue)
        }
        "branch" => run_branch_meta(ctx, session, settings, arg),
        "l" | "dn" | "dt" | "di" | "dv" | "ds" | "d" => {
            use crate::cmd::shell_describe::{describe_relation, run_listing, Listing};
            if command == "d" && !arg.is_empty() && !(system && arg.contains(['*', '?', '['])) {
                describe_relation(ctx, session, arg, plus)?;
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
            run_listing(ctx, session, settings, listing, plus, system, arg)?;
            Ok(MetaOutcome::Continue)
        }
        "e" | "ef" | "save" | "run" | "saved" | "watch" | "export" => {
            shell_tools::run(ctx, session, settings, branch, &command, arg)
        }
        _ => {
            write_diagnostic(ctx, &unknown_command_message(&command));
            if crate::suggest::stderr_extras()
                && let Some(near) = closest(&command, &crate::meta::all_names()) {
                    write_diagnostic(ctx, &format!("did you mean \\{near}?"));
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
    write_message(ctx, message);
    ctx.failed = true;
}

/// An error message that does not fail the command, as psql's `ParseVariableBool` complaint about a
/// `\if` value does not: the script goes on, and `ON_ERROR_STOP` does not end it.
fn write_message(ctx: &mut Ctx, message: &str) {
    let label = if ctx.at.is_empty() { "" } else { "error: " };
    let _ = writeln!(ctx.err, "{}{label}{message}", ctx.at);
    let _ = ctx.err.flush();
}


/// `\if`, `\elif`, `\else` and `\endif`. A condition that is not a boolean is a complaint and counts as false.
fn conditional(ctx: &mut Ctx, settings: &mut ShellSettings, command: &str, arg: &str) {
    // psql evaluates the expression as a boolean: a value that is not one is a complaint, and the block is false.
    let evaluate = |ctx: &mut Ctx, arg: &str| -> Option<bool> {
        let value = parse_bool(arg);
        if value.is_none() {
            write_message(ctx, &format!("unrecognized value \"{arg}\" for \"\\{command} expression\": Boolean expected"));
        }
        value
    };
    match command {
        "if" => {
            let running = !settings.skipping();
            let value = if running { evaluate(ctx, arg) } else { Some(false) };
            settings.conditionals.push(match value {
                Some(value) => Conditional { active: value && running, taken: value || !running, seen_else: false },
                None => Conditional { active: false, taken: false, seen_else: false },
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
                        None => Conditional { active: false, taken: false, seen_else: false },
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
    // The words after the name are joined with no space between them, as psql reads a `\set` value. A bare
    // ON_ERROR_STOP turns it on.
    let words = shell_echo::words(arg);
    let Some((name, parts)) = words.split_first() else { return };
    let value = crate::pset::bool_substitute(name, parts.concat());
    // psql's hook for ON_ERROR_STOP refuses a value that is not a boolean and leaves the variable as it was.
    if name == "ON_ERROR_STOP" && crate::pset::parse_bool(&value, Some(name)).is_none() {
        let _ = writeln!(ctx.err, "unrecognized value \"{value}\" for \"{name}\": Boolean expected");
        ctx.failed = true;
        return;
    }
    settings.variables.insert(name.clone(), value);
}

/// Strips one pair of matching surrounding quotes from a file argument.
pub(crate) fn unquote_argument(text: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = text.strip_prefix(quote).and_then(|rest| rest.strip_suffix(quote)) {
            return inner;
        }
    }
    text
}

/// An I/O error without Rust's `(os error N)` suffix, the way psql prints `strerror` text.
pub(crate) fn io_reason(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.find(" (os error") {
        Some(index) => text[..index].to_owned(),
        None => text,
    }
}

#[cfg(test)]
#[path = "shell_meta_tests.rs"]
mod shell_meta_tests;
