//! Line editing for the interactive shell: highlighting, completion and the history location.
//! Used only when the shell talks to a terminal; pipes and scripts never come through here.

use std::borrow::Cow;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::rc::Rc;

use pgarbor::lex::{lex_spans, LexKind};
use pgarbor::Session;
use rustyline::completion::Completer;
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{Behavior, ColorMode, CompletionType, Config, Context, Editor, Helper};

use crate::ctx::CliError;
use crate::render;
use crate::sql_script::SplitState;

const META_COMMANDS: &[&str] = &[
    "\\?", "\\branch", "\\conninfo", "\\d", "\\di", "\\dn", "\\ds", "\\dt", "\\dv", "\\echo", "\\l",
    "\\q", "\\timing", "\\x",
];

/// Names offered by completion, read from the catalog. Each name is already quoted as SQL needs.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    pub keywords: Vec<String>,
    pub schemas: Vec<String>,
    /// `(schema, relation, visible on the search path)`.
    pub relations: Vec<(String, String, bool)>,
    /// `(relation, column)`.
    pub columns: Vec<(String, String)>,
    pub functions: Vec<String>,
    pub settings: Vec<String>,
}

/// Cheaply clonable snapshot of the [`Catalog`].
#[derive(Debug, Default, Clone)]
pub struct Names(pub Rc<Catalog>);

impl Names {
    /// Re-read the catalog. Completion is a convenience: a query the role may not run leaves
    /// that list empty.
    pub fn refresh(&mut self, session: &mut Session) {
        let keywords = if self.0.keywords.is_empty() {
            first_column(query(session, "SELECT word FROM pg_catalog.pg_get_keywords() ORDER BY 1"))
        } else {
            self.0.keywords.clone()
        };
        let user_schema = "n.nspname <> 'pg_toast'";
        let relations = query(session, &format!(
            "SELECT pg_catalog.quote_ident(n.nspname), pg_catalog.quote_ident(c.relname), pg_catalog.pg_table_is_visible(c.oid) \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r','p','v','m','f','S') AND {user_schema} ORDER BY 2, 1"));
        let columns = query(session,
            "SELECT pg_catalog.quote_ident(c.relname), pg_catalog.quote_ident(a.attname) \
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r','p','v','m','f') \
             AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast') ORDER BY 1, 2");
        let mut pairs = columns.into_iter().filter_map(|row| {
            let mut row = row.into_iter();
            Some((row.next()?, row.next()?))
        }).collect::<Vec<_>>();
        pairs.dedup();
        self.0 = Rc::new(Catalog {
            keywords,
            schemas: first_column(query(session,
                "SELECT pg_catalog.quote_ident(nspname) FROM pg_catalog.pg_namespace WHERE nspname !~ '^pg_toast' ORDER BY 1")),
            relations: relations.into_iter().filter_map(|row| {
                let mut row = row.into_iter();
                Some((row.next()?, row.next()?, row.next()? == "t"))
            }).collect(),
            columns: pairs,
            functions: first_column(query(session,
                "SELECT DISTINCT pg_catalog.quote_ident(proname) FROM pg_catalog.pg_proc ORDER BY 1")),
            settings: first_column(query(session, "SELECT name FROM pg_catalog.pg_settings ORDER BY 1")),
        });
    }
}

fn query(session: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let out = session.simple_query_raw(sql);
    if out.error.is_some() {
        return Vec::new();
    }
    let Some(pgarbor::StatementResult::Rows { columns, rows, .. }) = out.statements.first().map(|s| &s.result) else {
        return Vec::new();
    };
    match render::rows_to_table(session, columns, rows) {
        Ok(table) => table.rows.into_iter().map(|row| row.into_iter().map(Option::unwrap_or_default).collect()).collect(),
        Err(_) => Vec::new(),
    }
}

fn first_column(rows: Vec<Vec<String>>) -> Vec<String> {
    rows.into_iter().filter_map(|row| row.into_iter().next()).collect()
}

/// The text that puts the lexer in the state the previous lines left it in.
fn carried_over(state: &SplitState) -> Cow<'static, str> {
    match state {
        SplitState::InSingleQuote => Cow::Borrowed("'"),
        SplitState::InDoubleQuote => Cow::Borrowed("\""),
        SplitState::InDollarQuote(tag) => Cow::Owned(tag.clone()),
        SplitState::InBlockComment(_) => Cow::Borrowed("/*"),
        _ => Cow::Borrowed(""),
    }
}

/// Token spans of `line` (byte ranges within `line`), given the state it starts in.
fn line_spans(line: &str, state: &SplitState) -> Vec<(std::ops::Range<usize>, LexKind)> {
    let prefix = carried_over(state);
    let skip = prefix.len();
    lex_spans(&format!("{prefix}{line}"))
        .into_iter()
        .filter(|(range, _)| range.end > skip)
        .map(|(range, kind)| (range.start.saturating_sub(skip)..range.end - skip, kind))
        .collect()
}

/// `line` with ANSI colors on keywords, literals, numbers and comments.
pub fn highlight(line: &str, state: &SplitState, keywords: &[String]) -> String {
    if *state == SplitState::Empty && line.trim_start().starts_with('\\') {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut done = 0;
    for (range, kind) in line_spans(line, state) {
        let Some(text) = line.get(range.clone()) else { continue };
        let color = match kind {
            LexKind::Word if keywords.binary_search(&text.to_ascii_lowercase()).is_ok() => "\x1b[1;34m",
            LexKind::String => "\x1b[32m",
            LexKind::Number => "\x1b[36m",
            LexKind::Comment => "\x1b[90m",
            _ => continue,
        };
        out.push_str(line.get(done..range.start).unwrap_or(""));
        out.push_str(color);
        out.push_str(text);
        out.push_str("\x1b[0m");
        done = range.end;
    }
    out.push_str(line.get(done..).unwrap_or(""));
    out
}

/// Where the possibly qualified name ending at the end of `head` starts. Quoted identifiers are
/// single tokens, so the spaces and dots inside them stay part of the name.
fn name_start(head: &str, state: &SplitState) -> usize {
    let mut start = head.len();
    for (range, kind) in line_spans(head, state).into_iter().rev() {
        let part = match kind {
            LexKind::Word | LexKind::QuotedIdent | LexKind::Number => true,
            LexKind::Punct => head.get(range.clone()) == Some("."),
            _ => false,
        };
        if !part || range.end != start {
            break;
        }
        start = range.start;
    }
    start
}

/// Split a typed name at its last dot outside double quotes.
fn split_qualifier(word: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let mut dot = None;
    for (i, c) in word.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => dot = Some(i),
            _ => {}
        }
    }
    let dot = dot?;
    Some((word.get(..dot)?, word.get(dot + 1..)?))
}

/// Completion at byte `pos` of `line`: where the replaced text starts, and the replacements.
pub fn complete(line: &str, pos: usize, state: &SplitState, names: &Catalog) -> (usize, Vec<String>) {
    let Some(head) = line.get(..pos) else { return (pos, Vec::new()) };
    if *state == SplitState::Empty && head.trim_start().starts_with('\\') {
        let start = head.find('\\').unwrap_or(0);
        let command = head.get(start..).unwrap_or("");
        if !command.contains(char::is_whitespace) {
            let found = META_COMMANDS.iter().filter(|c| c.starts_with(command)).map(|c| (*c).to_string());
            return (start, found.collect());
        }
    }
    // Nothing to offer inside a literal or comment.
    let inside_text = line_spans(head, state).last().is_some_and(|(range, kind)| {
        let open = range.end == head.len();
        match kind {
            LexKind::Comment => open,
            LexKind::String => open && !(head.ends_with('\'') && head.matches('\'').count() % 2 == 0),
            _ => false,
        }
    });
    if inside_text {
        return (pos, Vec::new());
    }
    let start = name_start(head, state);
    let word = head.get(start..).unwrap_or("");
    let before = head.get(..start).unwrap_or("").trim_end();
    let previous = before.rsplit(|c: char| c.is_whitespace() || c == '(').next().unwrap_or("").to_ascii_lowercase();

    // `qualifier.rest`: relations of a schema, else columns of a relation.
    if let Some((qualifier, rest)) = split_qualifier(word) {
        let in_schema = names.relations.iter().filter(|(s, _, _)| same(s, qualifier)).map(|(_, r, _)| r);
        let of_relation = names.columns.iter().filter(|(r, _)| same(r, qualifier)).map(|(_, c)| c);
        let found = matching(in_schema.chain(of_relation), rest).map(|name| format!("{qualifier}.{name}"));
        return (start, sorted(found.collect()));
    }
    let visible = names.relations.iter().filter(|(_, _, visible)| *visible).map(|(_, r, _)| r);
    let found: Vec<String> = match previous.as_str() {
        "from" | "join" | "into" | "update" | "table" | "truncate" | "view" | "\\d" | "\\dt" | "\\di" | "\\ds" | "\\dv" => {
            matching(visible.chain(names.schemas.iter()), word).cloned().collect()
        }
        "schema" => matching(names.schemas.iter(), word).cloned().collect(),
        "set" | "show" | "reset" => matching(names.settings.iter(), word).cloned().collect(),
        _ if word.is_empty() => Vec::new(),
        _ => {
            let upper = !word.chars().any(char::is_lowercase);
            let keywords = matching(names.keywords.iter(), word)
                .map(|k| if upper { k.to_ascii_uppercase() } else { k.clone() });
            let identifiers = names.columns.iter().map(|(_, c)| c).chain(visible).chain(names.functions.iter());
            keywords.chain(matching(identifiers, word).cloned()).collect()
        }
    };
    (start, sorted(found))
}

/// Does the typed text name this catalog entry? Unquoted input folds to lower case.
fn same(name: &str, typed: &str) -> bool {
    if typed.starts_with('"') { name == typed } else { name == typed.to_ascii_lowercase() }
}

fn matching<'a>(names: impl Iterator<Item = &'a String>, typed: &str) -> impl Iterator<Item = &'a String> {
    let quoted = typed.starts_with('"');
    let typed = if quoted { typed.to_string() } else { typed.to_ascii_lowercase() };
    names.filter(move |name| name.starts_with(&typed))
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

/// The rustyline helper. The shell updates it before each line.
#[derive(Debug)]
pub struct ShellHelper {
    names: Names,
    state: SplitState,
    color: bool,
}

impl ShellHelper {
    pub fn update(&mut self, names: Names, state: SplitState) {
        self.names = names;
        self.state = state;
    }
}

impl Completer for ShellHelper {
    type Candidate = String;

    fn complete(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> rustyline::Result<(usize, Vec<String>)> {
        Ok(complete(line, pos, &self.state, &self.names.0))
    }
}

impl Highlighter for ShellHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        if self.color {
            Cow::Owned(highlight(line, &self.state, &self.names.0.keywords))
        } else {
            Cow::Borrowed(line)
        }
    }

    fn highlight_char(&self, _line: &str, _pos: usize, kind: CmdKind) -> bool {
        self.color && kind != CmdKind::MoveCursor
    }
}

impl Hinter for ShellHelper {
    type Hint = String;
}

impl Validator for ShellHelper {}

impl Helper for ShellHelper {}

/// Editing needs a terminal on both ends; `TERM=dumb` keeps the plain loop.
pub fn terminal_supports_editing() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

/// `NO_COLOR` (https://no-color.org): any non-empty value disables color.
fn color_wanted() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

pub fn editor() -> Result<Editor<ShellHelper, DefaultHistory>, CliError> {
    let failed = |e: rustyline::error::ReadlineError| CliError::usage(format!("could not start line editing: {e}"));
    let color = color_wanted();
    let config = Config::builder()
        .behavior(Behavior::PreferTerm)
        .completion_type(CompletionType::List)
        .color_mode(if color { ColorMode::Enabled } else { ColorMode::Disabled })
        .max_history_size(2000)
        .map_err(failed)?
        .build();
    let mut editor = Editor::with_config(config).map_err(failed)?;
    editor.set_helper(Some(ShellHelper { names: Names::default(), state: SplitState::Empty, color }));
    Ok(editor)
}

/// `$PGARBOR_HISTORY`, else `~/.pgarbor_history`. An empty variable turns history files off.
pub fn history_path() -> Option<PathBuf> {
    match std::env::var_os("PGARBOR_HISTORY") {
        Some(path) => (!path.is_empty()).then(|| PathBuf::from(path)),
        None => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".pgarbor_history")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Catalog {
        let s = |v: &str| v.to_string();
        Catalog {
            keywords: vec![s("from"), s("select")],
            schemas: vec![s("public"), s("sales")],
            relations: vec![(s("public"), s("orders"), true), (s("sales"), s("leads"), false)],
            columns: vec![(s("orders"), s("order_id"))],
            functions: vec![s("sum")],
            settings: vec![s("search_path")],
        }
    }

    fn at(line: &str) -> Vec<String> {
        complete(line, line.len(), &SplitState::Empty, &names()).1
    }

    #[test]
    fn completes_by_context() {
        assert_eq!(at("SEL"), ["SELECT"]);
        assert_eq!(at("sel"), ["select"]);
        assert_eq!(at("select * from or"), ["orders"]);
        assert_eq!(at("select * from sales."), ["sales.leads"]);
        assert_eq!(at("select orders.or"), ["orders.order_id"]);
        assert_eq!(at("set sea"), ["search_path"]);
        assert_eq!(at("\\dt"), ["\\dt"]);
        assert!(at("select 'sel").is_empty());
        assert!(at("select 1 -- sel").is_empty());
    }

    #[test]
    fn completes_quoted_identifiers_holding_spaces_and_dots() {
        let s = String::from;
        let names = Catalog {
            schemas: vec![s("\"My.Shop\"")],
            relations: vec![(s("\"My.Shop\""), s("\"Sales Orders\""), true)],
            columns: vec![(s("\"Sales Orders\""), s("\"Order Id\""))],
            ..Catalog::default()
        };
        let at = |line: &str| {
            let (start, found) = complete(line, line.len(), &SplitState::Empty, &names);
            (line[start..].to_string(), found)
        };
        assert_eq!(at("select * from \"Sales O"), (s("\"Sales O"), vec![s("\"Sales Orders\"")]));
        assert_eq!(
            at("select * from \"My.Shop\".\"Sales "),
            (s("\"My.Shop\".\"Sales "), vec![s("\"My.Shop\".\"Sales Orders\"")])
        );
        assert_eq!(
            at("select \"Sales Orders\".\"Order "),
            (s("\"Sales Orders\".\"Order "), vec![s("\"Sales Orders\".\"Order Id\"")])
        );
    }

    #[test]
    fn highlights_tokens_and_continuation_lines() {
        let keywords = names().keywords;
        assert_eq!(
            highlight("select x, 'a'", &SplitState::Empty, &keywords),
            "\x1b[1;34mselect\x1b[0m x, \x1b[32m'a'\x1b[0m"
        );
        assert_eq!(
            highlight("b' from t", &SplitState::InSingleQuote, &keywords),
            "\x1b[32mb'\x1b[0m \x1b[1;34mfrom\x1b[0m t"
        );
    }
}
