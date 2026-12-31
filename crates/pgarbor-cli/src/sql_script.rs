//! Incremental SQL script splitter shared by `shell`, `exec` and `import` (lease CLI-04).
//! It recognizes statement boundaries without attempting to parse SQL.
use crate::ctx::CliError;

/// One executable unit.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptItem {
    pub kind: ItemKind,
    /// Statement text without the trailing `;` (for `Meta`: the whole line).
    pub text: String,
    pub line: u64,
    pub index: u64,
}

/// Item kinds.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Statement,
    /// `text` is the `COPY ... FROM stdin` statement; the payload follows.
    CopyFromStdin { data: Vec<u8> },
    /// A backslash command line.
    Meta,
    /// A statement that a `\g`-family command ends and sends (`\g`, `\gx`, `\gset`, `\gexec`, ...).
    /// `text` is the SQL before the command, which has no `;`; `command` is the backslash command
    /// with its argument, without the newline.
    Sent { command: String },
}

/// The query psql sends for a statement ended by `;`: the blank and `--` comment lines before it are
/// not part of the query, and the `;` is.
pub fn query_text(statement: &str) -> String {
    format!("{};", sent_query_text(statement))
}

/// The query psql sends for a statement that a `\g`-family command ends: the same text without the
/// `;`, which psql does not add.
pub fn sent_query_text(statement: &str) -> String {
    let mut rest = statement.trim_start();
    while rest.starts_with("--") {
        rest = rest.split_once('\n').map_or("", |(_, after)| after).trim_start();
    }
    rest.to_owned()
}

/// psql's restricted mode. `pg_dump` opens it at the start of a script with `\restrict KEY` and
/// closes it at the end with `\unrestrict KEY`, so that data from the dumped server cannot run
/// backslash commands on the client.
#[derive(Clone, Debug, Default)]
pub struct RestrictedMode { key: Option<String> }

impl RestrictedMode {
    /// Handles `\restrict` and `\unrestrict` (`Ok(true)`), lets any other command through outside
    /// restricted mode (`Ok(false)`) and refuses it inside. The error is psql's message.
    pub fn command(&mut self, line: &str) -> Result<bool, String> {
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or_default();
        let argument = words.next();
        match (command, &self.key) {
            ("\\unrestrict", _) if argument.is_none() => Err("\\unrestrict: missing required argument".to_owned()),
            ("\\unrestrict", None) => Err("\\unrestrict: not currently in restricted mode".to_owned()),
            ("\\unrestrict", Some(key)) if argument != Some(key.as_str()) => Err("\\unrestrict: wrong key".to_owned()),
            ("\\unrestrict", Some(_)) => { self.key = None; Ok(true) }
            (_, Some(_)) => Err("backslash commands are restricted; only \\unrestrict is allowed".to_owned()),
            ("\\restrict", None) => match argument {
                Some(key) => { self.key = Some(key.to_owned()); Ok(true) }
                None => Err("\\restrict: missing required argument".to_owned()),
            },
            _ => Ok(false),
        }
    }
}

/// What an interactive prompt should show.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitState {
    Empty,
    InStatement,
    InSingleQuote,
    InDoubleQuote,
    InDollarQuote(String),
    InBlockComment(u32),
    InParen(u32),
    InCopyData,
}

#[derive(Debug, Default)]
pub struct ScriptSplitter {
    pub(crate) buf: String,
    pub(crate) line_no: u64,
    pub(crate) item_no: u64,
    start_line: u64,
    copy_data: Option<Vec<u8>>,
    copy_sql: Option<String>,
    /// SQL that followed `COPY ... FROM stdin;` on the same line, with its line number.
    /// Like psql, it runs after the COPY data block is terminated.
    copy_tail: Option<(String, u64)>,
    /// True when the session has `standard_conforming_strings = off`, so ordinary `'...'` literals
    /// treat `\` as an escape character. Defaults to `false` (standard `on`).
    backslash_escapes: bool,
    /// True when `psql -S` (single-line mode) is active: a newline ends a complete statement.
    single_line: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LexState {
    Normal,
    Single(bool), // backslash escapes enabled (E'...')
    Double,
    Dollar(String),
    Block(u32),
    LineComment,
}

/// Backslash commands that end a statement and send it (psql's query-sending commands).
const SEND_COMMANDS: [&str; 7] = ["g", "gx", "gset", "gexec", "gdesc", "crosstabview", "watch"];

/// The name of the send command that `text` starts with (`\g`, `\gset`, ...), if it starts with one.
fn send_command_word(text: &str) -> Option<&'static str> {
    let word: String = text.strip_prefix('\\')?.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    SEND_COMMANDS.iter().copied().find(|name| *name == word)
}

fn identifier_char(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' || c == '$' }

fn dollar_delimiter(chars: &[char], i: usize) -> Option<String> {
    if chars.get(i) != Some(&'$') || (i > 0 && identifier_char(chars[i - 1])) { return None; }
    let mut j = i + 1;
    if chars.get(j) == Some(&'$') { return Some("$$".to_owned()); }
    if !chars.get(j).is_some_and(|c| c.is_ascii_alphabetic() || *c == '_') { return None; }
    j += 1;
    while chars.get(j).is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_') { j += 1; }
    if chars.get(j) == Some(&'$') { Some(chars[i..=j].iter().collect()) } else { None }
}

fn lex(text: &str, backslash_escapes: bool) -> (Vec<usize>, LexState, u32, bool) {
    let c: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut state = LexState::Normal;
    let mut parens = 0u32;
    let mut semis = Vec::new();
    let mut meaningful = false;
    let mut routine = RoutineWords::default();
    while i < c.len() {
        match &mut state {
            LexState::Normal => {
                if c[i].is_whitespace() { i += 1; continue; }
                if c[i] == '-' && c.get(i + 1) == Some(&'-') { state = LexState::LineComment; i += 2; continue; }
                if c[i] == '/' && c.get(i + 1) == Some(&'*') { state = LexState::Block(1); i += 2; continue; }
                if c[i] == '\'' {
                    let escape = backslash_escapes
                        || (i > 0 && matches!(c[i - 1], 'e' | 'E') && (i < 2 || !identifier_char(c[i - 2])));
                    state = LexState::Single(escape); meaningful = true; i += 1; continue;
                }
                if c[i] == '"' { state = LexState::Double; meaningful = true; i += 1; continue; }
                if c[i] == '$'
                    && let Some(tag) = dollar_delimiter(&c, i) { i += tag.chars().count(); state = LexState::Dollar(tag); meaningful = true; continue; }
                if c[i].is_alphabetic() || c[i] == '_' || !c[i].is_ascii() {
                    let start = i;
                    while i < c.len() && (identifier_char(c[i]) || !c[i].is_ascii() && !c[i].is_whitespace()) { i += 1; }
                    if parens == 0 { routine.word(&c[start..i]); }
                    meaningful = true;
                    continue;
                }
                match c[i] {
                    '(' => { parens = parens.saturating_add(1); meaningful = true; }
                    ')' => { parens = parens.saturating_sub(1); meaningful = true; }
                    ';' if parens == 0 && routine.begin_depth == 0 => { semis.push(i); routine = RoutineWords::default(); }
                    _ => meaningful = true,
                }
                i += 1;
            }
            LexState::Single(escape) => {
                if *escape && c[i] == '\\' { i = (i + 2).min(c.len()); continue; }
                if c[i] == '\'' {
                    if c.get(i + 1) == Some(&'\'') { i += 2; } else { state = LexState::Normal; i += 1; }
                } else { i += 1; }
            }
            LexState::Double => {
                if c[i] == '"' { if c.get(i + 1) == Some(&'"') { i += 2; } else { state = LexState::Normal; i += 1; } } else { i += 1; }
            }
            LexState::Dollar(tag) => {
                if c[i..].starts_with(&tag.chars().collect::<Vec<_>>()) { i += tag.chars().count(); state = LexState::Normal; } else { i += 1; }
            }
            LexState::Block(n) => {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') { *n = n.saturating_add(1); i += 2; }
                else if c[i] == '*' && c.get(i + 1) == Some(&'/') { *n -= 1; i += 2; if *n == 0 { state = LexState::Normal; } }
                else { i += 1; }
            }
            LexState::LineComment => { if c[i] == '\n' { state = LexState::Normal; } i += 1; }
        }
    }
    let depth = parens;
    (semis, state, depth, meaningful)
}

/// psql's rule (psqlscan.l) for the `;` inside `BEGIN ATOMIC ... END`: in a statement that starts
/// `CREATE [OR REPLACE] {FUNCTION | PROCEDURE}`, `BEGIN` opens a block, `CASE` nests inside one and
/// `END` closes one.
#[derive(Default)]
struct RoutineWords {
    /// The first letters of the statement's first four words.
    first: [u8; 4],
    count: usize,
    begin_depth: u32,
}

impl RoutineWords {
    fn word(&mut self, word: &[char]) {
        let word: String = word.iter().map(char::to_ascii_lowercase).collect();
        if self.count < self.first.len() {
            if matches!(word.as_str(), "create" | "or" | "replace" | "function" | "procedure") {
                self.first[self.count] = word.as_bytes()[0];
            }
            self.count += 1;
        }
        let routine = matches!(self.first, [b'c', b'f' | b'p', ..] | [b'c', b'o', b'r', b'f' | b'p']);
        if !routine { return; }
        match word.as_str() {
            "begin" => self.begin_depth = self.begin_depth.saturating_add(1),
            "case" if self.begin_depth > 0 => self.begin_depth = self.begin_depth.saturating_add(1),
            "end" => self.begin_depth = self.begin_depth.saturating_sub(1),
            _ => {}
        }
    }
}

/// True only for `COPY <table> [(cols)] FROM STDIN ...`. Words inside parentheses (column
/// lists, `COPY (query) TO ...` subqueries, option lists) are ignored, and the first
/// top-level `FROM`/`TO` decides the direction, so `COPY (SELECT * FROM stdin) TO stdout`
/// is not mistaken for COPY input.
fn copy_from_stdin(sql: &str, backslash_escapes: bool) -> bool {
    let mut clean = String::new();
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    let mut depth = 0u32;
    let mut state = LexState::Normal;
    while i < chars.len() {
        match &mut state {
            LexState::Normal => {
                if chars[i] == '-' && chars.get(i + 1) == Some(&'-') { state = LexState::LineComment; i += 2; }
                else if chars[i] == '/' && chars.get(i + 1) == Some(&'*') { state = LexState::Block(1); clean.push(' '); i += 2; }
                else if chars[i] == '\'' {
                    let escape = backslash_escapes
                        || (i > 0 && matches!(chars[i - 1], 'e' | 'E') && (i < 2 || !identifier_char(chars[i - 2])));
                    state = LexState::Single(escape); clean.push(' '); i += 1;
                }
                else if chars[i] == '"' { state = LexState::Double; clean.push(' '); i += 1; }
                else if chars[i] == '$' { if let Some(tag) = dollar_delimiter(&chars, i) { state = LexState::Dollar(tag.clone()); clean.push(' '); i += tag.len(); } else { if depth == 0 { clean.push(chars[i]); } i += 1; } }
                else if chars[i] == '(' { depth = depth.saturating_add(1); clean.push(' '); i += 1; }
                else if chars[i] == ')' { depth = depth.saturating_sub(1); clean.push(' '); i += 1; }
                else { if depth == 0 { clean.push(chars[i]); } i += 1; }
            }
            LexState::Single(escape) => {
                if *escape && chars[i] == '\\' { i = (i + 2).min(chars.len()); continue; }
                if chars[i] == '\'' { if chars.get(i + 1) == Some(&'\'') { i += 2; } else { state = LexState::Normal; i += 1; } } else { i += 1; }
            }
            LexState::Double => { if chars[i] == '"' { if chars.get(i + 1) == Some(&'"') { i += 2; } else { state = LexState::Normal; i += 1; } } else { i += 1; } }
            LexState::Dollar(tag) => { if chars[i..].starts_with(&tag.chars().collect::<Vec<_>>()) { i += tag.len(); state = LexState::Normal; } else { i += 1; } }
            LexState::Block(n) => { if chars[i] == '/' && chars.get(i + 1) == Some(&'*') { *n += 1; i += 2; } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') { *n -= 1; i += 2; if *n == 0 { state = LexState::Normal; } } else { i += 1; } }
            LexState::LineComment => { if chars[i] == '\n' { clean.push(' '); state = LexState::Normal; } i += 1; }
        }
    }
    let words: Vec<String> = clean.split_whitespace().map(|w| w.to_ascii_uppercase()).collect();
    if !words.first().is_some_and(|w| w == "COPY") { return false; }
    match words.iter().position(|w| w == "FROM" || w == "TO") {
        Some(at) => words[at] == "FROM" && words.get(at + 1).is_some_and(|w| w == "STDIN"),
        None => false,
    }
}

impl ScriptSplitter {
    pub fn new() -> ScriptSplitter { ScriptSplitter::default() }

    /// Update quote lexing to match the session's `standard_conforming_strings` setting.
    pub fn set_standard_conforming_strings(&mut self, on: bool) {
        self.backslash_escapes = !on;
    }

    /// Enable or disable `psql -S` single-line mode (newline ends a complete statement).
    pub fn set_single_line(&mut self, on: bool) {
        self.single_line = on;
    }

    pub fn push_line(&mut self, line: &str) -> Result<Vec<ScriptItem>, CliError> {
        self.line_no = self.line_no.saturating_add(1);
        if let Some(data) = &mut self.copy_data {
            if line.trim_end_matches(['\n', '\r']) == "\\." {
                let bytes = self.copy_data.take().unwrap_or_default();
                let text = self.copy_sql.take().unwrap_or_default();
                self.buf.clear();
                self.item_no += 1;
                let mut items = vec![ScriptItem { kind: ItemKind::CopyFromStdin { data: bytes }, text, line: self.start_line, index: self.item_no }];
                if let Some((tail, tail_line)) = self.copy_tail.take() {
                    self.start_line = tail_line;
                    let saved_line = self.line_no;
                    self.line_no = tail_line;
                    let replayed = if let Some(at) = self.send_command_at(&tail) {
                        self.end_with_send(&tail[..at], &tail[at..])?
                    } else {
                        self.buf = tail;
                        let mut drained = self.drain_statements();
                        self.flush_single_line(&mut drained);
                        drained
                    };
                    self.line_no = saved_line;
                    items.extend(replayed);
                }
                return Ok(items);
            }
            data.extend_from_slice(line.as_bytes());
            return Ok(Vec::new());
        }
        if line.trim_start().starts_with('\\') && self.between_statements() {
            if let Some(sql) = crate::copy_io::stdin_copy_sql(line) {
                // `\copy ... from stdin` takes the lines after it as its rows, like COPY FROM STDIN.
                self.buf.clear();
                self.start_line = self.line_no;
                self.copy_data = Some(Vec::new());
                self.copy_sql = Some(sql);
                return Ok(Vec::new());
            }
            if send_command_word(line.trim_start()).is_some() {
                return self.end_with_send("", line.trim_start());
            }
            self.buf.clear();
            self.item_no += 1;
            return Ok(vec![ScriptItem { kind: ItemKind::Meta, text: line.trim_end_matches(['\n', '\r']).to_owned(), line: self.line_no, index: self.item_no }]);
        }
        if let Some(at) = self.send_command_at(line) {
            return self.end_with_send(&line[..at], &line[at..]);
        }
        if self.buf.is_empty() { self.start_line = self.line_no; }
        self.buf.push_str(line);
        let mut items = self.drain_statements();
        self.flush_single_line(&mut items);
        Ok(items)
    }

    fn flush_single_line(&mut self, items: &mut Vec<ScriptItem>) {
        if !self.single_line || self.copy_data.is_some() || self.buf.trim().is_empty() { return; }
        let (_, state, _, meaningful) = lex(&self.buf, self.backslash_escapes);
        if state != LexState::Normal || !meaningful { return; }
        let sql = self.buf.trim_end_matches(['\n', '\r']).trim_start().to_owned();
        if copy_from_stdin(&sql, self.backslash_escapes) {
            self.copy_sql = Some(sql);
            self.copy_tail = None;
            self.buf.clear();
            self.copy_data = Some(Vec::new());
        } else {
            self.buf.clear();
            self.item_no += 1;
            items.push(ScriptItem { kind: ItemKind::Statement, text: sql, line: self.start_line, index: self.item_no });
        }
    }

    /// Byte offset in `line` of a `\g`-family command that ends the statement being typed. Only a
    /// backslash outside quotes and comments counts.
    fn send_command_at(&self, line: &str) -> Option<usize> {
        for (at, _) in line.match_indices('\\') {
            if send_command_word(&line[at..]).is_none() { continue; }
            let (_, state, _, _) = lex(&format!("{}{}", self.buf, &line[..at]), self.backslash_escapes);
            if state == LexState::Normal { return Some(at); }
        }
        None
    }

    /// Ends the statement with a `\g`-family command: the statements `head` completes with `;` run
    /// as usual, and what is left of `head` is sent with `command` (the rest of the line).
    fn end_with_send(&mut self, head: &str, command: &str) -> Result<Vec<ScriptItem>, CliError> {
        if self.buf.is_empty() { self.start_line = self.line_no; }
        self.buf.push_str(head);
        let mut items = self.drain_statements();
        if self.copy_data.is_some() {
            match &mut self.copy_tail {
                Some((tail, _)) => tail.push_str(command),
                None => self.copy_tail = Some((command.to_owned(), self.line_no)),
            }
            return Ok(items);
        }
        let text = std::mem::take(&mut self.buf);
        self.item_no += 1;
        items.push(ScriptItem {
            kind: ItemKind::Sent { command: command.trim_end_matches(['\n', '\r']).to_owned() },
            text,
            line: self.start_line,
            index: self.item_no,
        });
        self.start_line = self.line_no;
        Ok(items)
    }

    /// True when `buf` holds nothing but white space and finished comments, as between the
    /// statements of a `pg_dump` file. A backslash there starts a command.
    fn between_statements(&self) -> bool {
        if self.buf.trim().is_empty() { return true; }
        let (_, state, _, meaningful) = lex(&self.buf, self.backslash_escapes);
        !meaningful && matches!(state, LexState::Normal | LexState::LineComment)
    }

    /// Emits every complete statement in `buf`. On `COPY ... FROM stdin` it switches to
    /// data mode and keeps the rest of the line in `copy_tail`, so nothing is dropped.
    fn drain_statements(&mut self) -> Vec<ScriptItem> {
        let (semis, _, _, _) = lex(&self.buf, self.backslash_escapes);
        let mut items = Vec::new();
        let mut consumed_chars = 0usize;
        for semi in semis {
            let mut prefix: String = self.buf.chars().take(semi).skip(consumed_chars).collect();
            // `\;` is psql's own statement separator: the backslash is not part of the statement.
            if prefix.ends_with('\\') { prefix.pop(); }
            let (_, _, _, meaningful) = lex(&prefix, self.backslash_escapes);
            if meaningful {
                // Only the leading blanks go: psql sends the blanks before the `;` too, and an
                // error's LINE shows them.
                let sql = prefix.trim_start().to_owned();
                if copy_from_stdin(&sql, self.backslash_escapes) {
                    let chars: Vec<char> = self.buf.chars().collect();
                    let before_copy = chars.iter().take(consumed_chars).filter(|c| **c == '\n').count()
                        + prefix.chars().take_while(|c| c.is_whitespace()).filter(|c| *c == '\n').count();
                    let through_semi = chars.iter().take(semi + 1).filter(|c| **c == '\n').count();
                    let rest: String = chars.iter().skip(semi + 1).collect();
                    let tail_gap = rest.chars().take_while(|c| c.is_whitespace()).filter(|c| *c == '\n').count();
                    let tail = rest.trim_start().to_owned();
                    // A comment-only tail is dropped, as before, so a later `\meta` line still
                    // starts at an empty buffer.
                    let (_, state, _, meaningful) = lex(&tail, self.backslash_escapes);
                    self.copy_tail = if !meaningful && !matches!(state, LexState::Block(_)) { None } else {
                        Some((tail, self.start_line.saturating_add((through_semi + tail_gap) as u64)))
                    };
                    self.start_line = self.start_line.saturating_add(before_copy as u64);
                    self.copy_sql = Some(sql);
                    self.buf.clear();
                    self.copy_data = Some(Vec::new());
                    return items;
                }
                self.item_no += 1;
                let line = self.start_line.saturating_add(self.buf.chars().take(semi).filter(|c| *c == '\n').count() as u64);
                items.push(ScriptItem { kind: ItemKind::Statement, text: sql, line, index: self.item_no });
            }
            consumed_chars = semi + 1;
        }
        if consumed_chars > 0 {
            let chars: Vec<char> = self.buf.chars().collect();
            let removed_newlines = chars.iter().take(consumed_chars).filter(|c| **c == '\n').count() as u64;
            let remainder: String = chars.into_iter().skip(consumed_chars).collect();
            let leading_newlines = remainder.chars().take_while(|c| c.is_whitespace()).filter(|c| *c == '\n').count() as u64;
            self.buf = remainder.trim_start().to_owned();
            self.start_line = self.start_line.saturating_add(removed_newlines + leading_newlines);
        }
        items
    }

    pub fn finish(&mut self) -> Result<Vec<ScriptItem>, CliError> {
        if self.copy_data.is_some() { return Err(CliError::data("unterminated COPY data block").with_detail(format!("line {}", self.start_line))); }
        let (_, state, _depth, meaningful) = lex(&self.buf, self.backslash_escapes);
        let message = match state {
            LexState::Single(_) | LexState::Double => Some("unterminated quoted string at end of input"),
            LexState::Dollar(_) => Some("unterminated dollar-quoted string"),
            LexState::Block(_) => Some("unterminated /* comment"),
            _ => None,
        };
        if let Some(m) = message { return Err(CliError::data(m).with_detail(format!("line {}", self.start_line))); }
        if meaningful {
            self.item_no += 1;
            let item = ScriptItem { kind: ItemKind::Statement, text: std::mem::take(&mut self.buf).trim().to_owned(), line: self.start_line, index: self.item_no };
            Ok(vec![item])
        } else { self.buf.clear(); Ok(Vec::new()) }
    }

    /// The buffered text when the input ended inside a quote or a `/*` comment.
    pub fn unfinished(&self) -> Option<String> {
        if self.copy_data.is_some() { return None; }
        let open = matches!(lex(&self.buf, self.backslash_escapes).1, LexState::Single(_) | LexState::Double | LexState::Dollar(_) | LexState::Block(_));
        open.then(|| {
            let query = query_text(&self.buf);
            query.strip_suffix(';').unwrap_or(&query).trim_end_matches(['\n', '\r']).to_owned()
        })
    }

    pub fn state(&self) -> SplitState {
        if self.copy_data.is_some() { return SplitState::InCopyData; }
        if self.buf.is_empty() { return SplitState::Empty; }
        let (_, state, depth, meaningful) = lex(&self.buf, self.backslash_escapes);
        match state {
            LexState::Single(_) => SplitState::InSingleQuote,
            LexState::Double => SplitState::InDoubleQuote,
            LexState::Dollar(tag) => SplitState::InDollarQuote(tag),
            LexState::Block(n) => SplitState::InBlockComment(n),
            LexState::LineComment => if meaningful { SplitState::InStatement } else { SplitState::Empty },
            LexState::Normal if depth > 0 => SplitState::InParen(depth),
            LexState::Normal if meaningful => SplitState::InStatement,
            LexState::Normal => SplitState::Empty,
        }
    }
}

pub fn split_script(text: &str) -> Result<Vec<ScriptItem>, CliError> {
    let mut splitter = ScriptSplitter::new();
    let mut result = Vec::new();
    for line in text.split_inclusive('\n') { result.extend(splitter.push_line(line)?); }
    result.extend(splitter.finish()?);
    Ok(result)
}

#[cfg(test)]
mod atomic_body_tests {
    #[test]
    fn begin_atomic_body_is_one_statement() {
        let sql = "create or replace procedure p() language sql begin atomic select case when true then 1 end; select 2; end; select 3;";
        assert_eq!(super::lex(sql, false).0.len(), 2);
        assert_eq!(super::lex("begin; select 1; end;", false).0.len(), 3);
    }

    #[test]
    fn atomic_routine_bodies_keep_their_semicolons() {
        use super::{CliError, ScriptSplitter};
        let split_script = |text: &str| {
            let mut splitter = ScriptSplitter::new();
            let mut items = Vec::new();
            for line in text.split_inclusive('\n') {
                items.extend(splitter.push_line(line)?);
            }
            items.extend(splitter.finish()?);
            Ok::<_, CliError>(items)
        };
        let items = split_script("CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n SELECT CASE WHEN true THEN 1 END;\n SELECT 2;\nEND;\nBEGIN; SELECT 3; END;").expect("script");
        assert_eq!(items.len(), 4);
        assert!(items[0].text.ends_with("SELECT 2;\nEND"), "{}", items[0].text);
        assert_eq!(items[1].text, "BEGIN");
    }
}

#[cfg(test)]
#[path = "sql_script_tests.rs"]
mod tests;
