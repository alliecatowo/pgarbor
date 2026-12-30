//! Script inclusion, output redirection, shell commands, branch switching, and variable interpolation.
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

use pgarbor::Session;

use crate::cmd::shell_echo;
use crate::ctx::{CliError, Ctx};

use super::{io_reason, unquote_argument, write_diagnostic, MetaOutcome, ShellSettings, MAX_INCLUDE_DEPTH};

/// `\i FILE` runs the commands of FILE as if they were typed here; `\ir` resolves a relative FILE
/// against the directory of the running script. `\q` ends only the included file, as in psql.
pub(super) fn include_script(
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
pub(super) fn first_line_when_disconnected(text: &str) -> &str {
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
pub(super) fn redirect_output(ctx: &mut Ctx, settings: &mut ShellSettings, target: &str) {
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
pub(super) fn run_shell_command(ctx: &mut Ctx, settings: &mut ShellSettings, command: &str) {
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
pub(super) fn substitute_backticks(ctx: &mut Ctx, settings: &mut ShellSettings, text: &str, as_word: bool) -> String {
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
pub(super) fn change_directory(ctx: &mut Ctx, target: &str) {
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
pub(super) fn switch_branch(ctx: &mut Ctx, session: &mut Session, settings: &mut ShellSettings, target: &str) -> Result<MetaOutcome, CliError> {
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
