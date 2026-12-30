//! COPY channel for the local commands: inline script data feeds `COPY ... FROM stdin`, and
//! `COPY ... TO STDOUT` data is collected for the command to print.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use pgarbor::{CopyChannel, Session};
use pgarbor_common::Result;

use crate::cmd::shell_meta::write_diagnostic;
use crate::ctx::{CliError, Ctx};
use crate::render;
use crate::sql_script::{ItemKind, ScriptItem};

#[derive(Default)]
struct ScriptChannel {
    input: Option<Vec<u8>>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl CopyChannel for ScriptChannel {
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.input.take())
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(data);
        Ok(())
    }
}

/// The data one script item's COPY statements sent to the client.
pub struct CopyOutput(Arc<Mutex<Vec<u8>>>);

impl CopyOutput {
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Install the channel for `item`; the caller removes it with `set_copy_channel(None)`.
pub fn install(session: &mut Session, item: &ScriptItem) -> CopyOutput {
    let input = match &item.kind {
        ItemKind::CopyFromStdin { data } => Some(data.clone()),
        _ => None,
    };
    let output = Arc::new(Mutex::new(Vec::new()));
    session.set_copy_channel(Some(Box::new(ScriptChannel { input, output: output.clone() })));
    CopyOutput(output)
}

/// psql prints no `COPY n` after data it wrote among the query results: drop that tag from the
/// output of a `COPY ... TO STDOUT` statement.
pub fn hide_stdout_tags(sql: &str, out: &mut pgarbor::SimpleQueryOutput) {
    let words: Vec<String> = top_level_tokens(sql.trim().trim_end_matches(';'))
        .iter()
        .map(|&(start, end)| sql.trim()[start..end].to_ascii_lowercase())
        .collect();
    if words.first().is_none_or(|word| word != "copy") || !words.windows(2).any(|w| w[0] == "to" && w[1] == "stdout") {
        return;
    }
    for statement in &mut out.statements {
        if matches!(&statement.result, pgarbor::StatementResult::Command { tag } if tag.starts_with("COPY ")) {
            statement.result = pgarbor::StatementResult::Empty;
        }
    }
}

/// Runs one COPY statement for `\copy`. `input` is what `FROM STDIN` reads; the bytes that
/// `TO STDOUT` sends come back with the statement output.
pub fn run_copy(session: &mut Session, sql: &str, input: Option<Vec<u8>>) -> (Vec<u8>, pgarbor::SimpleQueryOutput) {
    let output = Arc::new(Mutex::new(Vec::new()));
    session.set_copy_channel(Some(Box::new(ScriptChannel { input, output: output.clone() })));
    let result = session.simple_query_raw(sql);
    session.set_copy_channel(None);
    let data = std::mem::take(&mut *output.lock().unwrap_or_else(PoisonError::into_inner));
    (data, result)
}

/// A parsed `\copy` argument line: `TABLE [(COLUMNS)] FROM|TO FILE [OPTIONS]` or
/// `(QUERY) TO FILE [OPTIONS]`. The options are passed to COPY as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaCopy {
    /// The COPY target: a table with its column list, or the parenthesized query.
    pub target: String,
    pub to: bool,
    /// The file named after FROM or TO; `None` when the word was `stdin` or `stdout`.
    pub file: Option<String>,
    pub stdio: bool,
    pub options: String,
}

/// The COPY statement of a `\copy TABLE FROM stdin ...` line, which reads its rows from the
/// script that holds it (as psql does) up to a line `\.`. `None` for any other line.
pub fn stdin_copy_sql(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("\\copy")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let meta = parse_meta_copy(rest).ok()?;
    if !meta.stdio || meta.to {
        return None;
    }
    let options = if meta.options.is_empty() { String::new() } else { format!(" {}", meta.options) };
    Some(format!("COPY {} FROM STDIN{options}", meta.target))
}

/// Parses the argument of `\copy`. Errors are psql-style messages.
pub fn parse_meta_copy(arg: &str) -> std::result::Result<MetaCopy, String> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Err("\\copy: arguments required".to_owned());
    }
    let tokens = top_level_tokens(arg);
    let (target, keyword_index) = if arg.starts_with('(') {
        let close = tokens.first().map(|token| token.1).unwrap_or(arg.len());
        if !arg[..close].ends_with(')') {
            return Err("\\copy: unbalanced parentheses in query".to_owned());
        }
        (arg[..close].to_owned(), 1)
    } else {
        let keyword = tokens
            .iter()
            .position(|&(start, end)| ["from", "to"].contains(&arg[start..end].to_ascii_lowercase().as_str()))
            .ok_or_else(|| "\\copy: syntax error: expected FROM or TO".to_owned())?;
        (arg[..tokens[keyword].0].trim_end().to_owned(), keyword)
    };
    let keyword = tokens
        .get(keyword_index)
        .map(|&(start, end)| arg[start..end].to_ascii_lowercase())
        .filter(|word| word == "from" || word == "to")
        .ok_or_else(|| "\\copy: syntax error: expected FROM or TO".to_owned())?;
    let to = keyword == "to";
    let is_query = target.starts_with('(');
    if is_query && !to {
        return Err("\\copy: a query can only be copied TO a file".to_owned());
    }
    let Some(&(file_start, file_end)) = tokens.get(keyword_index + 1) else {
        return Err("\\copy: missing file name".to_owned());
    };
    let word = &arg[file_start..file_end];
    let (file, stdio) = if let Some(inner) = word.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')) {
        (Some(inner.replace("''", "'")), false)
    } else if word.eq_ignore_ascii_case("stdin") || word.eq_ignore_ascii_case("stdout") {
        (None, true)
    } else {
        (Some(word.to_owned()), false)
    };
    let options = arg[file_end..].trim().to_owned();
    Ok(MetaCopy { target, to, file, stdio, options })
}

/// `\copy` (psql): COPY between a table or query and a file on this machine. The data travels
/// between the file and the server through the client, so no server-side file access is needed.
/// Problems with the file are printed and the shell goes on, as for `\i`.
pub fn meta_copy(ctx: &mut Ctx, session: &mut Session, arg: &str) -> std::result::Result<(), CliError> {
    let stdin = std::io::stdin();
    meta_copy_with_stdin(ctx, session, arg, stdin.lock())
}

/// Like [`meta_copy`], reading `\copy ... FROM stdin` payloads from `reader`.
pub fn meta_copy_with_stdin<R: std::io::BufRead>(ctx: &mut Ctx, session: &mut Session, arg: &str, mut reader: R) -> std::result::Result<(), CliError> {
    let meta = match parse_meta_copy(arg) {
        Ok(meta) => meta,
        Err(message) => {
            write_diagnostic(ctx, &message);
            return Ok(());
        }
    };
    let options = if meta.options.is_empty() { String::new() } else { format!(" {}", meta.options) };
    let sql = format!("COPY {} {}{options}", meta.target, if meta.to { "TO STDOUT" } else { "FROM STDIN" });
    let input = match (&meta.file, meta.to, meta.stdio) {
        (Some(path), false, _) => match std::fs::read(path) {
            Ok(data) => Some(data),
            Err(error) => {
                write_diagnostic(ctx, &format!("{path}: {}", io_reason(&error)));
                return Ok(());
            }
        },
        (None, false, true) => {
            let mut bytes = Vec::new();
            let mut line = Vec::new();
            loop {
                line.clear();
                let read = reader.read_until(b'\n', &mut line).map_err(|error| CliError::io("could not read COPY input", &error))?;
                if read == 0 {
                    break;
                }
                let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
                let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
                if trimmed == b"\\." {
                    break;
                }
                bytes.extend_from_slice(&line);
            }
            Some(bytes)
        }
        _ => None,
    };
    let (data, mut output) = run_copy(session, &sql, input);
    if let Some(error) = &output.error {
        return render::print_error(ctx, &sql, error);
    }
    if meta.to {
        let written = match &meta.file {
            Some(path) => std::fs::write(path, &data).map_err(|error| format!("{path}: {}", io_reason(&error))),
            None => ctx.out.write_all(&data).and_then(|()| ctx.out.flush()).map_err(|error| error.to_string()),
        };
        if let Err(message) = written {
            write_diagnostic(ctx, &message);
            return Ok(());
        }
    }
    if meta.to && meta.file.is_none() {
        hide_stdout_tags(&sql, &mut output);
    }
    for statement in &output.statements {
        render::print_result(ctx, session, statement, crate::cli::FormatArg::Table)?;
    }
    Ok(())
}

/// An I/O error without Rust's `(os error N)` suffix, as psql prints `strerror` text.
fn io_reason(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.find(" (os error") {
        Some(index) => text[..index].to_owned(),
        None => text,
    }
}

/// Byte ranges of the words of `text` that are outside parentheses and quotes.
fn top_level_tokens(text: &str) -> Vec<(usize, usize)> {
    let mut tokens = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut start: Option<usize> = None;
    for (index, c) in text.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if depth == 0 && c.is_whitespace() {
            if let Some(from) = start.take() {
                tokens.push((from, index));
            }
            continue;
        }
        start.get_or_insert(index);
        match c {
            '\'' | '"' => quote = Some(c),
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
    }
    if let Some(from) = start {
        tokens.push((from, text.len()));
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_meta_parses_table_query_and_options() {
        let from = parse_meta_copy("t (a, b) from 'data file.csv' with csv header").expect("parse");
        assert_eq!(from.target, "t (a, b)");
        assert!(!from.to);
        assert_eq!(from.file.as_deref(), Some("data file.csv"));
        assert_eq!(from.options, "with csv header");
        let query = parse_meta_copy("(select 1 as x) to out.txt csv").expect("parse");
        assert_eq!(query.target, "(select 1 as x)");
        assert!(query.to);
        assert_eq!(query.file.as_deref(), Some("out.txt"));
        let stdout = parse_meta_copy("t to stdout").expect("parse");
        assert!(stdout.stdio && stdout.file.is_none());
        assert!(parse_meta_copy("(select 1) from x").is_err());
        assert!(parse_meta_copy("").is_err());
    }

    #[test]
    fn copy_to_stdout_is_collected() {
        let db = pgarbor::Database::in_memory().expect("database");
        let mut session = db.connect(None, pgarbor::SessionOptions::default()).expect("session");
        let item = crate::sql_script::split_script("copy (select 1) to stdout").expect("script").remove(0);
        let copy = install(&mut session, &item);
        let out = session.simple_query_raw(&item.text);
        session.set_copy_channel(None);
        assert!(out.error.is_none());
        assert_eq!(copy.take(), b"1\n");
    }
}
