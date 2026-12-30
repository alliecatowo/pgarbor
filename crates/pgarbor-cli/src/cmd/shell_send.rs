//! The send commands of psql: `\g`, `\gx`, `\gset`, `\gexec` end a statement and send it. The
//! statement is the text the splitter gave with the command (`sql_script::ItemKind::Sent`).
//! `\g FILE` and `\g |COMMAND` send the result elsewhere; `\gset` stores the single row in
//! variables; `\gexec` runs every value of the result as a statement.
use std::io::Write;
use std::process::{Command, Stdio};

use pgarbor::{FormatCode, Session, StatementOutput, StatementResult};

use crate::cli::FormatArg;
use crate::cmd::{shell, shell_crosstab};
use crate::cmd::shell_meta::{self, ShellSettings};
use crate::cmd::shell_tools;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::display::PagerMode;
use crate::render;
use crate::sql_script::{self, ScriptItem};
use crate::table::Expanded;

/// Runs the statement that a send command ended. `command` is that command with its argument.
pub(crate) fn run_sent(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, branch: &str, item: &ScriptItem, command: &str) -> CliResult<()> {
    let (name, _plus, arg) = crate::meta::parse(command);
    let arg = shell_meta::interpolate(arg.trim(), &settings.variables);
    // As in psql, a send command with nothing typed before it sends the previous query again.
    let sql = if item.text.is_empty() {
        settings.previous_query.clone().unwrap_or_default()
    } else {
        shell_meta::interpolate(&sql_script::sent_query_text(&item.text), &settings.variables)
    };
    settings.previous_query = Some(sql.clone());
    match name.as_str() {
        "g" | "gx" => send_result(ctx, session, settings, item, &sql, name == "gx", &arg),
        "gset" => gset(ctx, session, settings, item, &sql, &arg),
        "gexec" => gexec(ctx, session, settings, item, &sql),
        "gdesc" => gdesc(ctx, session, settings, item, &sql),
        "crosstabview" => shell_crosstab::run(ctx, session, settings, item, &sql, &arg),
        "watch" => shell_tools::watch_sql(ctx, session, settings, branch, &sql, &arg).map(drop),
        other => Err(CliError::internal(format!("unexpected send command \\{other}"))),
    }
}

struct ParsedGOptions<'a> {
    options: Vec<(String, Option<String>)>,
    rest: &'a str,
}

/// Parse psql `\g (opt=val ...) [FILE | |COMMAND]` options and return the options and remaining target.
fn parse_g_options(arg: &str) -> Result<ParsedGOptions<'_>, String> {
    let mut chars = arg.char_indices().peekable();
    if chars.next().map(|(_, c)| c) != Some('(') {
        return Ok(ParsedGOptions { options: Vec::new(), rest: arg });
    }
    let mut options = Vec::new();
    loop {
        while chars.peek().is_some_and(|(_, c)| c.is_whitespace()) {
            chars.next();
        }
        let Some(&(pos, ch)) = chars.peek() else {
            return Err("\\g: missing closing ')'".to_string());
        };
        if ch == ')' {
            chars.next();
            let rest = chars.peek().map_or("", |&(end, _)| &arg[end..]).trim();
            return Ok(ParsedGOptions { options, rest });
        }
        let mut key = String::new();
        while let Some(&(_, c)) = chars.peek() {
            if c.is_whitespace() || matches!(c, '=' | ')') {
                break;
            }
            key.push(c);
            chars.next();
        }
        if key.is_empty() {
            return Err(format!("\\g: missing option name near \"{}\"", &arg[pos..]));
        }
        let value = if chars.peek().is_some_and(|(_, c)| *c == '=') {
            chars.next();
            Some(parse_g_value(&mut chars)?)
        } else {
            None
        };
        options.push((key, value));
    }
}

fn parse_g_value(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> Result<String, String> {
    let mut val = String::new();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_whitespace() || c == ')' {
            break;
        }
        match c {
            '\'' => {
                chars.next();
                let mut closed = false;
                while let Some((_, ch)) = chars.next() {
                    if ch == '\'' {
                        if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                            chars.next();
                            val.push('\'');
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        val.push(ch);
                    }
                }
                if !closed {
                    return Err("\\g: unterminated quoted string".to_string());
                }
            }
            '"' => {
                chars.next();
                let mut closed = false;
                while let Some((_, ch)) = chars.next() {
                    match ch {
                        '"' => { closed = true; break; }
                        '\\' => {
                            let Some((_, esc)) = chars.next() else {
                                return Err("\\g: unterminated quoted string".to_string());
                            };
                            match esc {
                                'n' => val.push('\n'),
                                't' => val.push('\t'),
                                'r' => val.push('\r'),
                                '\\' => val.push('\\'),
                                '"' => val.push('"'),
                                other => { val.push('\\'); val.push(other); }
                            }
                        }
                        other => val.push(other),
                    }
                }
                if !closed {
                    return Err("\\g: unterminated quoted string".to_string());
                }
            }
            _ => {
                val.push(c);
                chars.next();
            }
        }
    }
    Ok(val)
}

/// `\g [(options)] [FILE | |COMMAND]` and `\gx`: the result is printed where the argument says.
fn send_result(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str, expanded: bool, arg: &str) -> CliResult<()> {
    let saved_display = settings.display.clone();
    let saved_format = settings.format;
    if expanded { settings.display.style.expanded = Expanded::On; }
    let target = if arg.starts_with('(') {
        match parse_g_options(arg) {
            Ok(ParsedGOptions { options, rest }) => {
                for (key, value) in options {
                    if let Err(msg) = crate::pset::run(&mut settings.display, &key, value.as_deref()) {
                        settings.display = saved_display;
                        settings.format = saved_format;
                        shell_meta::write_diagnostic(ctx, &msg);
                        return Ok(());
                    }
                    if key == "format" && value.is_some() {
                        settings.format = None;
                    }
                }
                rest
            }
            Err(msg) => {
                settings.display = saved_display;
                settings.format = saved_format;
                shell_meta::write_diagnostic(ctx, &msg);
                return Ok(());
            }
        }
    } else {
        arg
    };
    let result = if target.is_empty() {
        shell::print_query(ctx, session, settings, item, sql, true)
    } else {
        settings.display.pager = PagerMode::Off;
        match target.strip_prefix('|') {
            Some(command) => pipe_result(ctx, session, settings, item, sql, command.trim()),
            None => file_result(ctx, session, settings, item, sql, shell_meta::unquote_argument(target)),
        }
    };
    settings.display = saved_display;
    settings.format = saved_format;
    result
}

/// `\g |COMMAND`: the result is the standard input of `sh -c COMMAND`, whose output goes to the
/// terminal as in psql.
fn pipe_result(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str, command: &str) -> CliResult<()> {
    let _ = ctx.out.flush();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| CliError::io("could not start the command", &e))?;
    let Some(stdin) = child.stdin.take() else {
        return Err(CliError::internal("the piped command has no standard input"));
    };
    let previous = std::mem::replace(&mut ctx.out, Box::new(stdin));
    let result = shell::print_query(ctx, session, settings, item, sql, true);
    let _ = ctx.out.flush();
    // Dropping the pipe's writer closes the command's standard input before it is waited for.
    ctx.out = previous;
    let _ = child.wait();
    result
}

/// `\g FILE`: the result is written to the file, which is replaced.
fn file_result(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str, path: &str) -> CliResult<()> {
    let file = match std::fs::File::create(path) {
        Ok(file) => file,
        Err(error) => {
            shell_meta::write_diagnostic(ctx, &format!("could not open file \"{path}\": {}", shell_meta::io_reason(&error)));
            return Ok(());
        }
    };
    let _ = ctx.out.flush();
    let previous = std::mem::replace(&mut ctx.out, Box::new(std::io::BufWriter::new(file)));
    let result = shell::print_query(ctx, session, settings, item, sql, true);
    let _ = ctx.out.flush();
    ctx.out = previous;
    result
}

/// Runs the statement without printing its rows: the notices and the errors are printed, and a
/// last result that is not a row set is printed as psql prints it.
pub(super) fn run_quiet(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str) -> CliResult<Option<Vec<StatementOutput>>> {
    if settings.disconnected {
        writeln!(ctx.err, "{}", shell_meta::NOT_CONNECTED).map_err(CliError::from)?;
        ctx.failed = true;
        return Ok(None);
    }
    let run = shell::run_text(session, settings, sql);
    session.set_copy_channel(None);
    shell::set_result_variables(settings, &run);
    shell_tools::remember(settings, &item.text, run.statements.clone());
    for statement in &run.statements { render::print_notices(ctx, &statement.notices); }
    render::print_notices(ctx, &run.error_notices);
    if let Some(err) = &run.error {
        render::print_error_in(ctx, session, sql, err)?;
        return Ok(None);
    }
    if let Some(last) = run.statements.last()
        && !matches!(last.result, StatementResult::Rows { .. }) {
            let mut status = last.clone();
            status.notices.clear();
            status.earlier.clear();
            render::print_result_with(ctx, session, &status, FormatArg::Table, &settings.display)?;
        }
    Ok(Some(run.statements))
}

/// `\gset [PREFIX]`: the one row of the result is stored in variables named after its columns.
fn gset(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str, prefix: &str) -> CliResult<()> {
    let Some(statements) = run_quiet(ctx, session, settings, item, sql)? else { return Ok(()) };
    let Some(StatementResult::Rows { columns, rows, .. }) = statements.last().map(|s| &s.result) else { return Ok(()) };
    match rows.len() {
        0 => shell_meta::write_diagnostic(ctx, "no rows returned for \\gset"),
        1 => {
            for (column, value) in columns.iter().zip(&rows[0]) {
                let name = format!("{prefix}{}", column.name);
                let encoded = session.encode_value(column.value_type(), value, FormatCode::Text).map_err(CliError::from)?;
                match encoded {
                    Some(bytes) => {
                        if !valid_variable_name(&name) {
                            // psql stops storing at the first name it refuses.
                            shell_meta::write_diagnostic(ctx, &format!("invalid variable name: \"{name}\""));
                            break;
                        }
                        settings.variables.insert(name, String::from_utf8_lossy(&bytes).into_owned());
                    }
                    None => { settings.variables.remove(&name); }
                }
            }
        }
        _ => shell_meta::write_diagnostic(ctx, "more than one row returned for \\gset"),
    }
    Ok(())
}

/// `\gdesc`: the columns of the result, found by preparing the statement without running it. The
/// names and types are then listed by a query, as psql does.
fn gdesc(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str) -> CliResult<()> {
    let description = match session.prepare("", sql, &[]) {
        Ok(description) => description,
        Err(err) => return render::print_error_in(ctx, session, sql, &err),
    };
    let Some(columns) = description.columns.filter(|columns| !columns.is_empty()) else {
        ctx.out_line("The command has no result, or the result has no columns.");
        return Ok(());
    };
    let rows: Vec<String> = columns.iter()
        .map(|column| format!("({}, '{}'::pg_catalog.oid, {})", quote_literal(&column.name), column.type_oid, column.type_mod))
        .collect();
    let listing = format!("SELECT name AS \"Column\", pg_catalog.format_type(tp, tpm) AS \"Type\"\nFROM (VALUES {}) s(name, tp, tpm)", rows.join(","));
    shell::print_query(ctx, session, settings, item, &listing, false)
}

/// A SQL string literal for `value`, as PQescapeLiteral writes it (`E'...'` when it has backslashes).
fn quote_literal(value: &str) -> String {
    let doubled = value.replace('\'', "''");
    if value.contains('\\') { format!("E'{}'", doubled.replace('\\', "\\\\")) } else { format!("'{doubled}'") }
}

/// psql's variable names: letters, digits and underscores (and non-ASCII bytes), not empty.
fn valid_variable_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b >= 0x80 || b.is_ascii_alphanumeric() || b == b'_')
}

/// `\gexec`: every non-null value of the result runs as a statement, in row order.
fn gexec(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, item: &ScriptItem, sql: &str) -> CliResult<()> {
    let Some(statements) = run_quiet(ctx, session, settings, item, sql)? else { return Ok(()) };
    let Some(StatementResult::Rows { columns, rows, .. }) = statements.last().map(|s| &s.result) else { return Ok(()) };
    let mut cells = Vec::new();
    for row in rows {
        for (column, value) in columns.iter().zip(row) {
            let encoded = session.encode_value(column.value_type(), value, FormatCode::Text).map_err(CliError::from)?;
            if let Some(bytes) = encoded { cells.push(String::from_utf8_lossy(&bytes).into_owned()); }
        }
    }
    for cell in cells {
        shell::print_query(ctx, session, settings, item, &cell, false)?;
        if ctx.failed && shell::stops_on_error(settings) { break; }
    }
    Ok(())
}

#[cfg(test)]
#[path = "shell_send_tests.rs"]
mod tests;
