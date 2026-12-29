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
use rustyline::history::{DefaultHistory, History, SearchDirection};
use rustyline::validate::Validator;
use rustyline::{Behavior, ColorMode, CompletionType, Config, Context, Editor, Helper};

use crate::config::Theme;
use crate::ctx::CliError;
use crate::render;
use crate::sql_script::SplitState;

/// Arguments `\branch` takes.
const BRANCH_ARGUMENTS: &[&str] = &["create", "delete", "diff", "list", "switch", "tree", "undo"];

/// Relation kinds (`pg_class.relkind`) that SQL names: every relation but the indexes.
const SQL_RELATION_KINDS: &str = "rpvmfS";

/// Words that end a name in FROM and JOIN clauses, so they are never taken for an alias.
const RESERVED: &[&str] = &[
    "and", "as", "cross", "except", "fetch", "for", "from", "full", "group", "having", "in", "inner", "intersect",
    "into", "join", "lateral", "left", "limit", "natural", "not", "offset", "on", "only", "or", "order", "outer",
    "returning", "right", "select", "set", "tablesample", "then", "union", "using", "values", "where", "window", "with",
];

/// A relation offered by completion. Names are quoted as SQL needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    /// Visible on the search path.
    pub visible: bool,
    /// `pg_class.relkind`: `r` table, `p` partitioned table, `v` view, `m` materialized view,
    /// `f` foreign table, `S` sequence, `i` and `I` index.
    pub kind: char,
}

/// Names offered by completion, read from the catalog. Each name is already quoted as SQL needs.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    pub keywords: Vec<String>,
    pub schemas: Vec<String>,
    pub relations: Vec<Relation>,
    /// `(schema, relation, column)`.
    pub columns: Vec<(String, String, String)>,
    pub functions: Vec<String>,
    pub settings: Vec<String>,
    pub branches: Vec<String>,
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
            "SELECT pg_catalog.quote_ident(n.nspname), pg_catalog.quote_ident(c.relname), pg_catalog.pg_table_is_visible(c.oid), c.relkind::text \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r','p','v','m','f','S','i','I') AND {user_schema} ORDER BY 2, 1"));
        let columns = query(session,
            "SELECT pg_catalog.quote_ident(n.nspname), pg_catalog.quote_ident(c.relname), pg_catalog.quote_ident(a.attname) \
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r','p','v','m','f') \
             AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast') ORDER BY 1, 2, 3");
        let mut triples = columns.into_iter().filter_map(|row| {
            let mut row = row.into_iter();
            Some((row.next()?, row.next()?, row.next()?))
        }).collect::<Vec<_>>();
        triples.dedup();
        self.0 = Rc::new(Catalog {
            keywords,
            schemas: first_column(query(session,
                "SELECT pg_catalog.quote_ident(nspname) FROM pg_catalog.pg_namespace WHERE nspname !~ '^pg_toast' ORDER BY 1")),
            relations: relations.into_iter().filter_map(|row| {
                let mut row = row.into_iter();
                let (schema, name, visible, kind) = (row.next()?, row.next()?, row.next()? == "t", row.next()?);
                Some(Relation { schema, name, visible, kind: kind.chars().next()? })
            }).collect(),
            columns: triples,
            functions: first_column(query(session,
                "SELECT DISTINCT pg_catalog.quote_ident(proname) FROM pg_catalog.pg_proc ORDER BY 1")),
            settings: first_column(query(session, "SELECT name FROM pg_catalog.pg_settings ORDER BY 1")),
            branches: session
                .database()
                .list_branches(false)
                .map(|list| {
                    let mut names: Vec<String> = list.into_iter().map(|b| b.name).collect();
                    names.sort();
                    names
                })
                .unwrap_or_default(),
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

/// The escape sequences that color each kind of token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub keyword: &'static str,
    pub string: &'static str,
    pub number: &'static str,
    pub comment: &'static str,
    pub quoted: &'static str,
    pub operator: &'static str,
    /// The name of a backslash command.
    pub meta: &'static str,
}

/// The colors of a theme. `Dark` is what the shell has always used.
pub fn palette(theme: Theme) -> Palette {
    match theme {
        Theme::Dark => Palette { keyword: "\x1b[1;34m", string: "\x1b[32m", number: "\x1b[36m", comment: "\x1b[90m", quoted: "\x1b[33m", operator: "\x1b[35m", meta: "\x1b[1;35m" },
        Theme::Light => Palette { keyword: "\x1b[1;34m", string: "\x1b[32m", number: "\x1b[35m", comment: "\x1b[38;5;242m", quoted: "\x1b[33m", operator: "\x1b[35m", meta: "\x1b[1;35m" },
    }
}

/// `line` with ANSI colors on keywords, literals, numbers and comments.
pub fn highlight(line: &str, state: &SplitState, keywords: &[String], palette: &Palette) -> String {
    if *state == SplitState::Empty {
        // A meta command colors its name only; its arguments are not SQL.
        let start = line.len() - line.trim_start().len();
        if let Some(rest) = line.get(start..).and_then(|l| l.strip_prefix('\\')) {
            let end = start + 1 + rest.find(char::is_whitespace).unwrap_or(rest.len());
            return format!("{}{}{}\x1b[0m{}", &line[..start], palette.meta, &line[start..end], &line[end..]);
        }
    }
    let mut out = String::with_capacity(line.len());
    let mut done = 0;
    for (range, kind) in line_spans(line, state) {
        let Some(text) = line.get(range.clone()) else { continue };
        let color = match kind {
            LexKind::Word if keywords.binary_search(&text.to_ascii_lowercase()).is_ok() => palette.keyword,
            LexKind::String => palette.string,
            LexKind::Number => palette.number,
            LexKind::Comment => palette.comment,
            LexKind::QuotedIdent => palette.quoted,
            LexKind::Punct if is_operator(text) => palette.operator,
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

/// Operator tokens such as `=`, `<>`, `||` and `::`. Delimiters (`(`, `,`, `;`, `.`) are not.
fn is_operator(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| "+-*/<>=~!@#%^&|`?:".contains(c))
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

/// Relation kinds a `\d` command lists, or `None` for the other commands.
fn listed_kinds(command: &str) -> Option<&'static str> {
    crate::meta::find(command.strip_prefix('\\')?)?.kinds
}

/// Names that the FROM and JOIN clauses of `text` bring into scope, as `(name the statement
/// uses, schema if written, relation)`. The name is the alias when one is given, else the
/// relation. Names are normalized as SQL folds them: unquoted lower case, quoted kept as written.
fn scope(text: &str) -> Vec<(String, Option<String>, String)> {
    let spans = lex_spans(text);
    let token = |i: usize| spans.get(i).and_then(|(range, kind)| Some((text.get(range.clone())?, *kind)));
    let ident = |i: usize| match token(i)? {
        (t, LexKind::QuotedIdent) => Some(t.to_string()),
        (t, LexKind::Word) if !RESERVED.contains(&t.to_ascii_lowercase().as_str()) => Some(t.to_ascii_lowercase()),
        _ => None,
    };
    let keyword = |i: usize, word: &str| matches!(token(i), Some((t, LexKind::Word)) if t.eq_ignore_ascii_case(word));
    let mut out = Vec::new();
    let mut i = 0;
    while i < spans.len() {
        let from = keyword(i, "from");
        if !from && !keyword(i, "join") {
            i += 1;
            continue;
        }
        i += 1;
        loop {
            // `[schema.]relation`, then an optional alias.
            let (schema, relation, mut next) = match (ident(i), token(i + 1)) {
                (Some(first), Some((".", LexKind::Punct))) => match ident(i + 2) {
                    Some(second) => (Some(first), second, i + 3),
                    None => break,
                },
                (Some(first), _) => (None, first, i + 1),
                _ => break,
            };
            if keyword(next, "as") {
                next += 1;
            }
            let mut name = relation.clone();
            if let Some(alias) = ident(next) {
                name = alias;
                next += 1;
            }
            out.push((name, schema, relation));
            i = next;
            // `FROM a, b` names several relations.
            if !(from && matches!(token(i), Some((",", LexKind::Punct)))) {
                break;
            }
            i += 1;
        }
    }
    out
}

/// Columns of the relations in `targets`, which are `(schema if written, relation)`.
fn columns_of<'a>(names: &'a Catalog, targets: &[(Option<String>, String)]) -> Vec<&'a String> {
    names
        .columns
        .iter()
        .filter(|(schema, relation, _)| {
            targets.iter().any(|(s, r)| r == relation && s.as_ref().is_none_or(|s| s == schema))
        })
        .map(|(_, _, column)| column)
        .collect()
}

/// Completion at byte `pos` of `line`: where the replaced text starts, and the replacements.
/// `pending` is the statement's earlier lines, which can hold the FROM clause that names an alias.
pub fn complete(line: &str, pos: usize, state: &SplitState, names: &Catalog, pending: &str) -> (usize, Vec<String>) {
    let Some(head) = line.get(..pos) else { return (pos, Vec::new()) };
    if *state == SplitState::Empty && head.trim_start().starts_with('\\') {
        let start = head.find('\\').unwrap_or(0);
        let command = head.get(start..).unwrap_or("");
        if !command.contains(char::is_whitespace) {
            let found = crate::meta::COMMANDS.iter().map(|c| format!("\\{}", c.names[0])).filter(|c| c.starts_with(command));
            return (start, found.collect());
        }
        if let Some((replace_start, candidates)) = complete_branch_meta(head, names) {
            return (replace_start, candidates);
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
    let command = previous.trim_end_matches('+');
    if command == "\\branch" {
        return (start, BRANCH_ARGUMENTS.iter().filter(|a| a.starts_with(word)).map(|a| (*a).to_string()).collect());
    }
    let kinds = listed_kinds(command).unwrap_or(SQL_RELATION_KINDS);

    // `qualifier.rest`: columns of a relation (by its alias, if one is in scope), relations of a
    // schema, or columns of `schema.relation`.
    if let Some((qualifier, rest)) = split_qualifier(word) {
        let found: Vec<String> = match split_qualifier(qualifier) {
            Some((schema, relation)) => {
                let targets = [(Some(normal(schema)), normal(relation))];
                matching(columns_of(names, &targets).into_iter(), rest).map(|column| format!("{qualifier}.{column}")).collect()
            }
            None => {
                let name = normal(qualifier);
                let in_schema = names.relations.iter().filter(|r| r.schema == name && kinds.contains(r.kind)).map(|r| &r.name);
                // A table that FROM renames is hidden under its alias, as in SQL.
                let scoped = scope(&format!("{pending}{line}"));
                let mut targets: Vec<(Option<String>, String)> = scoped
                    .iter()
                    .filter(|(used, _, _)| *used == name)
                    .map(|(_, schema, relation)| (schema.clone(), relation.clone()))
                    .collect();
                if targets.is_empty() && !scoped.iter().any(|(_, _, relation)| *relation == name) {
                    targets.push((None, name.clone()));
                }
                let of_relation = columns_of(names, &targets);
                matching(in_schema.chain(of_relation), rest).map(|item| format!("{qualifier}.{item}")).collect()
            }
        };
        return (start, sorted(found));
    }
    let listed = names.relations.iter().filter(|r| r.visible && kinds.contains(r.kind)).map(|r| &r.name);
    let found: Vec<String> = if listed_kinds(command).is_some() {
        matching(listed.chain(names.schemas.iter()), word).cloned().collect()
    } else {
        match previous.as_str() {
            "from" | "join" | "into" | "update" | "table" | "truncate" | "view" => {
                matching(listed.chain(names.schemas.iter()), word).cloned().collect()
            }
            "schema" => matching(names.schemas.iter(), word).cloned().collect(),
            "set" | "show" | "reset" => matching(names.settings.iter(), word).cloned().collect(),
            _ if word.is_empty() => Vec::new(),
            _ => {
                let upper = !word.chars().any(char::is_lowercase);
                let keywords = matching(names.keywords.iter(), word)
                    .map(|k| if upper { k.to_ascii_uppercase() } else { k.clone() });
                let columns = names.columns.iter().map(|(_, _, c)| c);
                let identifiers = columns.chain(listed).chain(names.functions.iter());
                keywords.chain(matching(identifiers, word).cloned()).collect()
            }
        }
    };
    (start, sorted(found))
}

fn complete_branch_meta(head: &str, names: &Catalog) -> Option<(usize, Vec<String>)> {
    let start = head.find('\\')?;
    let body = head.get(start..)?;
    let cmd_end = body.find(char::is_whitespace)?;
    let cmd = body.get(..cmd_end)?;
    if cmd != "\\branch" && cmd != "\\c" {
        return None;
    }
    let rest_offset = start + cmd_end;
    let rest = head.get(rest_offset..)?;
    let trailing_ws = rest.ends_with(char::is_whitespace);

    let mut words: Vec<(usize, &str)> = Vec::new();
    let mut in_word = false;
    let mut word_start = 0;
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            if in_word {
                if let Some(w) = rest.get(word_start..idx) {
                    words.push((rest_offset + word_start, w));
                }
                in_word = false;
            }
        } else if !in_word {
            in_word = true;
            word_start = idx;
        }
    }
    if in_word {
        if let Some(w) = rest.get(word_start..) {
            words.push((rest_offset + word_start, w));
        }
    }

    let (replace_start, word, prev_len) = if trailing_ws {
        (head.len(), "", words.len())
    } else if let Some(&(pos, w)) = words.last() {
        (pos, w, words.len().saturating_sub(1))
    } else {
        (head.len(), "", 0)
    };
    let prev = |i: usize| words.get(i).map(|(_, w)| *w);
    let match_branches = |prefix: &str| {
        names
            .branches
            .iter()
            .filter(|b| b.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>()
    };

    if cmd == "\\c" {
        return if prev_len == 0 {
            Some((replace_start, match_branches(word)))
        } else {
            Some((replace_start, Vec::new()))
        };
    }

    let candidates = match prev_len {
        0 => BRANCH_ARGUMENTS
            .iter()
            .filter(|a| a.starts_with(word))
            .map(|a| (*a).to_string())
            .collect(),
        1 if matches!(prev(0), Some("switch" | "delete" | "diff" | "undo")) => match_branches(word),
        2 if prev(0) == Some("create") => match_branches(word),
        _ => Vec::new(),
    };
    Some((replace_start, candidates))
}

/// A typed name as SQL folds it: unquoted names fold to lower case, quoted names keep their quotes.
fn normal(name: &str) -> String {
    if name.starts_with('"') { name.to_string() } else { name.to_ascii_lowercase() }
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
    /// The statement's lines before the current one.
    pending: String,
    color: bool,
    palette: Palette,
}

impl ShellHelper {
    pub fn update(&mut self, names: Names, state: SplitState, pending: String) {
        self.names = names;
        self.state = state;
        self.pending = pending;
    }
}

impl Completer for ShellHelper {
    type Candidate = String;

    fn complete(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> rustyline::Result<(usize, Vec<String>)> {
        Ok(complete(line, pos, &self.state, &self.names.0, &self.pending))
    }
}

impl Highlighter for ShellHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        if self.color {
            Cow::Owned(highlight(line, &self.state, &self.names.0.keywords, &self.palette))
        } else {
            Cow::Borrowed(line)
        }
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        if self.color { Cow::Owned(format!("\x1b[90m{hint}\x1b[0m")) } else { Cow::Borrowed(hint) }
    }

    fn highlight_char(&self, _line: &str, _pos: usize, kind: CmdKind) -> bool {
        self.color && kind != CmdKind::MoveCursor
    }
}

impl Hinter for ShellHelper {
    type Hint = String;

    /// Hints are a color feature: with color off (`NO_COLOR`) nothing is suggested.
    fn hint(&self, line: &str, pos: usize, ctx: &Context<'_>) -> Option<String> {
        if !self.color {
            return None;
        }
        history_hint(line, pos, ctx.history())
    }
}

/// The rest of the newest single-line history entry that starts with the text typed so far.
/// Only at the end of the line, and only for text that is not blank.
pub fn history_hint(line: &str, pos: usize, history: &dyn History) -> Option<String> {
    if pos != line.len() || line.trim().is_empty() {
        return None;
    }
    (0..history.len()).rev().find_map(|idx| {
        let found = history.get(idx, SearchDirection::Forward).ok().flatten()?;
        let entry: &str = &found.entry;
        (!entry.contains('\n') && entry.len() > line.len() && entry.starts_with(line)).then(|| entry[line.len()..].to_string())
    })
}

impl Validator for ShellHelper {}

impl Helper for ShellHelper {}

/// Editing needs a terminal on both ends; `TERM=dumb` keeps the plain loop.
pub fn terminal_supports_editing() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

/// `color` is `Ctx::color_out` (the one rule lives in `crate::style`).
pub fn editor(settings: &crate::config::Config, color: bool) -> Result<Editor<ShellHelper, DefaultHistory>, CliError> {
    let failed = |e: rustyline::error::ReadlineError| CliError::usage(format!("could not start line editing: {e}"));
    let config = Config::builder()
        .behavior(Behavior::PreferTerm)
        .completion_type(CompletionType::List)
        .color_mode(if color { ColorMode::Enabled } else { ColorMode::Disabled })
        .max_history_size(settings.history_size)
        .map_err(failed)?
        .build();
    let mut editor = Editor::with_config(config).map_err(failed)?;
    editor.set_helper(Some(ShellHelper { names: Names::default(), state: SplitState::Empty, pending: String::new(), color, palette: palette(settings.theme) }));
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

    fn rel(schema: &str, name: &str, visible: bool, kind: char) -> Relation {
        Relation { schema: schema.to_string(), name: name.to_string(), visible, kind }
    }

    fn names() -> Catalog {
        let s = |v: &str| v.to_string();
        Catalog {
            keywords: vec![s("from"), s("select")],
            schemas: vec![s("public"), s("sales")],
            relations: vec![rel("public", "orders", true, 'r'), rel("sales", "leads", false, 'r'), rel("public", "orders_pkey", true, 'i')],
            columns: vec![(s("public"), s("orders"), s("order_id"))],
            functions: vec![s("sum")],
            settings: vec![s("search_path")],
            branches: vec![s("feature/login"), s("main"), s("pr-42")],
        }
    }

    fn at(line: &str) -> Vec<String> {
        complete(line, line.len(), &SplitState::Empty, &names(), "").1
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
    fn completes_columns_through_aliases_and_schemas() {
        let names = names();
        let at = |line: &str, pending: &str| complete(line, line.len(), &SplitState::Empty, &names, pending);
        // The cursor sits before the FROM clause that names the alias.
        assert_eq!(complete("select o.or from orders o", 11, &SplitState::Empty, &names, ""), (7, vec!["o.order_id".to_string()]));
        assert_eq!(at("o.or", "select *\nfrom orders o\nwhere ").1, ["o.order_id"]);
        assert_eq!(at("select public.orders.or", "").1, ["public.orders.order_id"]);
        assert_eq!(at("select orders.or", "").1, ["orders.order_id"]);
        // The table is hidden under its alias.
        assert!(complete("select orders.or from orders o", 16, &SplitState::Empty, &names, "").1.is_empty());
        assert!(at("select * from orders_", "").1.is_empty());
    }

    #[test]
    fn completes_meta_command_arguments() {
        assert_eq!(
            at("\\branch "),
            ["create", "delete", "diff", "list", "switch", "tree", "undo"]
        );
        assert_eq!(at("\\branch l"), ["list"]);
        assert_eq!(at("\\branch s"), ["switch"]);
        assert_eq!(at("\\branch switch "), ["feature/login", "main", "pr-42"]);
        assert_eq!(at("\\branch switch feature/"), ["feature/login"]);
        assert_eq!(at("\\branch delete pr-"), ["pr-42"]);
        assert_eq!(at("\\branch diff m"), ["main"]);
        assert_eq!(at("\\branch undo "), ["feature/login", "main", "pr-42"]);
        assert_eq!(at("\\branch create newb m"), ["main"]);
        assert!(at("\\branch create ").is_empty());
        assert_eq!(at("\\c f"), ["feature/login"]);
        assert_eq!(at("\\di "), ["orders_pkey", "public", "sales"]);
        assert_eq!(at("\\dt "), ["orders", "public", "sales"]);
        assert_eq!(at("\\dt+ or"), ["orders"]);
    }

    #[test]
    fn completes_quoted_identifiers_holding_spaces_and_dots() {
        let s = String::from;
        let names = Catalog {
            schemas: vec![s("\"My.Shop\"")],
            relations: vec![rel("\"My.Shop\"", "\"Sales Orders\"", true, 'r')],
            columns: vec![(s("\"My.Shop\""), s("\"Sales Orders\""), s("\"Order Id\""))],
            ..Catalog::default()
        };
        let at = |line: &str| {
            let (start, found) = complete(line, line.len(), &SplitState::Empty, &names, "");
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
    fn light_theme_uses_its_own_number_and_comment_colors() {
        let keywords = vec!["select".to_string()];
        let light = highlight("select 1 -- c", &SplitState::Empty, &keywords, &palette(Theme::Light));
        assert_eq!(light, "\x1b[1;34mselect\x1b[0m \x1b[35m1\x1b[0m \x1b[38;5;242m-- c\x1b[0m");
        let dark = highlight("select 1 -- c", &SplitState::Empty, &keywords, &palette(Theme::Dark));
        assert_ne!(light, dark);
        assert!(dark.contains("\x1b[36m1"), "{dark}");
        assert!(dark.contains("\x1b[36m1"), "{dark}");
    }

    #[test]
    fn highlights_quoted_identifiers_operators_and_meta_names() {
        let keywords = names().keywords;
        assert_eq!(
            highlight("select \"a b\" <> 1", &SplitState::Empty, &keywords, &palette(Theme::Dark)),
            "\x1b[1;34mselect\x1b[0m \x1b[33m\"a b\"\x1b[0m \x1b[35m<>\x1b[0m \x1b[36m1\x1b[0m"
        );
        assert_eq!(highlight("  \\dt orders", &SplitState::Empty, &keywords, &palette(Theme::Dark)), "  \x1b[1;35m\\dt\x1b[0m orders");
        assert_eq!(highlight("\\", &SplitState::Empty, &keywords, &palette(Theme::Dark)), "\x1b[1;35m\\\x1b[0m");
        assert_eq!(highlight("a(b), c;", &SplitState::Empty, &keywords, &palette(Theme::Dark)), "a(b), c;");
        // The rest of a dollar-quoted body is one string, and SQL after its closing tag is colored.
        assert_eq!(
            highlight("select 2 $body$ from t", &SplitState::InDollarQuote("$body$".into()), &keywords, &palette(Theme::Dark)),
            "\x1b[32mselect 2 $body$\x1b[0m \x1b[1;34mfrom\x1b[0m t"
        );
    }

    #[test]
    fn hints_the_newest_single_line_entry_at_the_end_of_the_line() {
        let mut history = DefaultHistory::new();
        history.add("select 1").unwrap();
        history.add("select * from t\nwhere x").unwrap();
        history.add("select 12").unwrap();
        assert_eq!(history_hint("sel", 3, &history).as_deref(), Some("ect 12"));
        assert_eq!(history_hint("select 1", 8, &history).as_deref(), Some("2"));
        assert_eq!(history_hint("select * from", 13, &history), None);
        assert_eq!(history_hint("sel", 2, &history), None);
        assert_eq!(history_hint("   ", 3, &history), None);
        assert_eq!(history_hint("zzz", 3, &history), None);
    }

    #[test]
    fn highlights_tokens_and_continuation_lines() {
        let keywords = names().keywords;
        assert_eq!(
            highlight("select x, 'a'", &SplitState::Empty, &keywords, &palette(Theme::Dark)),
            "\x1b[1;34mselect\x1b[0m x, \x1b[32m'a'\x1b[0m"
        );
        assert_eq!(
            highlight("b' from t", &SplitState::InSingleQuote, &keywords, &palette(Theme::Dark)),
            "\x1b[32mb'\x1b[0m \x1b[1;34mfrom\x1b[0m t"
        );
    }
}
