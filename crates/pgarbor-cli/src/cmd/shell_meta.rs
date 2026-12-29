//! Backslash commands of the shell (lease CLI-09). Text-level reimplementation of the useful part of
//! `psql` (`psql/command.c`, `psql/describe.c`); all catalog access is plain SQL through the session.
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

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
    /// psql `-e`: each query is printed before it is sent.
    pub echo_queries: bool,
    /// psql `-a`: each input line is printed as it is read.
    pub echo_all: bool,
    /// psql `-b`: a failed command is printed after its error.
    pub echo_errors: bool,
    /// `\setenv` values: `Some` sets the variable, `None` unsets it, for `\getenv` and `\!`.
    pub env: BTreeMap<String, Option<String>>,
    /// psql `-s`: each query waits for a line on standard input before it is sent.
    pub single_step: bool,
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
    // The `S` modifier (system objects too) follows the kind letters: `\dtS`, `\dS`.
    let system = command.len() >= 2 && command.len() <= 3 && command.starts_with('d') && command.ends_with('S');
    let command = if system { command[..command.len() - 1].to_owned() } else { command };
    if matches!(command.as_str(), "if" | "elif" | "else" | "endif") {
        conditional(ctx, settings, &command, &interpolate(arg, &settings.variables));
        return Ok(MetaOutcome::Continue);
    }
    if settings.skipping() {
        return Ok(MetaOutcome::Continue);
    }
    // The `+` modifier (extra columns) is only implemented for `\du` and `\dg`; elsewhere it is refused.
    if system && (!matches!(command.as_str(), "dt" | "dv" | "di" | "ds" | "dm" | "d") || (command == "d" && !arg.is_empty())) {
        return Err(CliError::from(pgarbor_common::PgError::unimplemented("CLI-09", "the S modifier on this command")));
    }
    if plus && !matches!(command.as_str(), "du" | "dg" | "d" | "dt" | "dv" | "di" | "ds" | "dm" | "dn" | "dy") {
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
            if command == "d" && !arg.is_empty() {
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

/// `\branch [list|tree|create|switch|delete|diff|undo ...]` inside `pgarbor shell`.
fn run_branch_meta(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    arg: &str,
) -> Result<MetaOutcome, CliError> {
    let words = shell_echo::words(&interpolate(arg, &settings.variables));
    let current = session.branch_name().to_owned();
    let Some((sub, rest)) = words.split_first() else {
        ctx.out_line(&format!("Branch: {current}"));
        return Ok(MetaOutcome::Continue);
    };
    match sub.as_str() {
        "list" => {
            let branches = session.database().list_branches(true).map_err(CliError::from)?;
            ctx.out_line("Name | Parent | Head | Default | Current");
            for item in branches {
                let name = if item.deleted {
                    format!("{} [deleted]", item.name)
                } else {
                    item.name.clone()
                };
                let is_current = !item.deleted && item.name == current;
                let marker = if is_current { "*" } else { "" };
                ctx.out_line(&format!(
                    "{name} | {} | {} | {} | {marker}",
                    item.parent.as_deref().unwrap_or(""),
                    item.head_seq,
                    item.is_default,
                ));
            }
            Ok(MetaOutcome::Continue)
        }
        "tree" => {
            use crate::cmd::branch::tree;
            let branches = session.database().list_branches(true).map_err(CliError::from)?;
            let nodes: Vec<tree::Node> = branches
                .into_iter()
                .map(|b| {
                    let mut marks = Vec::new();
                    if b.is_default { marks.push("*"); }
                    if !b.deleted && b.name == current { marks.push("[current]"); }
                    if b.deleted { marks.push("[deleted]"); }
                    tree::Node {
                        name: b.name,
                        parent: b.parent,
                        marks: marks.join(" "),
                    }
                })
                .collect();
            let glyphs = tree::glyphs_for(ctx.terminal, tree::locale_from_env().as_deref());
            let rendered = tree::render_styled(&nodes, glyphs, ctx.color_out);
            if !rendered.is_empty() {
                ctx.out_line(&rendered);
            }
            Ok(MetaOutcome::Continue)
        }
        "create" => {
            let (name, from) = match rest {
                [name] => (name.as_str(), current.as_str()),
                [name, from] => (name.as_str(), from.as_str()),
                _ => {
                    write_diagnostic(ctx, "usage: \\branch create NAME [FROM]");
                    return Ok(MetaOutcome::Continue);
                }
            };
            match session.database().create_branch(name, from) {
                Ok(info) => {
                    ctx.out_line(&format!(
                        "Created branch \"{}\" from \"{from}\" (id {}).",
                        info.name, info.id
                    ));
                }
                Err(error) => {
                    CliError::from(error).render(ctx);
                    ctx.failed = true;
                }
            }
            Ok(MetaOutcome::Continue)
        }
        "switch" => {
            let [name] = rest else {
                write_diagnostic(ctx, "usage: \\branch switch NAME");
                return Ok(MetaOutcome::Continue);
            };
            switch_branch(ctx, session, settings, name)
        }
        "delete" => {
            let [name] = rest else {
                write_diagnostic(ctx, "usage: \\branch delete NAME");
                return Ok(MetaOutcome::Continue);
            };
            if name == &current {
                write_diagnostic(
                    ctx,
                    "cannot delete the current branch; switch to another branch first",
                );
                return Ok(MetaOutcome::Continue);
            }
            let branches = session.database().list_branches(false).map_err(CliError::from)?;
            let Some(info) = branches.iter().find(|b| b.name == *name) else {
                write_diagnostic(ctx, &format!("branch \"{name}\" does not exist"));
                return Ok(MetaOutcome::Continue);
            };
            if info.is_default {
                write_diagnostic(
                    ctx,
                    "cannot delete the default branch; change the default branch first",
                );
                return Ok(MetaOutcome::Continue);
            }
            if let Some(id) = pgarbor_common::BranchId::parse(&info.id) {
                if session.database().engine().branches().is_protected(&id).unwrap_or(false) {
                    write_diagnostic(
                        ctx,
                        &format!(
                            "cannot delete protected branch \"{name}\" (run: pgarbor branch unprotect {name})"
                        ),
                    );
                    return Ok(MetaOutcome::Continue);
                }
            }
            match session.database().delete_branch(name, false) {
                Ok(_) => {
                    ctx.out_line(&format!(
                        "Deleted branch \"{name}\" (data retained; restore with: pgarbor branch restore {name})."
                    ));
                }
                Err(error) => {
                    CliError::from(error).render(ctx);
                    ctx.failed = true;
                }
            }
            Ok(MetaOutcome::Continue)
        }
        "diff" => {
            let (base, label) = match rest {
                [] => (pgarbor::DiffBase::ForkPoint, "the fork point".to_string()),
                [against] => (
                    pgarbor::DiffBase::Branch(pgarbor_branches::BranchRef::name(against.clone())),
                    format!("branch \"{against}\""),
                ),
                _ => {
                    write_diagnostic(ctx, "usage: \\branch diff [AGAINST]");
                    return Ok(MetaOutcome::Continue);
                }
            };
            match session.database().diff_branch(&current, &base) {
                Ok(diff) => {
                    ctx.out_line(&format!(
                        "schema of \"{}\" (commit {}) compared with {label} (commit {})",
                        diff.branch, diff.head_seq, diff.base_seq
                    ));
                    if diff.schema.is_empty() {
                        ctx.out_line("no schema changes");
                    } else {
                        for line in pgarbor::render_diff(&diff.schema).lines() {
                            ctx.out_line(&crate::style::diff_line(ctx.color_out, line));
                        }
                    }
                }
                Err(error) => {
                    let no_fork = base == pgarbor::DiffBase::ForkPoint
                        && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
                    let mut cli = CliError::from(error);
                    if no_fork {
                        cli.hint = Some("pass a branch name: \\branch diff AGAINST".to_string());
                    }
                    cli.render(ctx);
                    ctx.failed = true;
                }
            }
            Ok(MetaOutcome::Continue)
        }
        "undo" => run_branch_undo(ctx, session, settings, &current, rest),
        other => {
            write_diagnostic(
                ctx,
                &format!(
                    "unknown \\branch subcommand \"{other}\"; expected list, tree, create, switch, delete, diff or undo"
                ),
            );
            Ok(MetaOutcome::Continue)
        }
    }
}

fn run_branch_undo(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    current: &str,
    rest: &[String],
) -> Result<MetaOutcome, CliError> {
    let branches = session.database().list_branches(false).map_err(CliError::from)?;
    let current_info = branches.iter().find(|b| b.name == current);
    let undo_prefix = format!("{current}-undo-");
    let undo_branches: Vec<String> = branches
        .iter()
        .filter(|b| b.name.starts_with(&undo_prefix))
        .map(|b| b.name.clone())
        .collect();
    let snapshots = current_info.map(|b| b.snapshots.clone()).unwrap_or_default();

    let Some(target) = rest.first() else {
        if snapshots.is_empty() && undo_branches.is_empty() {
            ctx.out_line(&format!("No snapshots or undo branches found for \"{current}\"."));
            ctx.out_line(&format!(
                "Hint: save a snapshot with: pgarbor branch snapshot create {current} <label>"
            ));
            ctx.out_line(&format!(
                "Hint: to rewind to the fork point: pgarbor branch reset {current} --to-fork --yes"
            ));
            return Ok(MetaOutcome::Continue);
        }
        if let Some(latest_snap) = snapshots.last() {
            ctx.out_line(&format!("Latest snapshot on \"{current}\": \"{latest_snap}\""));
            ctx.out_line(&format!(
                "Hint: run \\branch undo {latest_snap} or: pgarbor branch reset {current} --to-snapshot {latest_snap} --yes"
            ));
        }
        if let Some(latest_undo) = undo_branches.last() {
            ctx.out_line(&format!("Latest undo branch for \"{current}\": \"{latest_undo}\""));
            ctx.out_line(&format!("Hint: run \\branch undo {latest_undo} (switches without discarding changes)"));
        }
        return Ok(MetaOutcome::Continue);
    };
    if rest.len() > 1 {
        write_diagnostic(ctx, "usage: \\branch undo [SNAPSHOT_OR_BRANCH]");
        return Ok(MetaOutcome::Continue);
    }
    // Switching to an existing undo branch (or any other active branch) is non-destructive.
    if branches.iter().any(|b| b.name == *target) {
        return switch_branch(ctx, session, settings, target);
    }
    if !snapshots.iter().any(|s| s == target) {
        write_diagnostic(
            ctx,
            &format!("no snapshot or undo branch \"{target}\" found for \"{current}\""),
        );
        if let Some(latest_snap) = snapshots.last() {
            ctx.out_line(&format!("Hint: latest snapshot is \"{latest_snap}\""));
        }
        if let Some(latest_undo) = undo_branches.last() {
            ctx.out_line(&format!("Hint: latest undo branch is \"{latest_undo}\""));
        }
        return Ok(MetaOutcome::Continue);
    }
    if let Some(id) = current_info.and_then(|b| pgarbor_common::BranchId::parse(&b.id)) {
        if session.database().engine().branches().is_protected(&id).unwrap_or(false) {
            write_diagnostic(
                ctx,
                &format!(
                    "cannot rewind protected branch \"{current}\" (run: pgarbor branch unprotect {current})"
                ),
            );
            return Ok(MetaOutcome::Continue);
        }
    }
    let Some(parking_branch) = branches
        .iter()
        .find(|b| b.name != current)
        .map(|b| b.name.clone())
    else {
        write_diagnostic(
            ctx,
            &format!(
                "cannot rewind the only active branch \"{current}\" while this session holds it open"
            ),
        );
        ctx.out_line(&format!(
            "Hint: pgarbor branch reset {current} --to-snapshot {target} --yes"
        ));
        return Ok(MetaOutcome::Continue);
    };
    let db = session.database().clone();
    let session_opts = pgarbor::SessionOptions {
        user: session.user_name().to_owned(),
        database: session.database_name().to_owned(),
        application_name: "pgarbor shell".to_owned(),
        ..pgarbor::SessionOptions::default()
    };
    let parking = match db.session(&parking_branch, session_opts.clone()) {
        Ok(s) => s,
        Err(error) => {
            CliError::from(error).render(ctx);
            ctx.failed = true;
            return Ok(MetaOutcome::Continue);
        }
    };
    let old = std::mem::replace(session, parking);
    old.close();
    let recovery = format!("{current}-before-undo-{}", crate::humanize::now_unix_ms());
    let reset_res = db.reset_branch_with_recovery(
        current,
        pgarbor_branches::ResetTarget::Snapshot(target.clone()),
        Some(&recovery),
        false,
    );
    match db.session(current, session_opts) {
        Ok(restored) => {
            let park = std::mem::replace(session, restored);
            park.close();
        }
        Err(error) => {
            settings.disconnected = true;
            CliError::from(error).render(ctx);
            ctx.failed = true;
            return Ok(MetaOutcome::Continue);
        }
    }
    match reset_res {
        Ok(info) => {
            ctx.out_line(&format!(
                "Rewound branch \"{current}\" to snapshot \"{target}\" (head commit {}, recovery snapshot \"{recovery}\").",
                info.head_seq
            ));
        }
        Err(error) => {
            CliError::from(error).render(ctx);
            ctx.failed = true;
        }
    }
    Ok(MetaOutcome::Continue)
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
    let was_disconnected = settings.disconnected;
    let slice = if was_disconnected { first_line_when_disconnected(&text) } else { &text };
    let name = path.display().to_string();
    let previous = settings.current_script.replace(path);
    settings.include_depth += 1;
    let result = crate::cmd::shell::run_lines(ctx, session, settings, branch, slice, Some(&name));
    settings.include_depth -= 1;
    settings.current_script = previous;
    // A script stopped by ON_ERROR_STOP stops the script that included it. While disconnected,
    // preserve the single command's failure flag as well.
    let failed = ctx.failed;
    ctx.failed = matches!(result, Ok(crate::cmd::shell::Flow::Stop)) || (was_disconnected && failed);
    result.map(|_| MetaOutcome::Continue)
}

/// When a session has no connection, `psql`'s `\i` stops after the first non-empty line:
/// leading blank lines are skipped, a backslash command or complete statement runs once, and an
/// incomplete line (such as a comment or unfinished query) is discarded without sending it.
fn first_line_when_disconnected(text: &str) -> &str {
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        end += line.len();
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with('\\') || trimmed.ends_with(';') {
                return &text[..end];
            }
            return "";
        }
    }
    text
}

/// The file a `\i` or `\ir` names. Only `\ir` with a relative name looks next to the running script.
pub fn include_path(target: &str, relative: bool, current: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(target);
    match current.and_then(Path::parent) {
        Some(directory) if relative && path.is_relative() => directory.join(path),
        _ => path,
    }
}

/// `\o FILE` sends the output that follows to FILE (created or truncated); `\o |COMMAND` pipes it
/// into `sh -c COMMAND`; `\o` alone returns it to the terminal. A new `\o` closes the one before.
/// Closing a pipe waits for its command and sets SHELL_ERROR and SHELL_EXIT_CODE, as psql does.
fn redirect_output(ctx: &mut Ctx, settings: &mut ShellSettings, target: &str) {
    close_output(ctx, settings);
    if target.is_empty() {
        return;
    }
    if let Some(command) = target.strip_prefix('|') {
        let spawned = Command::new("sh").arg("-c").arg(command).stdin(std::process::Stdio::piped()).spawn();
        match spawned {
            Ok(mut child) => match child.stdin.take() {
                Some(stdin) => {
                    ctx.saved_out = Some(std::mem::replace(&mut ctx.out, Box::new(stdin)));
                    ctx.pipe = Some(child);
                }
                None => write_diagnostic(ctx, &format!("could not open a pipe to \"{command}\"")),
            },
            Err(error) => write_diagnostic(ctx, &format!("could not run command \"{command}\": {}", io_reason(&error))),
        }
        return;
    }
    let path = unquote_argument(target);
    match std::fs::File::create(path) {
        Ok(file) => ctx.saved_out = Some(std::mem::replace(&mut ctx.out, Box::new(std::io::BufWriter::new(file)))),
        Err(error) => write_diagnostic(ctx, &format!("could not open file \"{path}\": {}", io_reason(&error))),
    }
}

/// Returns the output to the terminal and finishes any `\o |COMMAND` pipe: dropping its stdin lets
/// the command end, and then its exit status is recorded.
pub(crate) fn close_output(ctx: &mut Ctx, settings: &mut ShellSettings) {
    let _ = ctx.out.flush();
    if let Some(stdout) = ctx.saved_out.take() {
        ctx.out = stdout;
    }
    if let Some(mut child) = ctx.pipe.take() {
        let status = child.wait().ok();
        set_shell_result(settings, status);
    }
}

/// psql's SHELL_ERROR and SHELL_EXIT_CODE after a shell command (`SetShellResultVariables`): the exit
/// status, 128 plus the signal when a signal ended it, and -1 when the command could not run.
fn set_shell_result(settings: &mut ShellSettings, status: Option<std::process::ExitStatus>) {
    let code = status.map_or(-1, |s| exit_code(&s));
    settings.variables.insert("SHELL_ERROR".into(), (code != 0).to_string());
    settings.variables.insert("SHELL_EXIT_CODE".into(), code.to_string());
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

/// `\! COMMAND` runs COMMAND in `sh -c` with the terminal's standard streams; `\!` alone starts the
/// shell. Output from the command goes to the real terminal, as in psql.
fn run_shell_command(ctx: &mut Ctx, settings: &mut ShellSettings, command: &str) {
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
    let status = match process.status() {
        Ok(status) => Some(status),
        Err(error) => {
            write_diagnostic(ctx, &format!("could not run command: {}", io_reason(&error)));
            None
        }
    };
    set_shell_result(settings, status);
}

/// psql's backtick substitution in a backslash argument (`psqlscanslash.l`): the text between two
/// backticks, outside single quotes, runs in `sh -c` and is replaced by its output without one
/// final newline. Each run sets SHELL_ERROR and SHELL_EXIT_CODE as `\!` does. A command that cannot
/// run leaves nothing in its place. With `as_word`, the output is quoted so that its white space
/// stays inside the word it is part of, as psql keeps it in the token.
fn substitute_backticks(ctx: &mut Ctx, settings: &mut ShellSettings, text: &str, as_word: bool) -> String {
    let mut out = String::new();
    let mut copied = 0;
    let mut quoted = false;
    let mut open: Option<usize> = None;
    for (index, c) in text.char_indices() {
        if let Some(start) = open {
            if c == '`' {
                let output = run_for_output(ctx, settings, &text[start..index]);
                if as_word {
                    out.push_str(&shell_echo::quote_word(&output));
                } else {
                    out.push_str(&output);
                }
                open = None;
                copied = index + 1;
            }
        } else if c == '\'' {
            quoted = !quoted;
        } else if c == '`' && !quoted {
            out.push_str(&text[copied..index]);
            open = Some(index + 1);
        }
    }
    match open {
        // An unclosed backtick stays as typed.
        Some(start) => out.push_str(&text[start - 1..]),
        None => out.push_str(&text[copied..]),
    }
    out
}

fn run_for_output(ctx: &mut Ctx, settings: &mut ShellSettings, command: &str) -> String {
    let _ = ctx.out.flush();
    let run = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .output();
    match run {
        Ok(output) => {
            set_shell_result(settings, Some(output.status));
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            if text.ends_with('\n') {
                text.pop();
            }
            text
        }
        Err(error) => {
            write_diagnostic(ctx, &format!("could not run command \"{command}\": {}", io_reason(&error)));
            set_shell_result(settings, None);
            String::new()
        }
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
            // As in psql: a script ends when `\c` cannot connect, and nothing after it (not the next `-c`
            // or `-f` either) runs on the old connection. A `\c` typed at a prompt keeps the connection it has.
            if !settings.interactive || settings.reads_a_file() {
                ctx.failed = true;
                settings.connect_failed = true;
                // The connection is gone, and its transaction with it.
                if session.txn_status() != pgarbor::TxnStatus::Idle {
                    session.simple_query_raw("rollback");
                }
                settings.disconnected = true;
            }
        }
    }
    Ok(MetaOutcome::Continue)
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
            "\\dp",
            "\\ddp",
            "\\dy",
            "\\echo",
            "\\qecho",
            "\\warn",
            "\\setenv",
            "\\getenv",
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

    #[test]
    fn include_stops_after_first_command_when_disconnected() {
        use super::{first_line_when_disconnected, run_meta, ShellSettings};
        use crate::ctx::Ctx;
        use std::sync::{Arc, Mutex};

        assert_eq!(first_line_when_disconnected("SELECT 1;\n\\echo after\n"), "SELECT 1;\n");
        assert_eq!(first_line_when_disconnected("\n\\echo one\n\\echo two\n"), "\n\\echo one\n");
        assert_eq!(first_line_when_disconnected("\\dt\n\\echo after\n"), "\\dt\n");
        assert_eq!(first_line_when_disconnected("-- comment\n\\echo one\n"), "");
        assert_eq!(first_line_when_disconnected("SELECT\n1;\n\\echo after\n"), "");

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut b) = self.0.lock() {
                    b.extend_from_slice(data);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let text_of = |b: &Buf| {
            String::from_utf8_lossy(&b.0.lock().expect("lock").clone()).into_owned()
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.pgarbor");
        let db = pgarbor::Database::create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");

        // SQL statement in \i while disconnected prints error once and skips the rest.
        let sql_file = dir.path().join("sql.sql");
        std::fs::write(&sql_file, "SELECT 1;\n\\echo AFTER_SQL\nSELECT 2;\n").expect("write sql");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { disconnected: true, interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", sql_file.display())).expect("run_meta");
        assert!(ctx.failed);
        assert!(!text_of(&out).contains("AFTER_SQL"), "stdout: {}", text_of(&out));
        assert_eq!(text_of(&err).matches(super::NOT_CONNECTED).count(), 1, "stderr: {}", text_of(&err));

        // Database meta-command in \i while disconnected prints error once and skips the rest.
        let meta_file = dir.path().join("meta.sql");
        std::fs::write(&meta_file, "\\dt\n\\echo AFTER_DT\n").expect("write meta");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { disconnected: true, interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", meta_file.display())).expect("run_meta");
        assert!(ctx.failed);
        assert!(!text_of(&out).contains("AFTER_DT"), "stdout: {}", text_of(&out));
        assert_eq!(text_of(&err).matches(super::NOT_CONNECTED).count(), 1, "stderr: {}", text_of(&err));

        // First line \echo runs once and stops before the second line.
        let echo_file = dir.path().join("echo.sql");
        std::fs::write(&echo_file, "\\echo ONE\n\\echo TWO\n").expect("write echo");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { disconnected: true, interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", echo_file.display())).expect("run_meta");
        assert!(!ctx.failed);
        assert_eq!(text_of(&out), "ONE\n");
        assert_eq!(text_of(&err), "");

        // Failed \c inside \i disconnects and stops before later lines.
        let dc_file = dir.path().join("dc.sql");
        std::fs::write(&dc_file, "\\c no_such_branch\n\\echo AFTER_C\nSELECT 1;\n").expect("write dc");
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let mut settings = ShellSettings { interactive: true, ..ShellSettings::default() };
        run_meta(&mut ctx, &mut session, &mut settings, "main", &format!("\\i {}", dc_file.display())).expect("run_meta");
        assert!(settings.disconnected);
        assert!(!text_of(&out).contains("AFTER_C"), "stdout: {}", text_of(&out));
    }

    #[test]
    fn branch_meta_supports_full_workflow() {
        use super::{run_meta, ShellSettings};
        use crate::ctx::Ctx;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut b) = self.0.lock() {
                    b.extend_from_slice(data);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let run = |session: &mut pgarbor::Session, settings: &mut ShellSettings, cmd: &str, color: bool| {
            let (out, err) = (Buf::default(), Buf::default());
            let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
            ctx.color_out = color;
            run_meta(&mut ctx, session, settings, "main", cmd).expect("run_meta");
            let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock").clone()).into_owned();
            let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock").clone()).into_owned();
            (ctx.failed, stdout, stderr)
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("branch-meta.pga");
        let db = pgarbor::Database::create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let mut settings = ShellSettings { interactive: true, ..ShellSettings::default() };

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch", false);
        assert!(!failed);
        assert_eq!(out, "Branch: main\n");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch create feat/one", false);
        assert!(!failed, "{out}");
        assert!(out.contains("Created branch \"feat/one\" from \"main\""), "{out}");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch switch feat/one", false);
        assert!(!failed);
        assert_eq!(session.branch_name(), "feat/one");
        assert!(out.contains("feat/one"), "{out}");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch list", false);
        assert!(!failed);
        assert!(out.contains("feat/one | main |") && out.contains("| *"), "{out}");

        let (failed, out, _) = run(&mut session, &mut settings, "\\branch tree", false);
        assert!(!failed);
        assert!(out.contains("main *") && out.contains("feat/one [current]"), "{out}");

        // Refuse deleting current and default branches safely.
        let (failed, _, err) = run(&mut session, &mut settings, "\\branch delete feat/one", false);
        assert!(failed);
        assert!(err.contains("cannot delete the current branch"), "{err}");
        let (failed, _, err) = run(&mut session, &mut settings, "\\branch delete main", false);
        assert!(failed);
        assert!(err.contains("cannot delete the default branch"), "{err}");

        // Diff shows schema additions with color when enabled.
        assert!(session.simple_query_raw("CREATE TABLE notes (id int)").error.is_none());
        let (failed, plain_diff, _) = run(&mut session, &mut settings, "\\branch diff", false);
        assert!(!failed);
        assert!(plain_diff.contains("+ table public.notes"), "{plain_diff}");
        assert!(!plain_diff.contains("\x1b["), "{plain_diff}");
        let (failed, color_diff, _) = run(&mut session, &mut settings, "\\branch diff main", true);
        assert!(!failed);
        assert!(color_diff.contains("\x1b[32m+ table public.notes\x1b[0m"), "{color_diff:?}");

        // Undo hint without snapshot, then snapshot + rewind.
        let (failed, out, _) = run(&mut session, &mut settings, "\\branch undo", false);
        assert!(!failed);
        assert!(out.contains("No snapshots or undo branches found"), "{out}");
        db.create_snapshot("feat/one", "before-drop").expect("snapshot");
        let (failed, out, _) = run(&mut session, &mut settings, "\\branch undo", false);
        assert!(!failed);
        assert!(out.contains("before-drop"), "{out}");
        assert!(session.simple_query_raw("CREATE TABLE extra (id int)").error.is_none());
        let (failed, out, err) = run(&mut session, &mut settings, "\\branch undo before-drop", false);
        assert!(!failed, "stderr: {err}");
        assert!(out.contains("Rewound branch \"feat/one\" to snapshot \"before-drop\""), "{out}");
        assert_eq!(session.branch_name(), "feat/one");
        let (failed, diff_after, _) = run(&mut session, &mut settings, "\\branch diff before-drop", false);
        assert!(failed || !diff_after.contains("extra"));
        let (failed, diff_now, _) = run(&mut session, &mut settings, "\\branch diff", false);
        assert!(!failed);
        assert!(diff_now.contains("notes") && !diff_now.contains("extra"), "{diff_now}");

        // Switch back and delete feat/one.
        let (failed, _, _) = run(&mut session, &mut settings, "\\branch switch main", false);
        assert!(!failed);
        let (failed, out, err) = run(&mut session, &mut settings, "\\branch delete feat/one", false);
        assert!(!failed, "stderr: {err}");
        assert!(out.contains("Deleted branch \"feat/one\""), "{out}");

        // Unknown subcommand fails cleanly.
        let (failed, _, err) = run(&mut session, &mut settings, "\\branch bogus", false);
        assert!(failed);
        assert!(err.contains("unknown \\branch subcommand"), "{err}");

        session.close();
        db.close().expect("close");
    }
}
