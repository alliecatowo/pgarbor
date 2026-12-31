//! The SQL/JSON syntax sqlparser 0.63 cannot parse (PG `gram.y` `json_func_expr`, `json_table`,
//! `json_predicate`, `json_array_constructor`), rewritten on the token stream using typed
//! [`crate::table_layout::SyntaxMarker`] entries keyed by exact token `Span`.
//!
//! * `JSON_VALUE` / `JSON_QUERY` / `JSON_EXISTS` / `JSON_TABLE` calls become a call of
//!   `SQLJSON_PLACEHOLDER`. Its first argument is a jsonb description of the clauses; the expressions
//!   and type names follow as ordinary arguments (`CAST(NULL AS type)` for a type), which the
//!   description refers to by number. `binder::expr_sqljson` reads it back.
//! * `x IS [NOT] JSON [kind] [WITH UNIQUE KEYS]` becomes `x IS NULL IN (IS_JSON_PLACEHOLDER)`.
//! * `FORMAT JSON` on a constructor argument wraps it in `VALUE_FORMAT_PLACEHOLDER`;
//!   `JSON(x ..)` with `WITH UNIQUE KEYS` becomes `JSON_CTOR_UNIQUE_PLACEHOLDER(x)`;
//!   `JSON_ARRAY(query ..)` becomes the `SQLJSON_PLACEHOLDER` call above.
use std::collections::HashSet;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::json::Jsonb;
use pgarbor_types::numeric::Numeric;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::source::SourceMap;
use crate::table_layout::{
    SyntaxMarker, SyntaxMarkerEntry, VALUE_FORMAT_PLACEHOLDER,
};

/// Rewrite the SQL/JSON syntax of a statement; `None` when it has none.
pub(crate) fn rewrite(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Option<Vec<TokenWithSpan>>> {
    let relevant = |t: &TokenWithSpan| match &t.token {
        Token::Word(w) if w.quote_style.is_none() => {
            let v = w.value.as_bytes();
            v.len() >= 4 && v[..4].eq_ignore_ascii_case(b"json")
        }
        _ => false,
    };
    if !toks.iter().any(relevant) {
        return Ok(None);
    }
    let sig: Vec<TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).cloned().collect();
    let parens = match_parens(&sig);
    let table_factors = sig
        .iter()
        .any(|t| word(t).as_deref() == Some("JSON_TABLE"))
        .then(|| compute_table_factors(&sig));
    Rewriter { src, markers: syntax_markers }.expand(&sig, 0, &parens, table_factors.as_deref()).map(Some)
}

pub(super) fn word(t: &TokenWithSpan) -> Option<String> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

pub(super) fn str_value(s: &str) -> Jsonb {
    Jsonb::String(s.to_string())
}

pub(super) fn num_value(n: u64) -> Jsonb {
    Jsonb::Number(Numeric::from_i64(n as i64))
}

pub(super) fn object(pairs: Vec<(&str, Jsonb)>) -> Jsonb {
    Jsonb::object_from_pairs(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// A position in a token slice.
pub(super) struct Cursor<'a> {
    pub(super) toks: &'a [TokenWithSpan],
    pub(super) at: usize,
}

impl<'a> Cursor<'a> {
    pub(super) fn word(&self, k: usize) -> Option<String> {
        self.toks.get(self.at + k).and_then(word)
    }
    pub(super) fn is(&self, k: usize, w: &str) -> bool {
        self.word(k).as_deref() == Some(w)
    }
    pub(super) fn eat(&mut self, w: &str) -> bool {
        if self.is(0, w) {
            self.at += 1;
            return true;
        }
        false
    }
    pub(super) fn done(&self) -> bool {
        self.at >= self.toks.len()
    }
    pub(super) fn peek(&self) -> Option<&'a Token> {
        self.toks.get(self.at).map(|t| &t.token)
    }

    /// Tokens up to the first position (at parenthesis depth 0, after the first token) where `stop`
    /// holds, or to the end.
    pub(super) fn until(&mut self, stop: impl Fn(&Cursor<'a>) -> bool) -> &'a [TokenWithSpan] {
        let start = self.at;
        let mut depth = 0usize;
        while let Some(t) = self.toks.get(self.at) {
            if depth == 0 && self.at > start && stop(self) {
                break;
            }
            match t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.at += 1;
        }
        &self.toks[start..self.at]
    }
}

/// Index of the parenthesis closing the one at `open`.
pub(super) fn close_of(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// For each `Token::LParen` index in `toks`, the index of its matching `Token::RParen`.
fn match_parens(toks: &[TokenWithSpan]) -> Vec<Option<usize>> {
    let mut close = vec![None; toks.len()];
    let mut stack = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        match t.token {
            Token::LParen => stack.push(i),
            Token::RParen => {
                if let Some(open) = stack.pop() {
                    close[open] = Some(i);
                }
            }
            _ => {}
        }
    }
    close
}

/// Mark CTE names with column lists in a `WITH [RECURSIVE]` clause. Their parentheses resemble
/// function arguments, but an `AS materialized` output or table alias can follow a real call.
pub(super) fn mark_cte_names(toks: &[TokenWithSpan], base: usize, parens: &[Option<usize>], with: usize, names: &mut HashSet<usize>) {
    let mut c = Cursor { toks, at: with + 1 };
    c.eat("RECURSIVE");
    while matches!(c.peek(), Some(Token::Word(_))) {
        let name = c.at;
        c.at += 1;
        let columns = matches!(c.peek(), Some(Token::LParen));
        if columns {
            let Some(end) = parens[base + c.at].map(|g| g - base) else { break };
            c.at = end + 1;
        }
        if !c.eat("AS") {
            break;
        }
        if c.eat("NOT") && !c.is(0, "MATERIALIZED") {
            break;
        }
        c.eat("MATERIALIZED");
        if !matches!(c.peek(), Some(Token::LParen)) {
            break;
        }
        let Some(end) = parens[base + c.at].map(|g| g - base) else { break };
        if columns {
            names.insert(name);
        }
        c.at = end + 1;
        if !matches!(c.peek(), Some(Token::Comma)) {
            break;
        }
        c.at += 1;
    }
}

pub(super) fn split_commas(toks: &[TokenWithSpan]) -> Vec<&[TokenWithSpan]> {
    let mut out = Vec::new();
    let mut c = Cursor { toks, at: 0 };
    while !c.done() {
        let start = c.at;
        let mut depth = 0usize;
        while let Some(t) = c.peek() {
            match t {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Comma if depth == 0 => break,
                _ => {}
            }
            c.at += 1;
        }
        out.push(&toks[start..c.at]);
        c.at += 1;
    }
    out
}

pub(super) fn behavior_target(c: &Cursor, k: usize) -> bool {
    c.is(k, "ON") && matches!(c.word(k + 1).as_deref(), Some("EMPTY" | "ERROR"))
}

/// Does a clause of a SQL/JSON function start here?
pub(super) fn starts_clause(c: &Cursor) -> bool {
    match c.word(0).as_deref() {
        Some("PASSING" | "RETURNING" | "KEEP" | "OMIT" | "DEFAULT") => true,
        Some("WITH" | "WITHOUT") => matches!(c.word(1).as_deref(), Some("WRAPPER" | "CONDITIONAL" | "UNCONDITIONAL" | "ARRAY")),
        Some("ERROR" | "NULL" | "TRUE" | "FALSE" | "UNKNOWN") => behavior_target(c, 1),
        Some("EMPTY") => behavior_target(c, 1) || matches!(c.word(1).as_deref(), Some("ARRAY" | "OBJECT")),
        Some("FORMAT") => c.is(1, "JSON"),
        _ => false,
    }
}

/// `FORMAT JSON [ENCODING name]`
pub(super) fn eat_format(c: &mut Cursor) -> bool {
    if !(c.is(0, "FORMAT") && c.is(1, "JSON")) {
        return false;
    }
    c.at += 2;
    if c.eat("ENCODING") {
        c.at += 1;
    }
    true
}

/// The expressions and types of a rewritten call, referred to by index.
#[derive(Default)]
pub(super) struct Args {
    pub(super) list: Vec<Vec<TokenWithSpan>>,
}

pub(super) struct Rewriter<'s> {
    pub(super) src: &'s SourceMap,
    pub(super) markers: &'s mut Vec<SyntaxMarkerEntry>,
}

pub(super) fn synth(token: Token, like: &TokenWithSpan) -> TokenWithSpan {
    TokenWithSpan::new(token, like.span)
}

pub(super) fn quoted(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    synth(Token::Word(Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), like)
}

/// Quote character of the alias of a sub-query in FROM that must have exactly one column. The tokenizer never
/// makes it from SQL text, so no statement can ask for the check.
pub(crate) const ONE_COLUMN_ALIAS: char = '[';

pub(super) fn one_column_alias(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    let quote_style = Some(ONE_COLUMN_ALIAS);
    synth(Token::Word(Word { value: name.to_string(), quote_style, keyword: Keyword::NoKeyword }), like)
}

/// Precompute, for every token index `at`, whether a table of `FROM` may begin there
/// (including as the first element of a parenthesized join, or after `DELETE`/`MERGE ... USING`).
/// Runs in O(n) time instead of scanning backward at every token.
fn compute_table_factors(toks: &[TokenWithSpan]) -> Vec<bool> {
    let mut out = vec![false; toks.len()];
    let mut from_stack: Vec<Option<bool>> = vec![None];
    let mut dm_stack: Vec<bool> = vec![false];
    let mut immediate_comma = false;
    let mut prev_non_lparen_factor = false;

    for at in 0..toks.len() {
        out[at] = if immediate_comma { true } else { prev_non_lparen_factor };
        match &toks[at].token {
            Token::LParen => {
                // Keep `prev_non_lparen_factor` across contiguous runs of `(`.
                immediate_comma = false;
                let cur_from = *from_stack.last().unwrap_or(&None);
                from_stack.push(cur_from);
                let cur_dm = *dm_stack.last().unwrap_or(&false);
                dm_stack.push(cur_dm);
            }
            t => {
                let w = word(&toks[at]);
                if *t == Token::Comma {
                    immediate_comma = true;
                    prev_non_lparen_factor = from_stack.last().copied().flatten().unwrap_or(false);
                } else {
                    immediate_comma = false;
                    prev_non_lparen_factor = match w.as_deref() {
                        Some("FROM" | "JOIN" | "LATERAL") => true,
                        Some("USING") => *dm_stack.last().unwrap_or(&false),
                        _ => false,
                    };
                }
                if *t == Token::RParen {
                    if from_stack.len() > 1 {
                        from_stack.pop();
                    }
                    if dm_stack.len() > 1 {
                        dm_stack.pop();
                    }
                } else if *t == Token::SemiColon {
                    dm_stack.fill(false);
                } else {
                    match w.as_deref() {
                        Some("FROM" | "JOIN" | "LATERAL") => {
                            if let Some(top) = from_stack.last_mut() {
                                *top = Some(true);
                            }
                        }
                        Some("SELECT") => {
                            if let Some(top) = from_stack.last_mut() {
                                *top = Some(false);
                            }
                        }
                        Some("DELETE" | "MERGE") => {
                            // The verb starts its statement, or ends the WITH clause before it.
                            let ok = at == 0 || matches!(toks[at - 1].token, Token::RParen);
                            if let Some(top) = dm_stack.last_mut() {
                                *top = ok;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

/// Whether token `at` is the word `name` and not a field of that name after a period.
pub(super) fn is_clause_word(toks: &[TokenWithSpan], at: usize, name: &str) -> bool {
    let field = at > 0 && toks[at - 1].token == Token::Period;
    !field && toks.get(at).and_then(word).as_deref() == Some(name)
}

pub(super) fn keyword(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    synth(Token::make_keyword(name), like)
}

#[path = "parser_sqljson_rewrite.rs"]
mod parser_sqljson_rewrite;

/// Parse the object key as an expression. The first unconsumed token is the separator, if any;
/// identifiers named VALUE inside the key are consumed by the expression parser.
fn object_key_separator(toks: &[TokenWithSpan], start: usize) -> Option<usize> {
    let mut c = Cursor { toks, at: start };
    let pair = c.until(|c| matches!(c.peek(), Some(Token::Comma)));
    let dialect = PostgreSqlDialect {};
    let mut parser = crate::nesting::parser(&dialect, pair.to_vec()).ok()?;
    parser.parse_expr().ok()?;
    let sep = parser.next_token();
    (matches!(sep.token, Token::Colon) || word(&sep).as_deref() == Some("VALUE"))
        .then(|| start + parser.get_current_index())
}

/// `VALUE_FORMAT_PLACEHOLDER(value, note)` backed by [`SyntaxMarker::ValueFormat`].
pub(super) fn value_format(
    value: Vec<TokenWithSpan>,
    note: String,
    at: &TokenWithSpan,
    markers: &mut Vec<SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    markers.push(SyntaxMarkerEntry { span: at.span, marker: SyntaxMarker::ValueFormat });
    let mut out = vec![quoted(VALUE_FORMAT_PLACEHOLDER, at), synth(Token::LParen, at)];
    out.extend(value);
    out.push(synth(Token::Comma, at));
    out.push(synth(Token::SingleQuotedString(note), at));
    out.push(synth(Token::RParen, at));
    out
}

pub(super) type FormatNoteTok = (String, TokenWithSpan);

impl Rewriter<'_> {
    /// Eat `FORMAT JSON [ENCODING name]`: its note and its first token.
    pub(super) fn format_note(&self, c: &mut Cursor) -> Result<Option<(String, TokenWithSpan)>> {
        let Some(start) = c.toks.get(c.at).cloned() else { return Ok(None) };
        if !(c.is(0, "FORMAT") && c.is(1, "JSON")) {
            return Ok(None);
        }
        c.at += 2;
        let mut encoding = 0;
        if c.eat("ENCODING") {
            let Some(t) = c.toks.get(c.at) else { return Err(self.near(c, &start)) };
            let name = match &t.token {
                Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_lowercase(),
                Token::Word(w) => w.value.clone(),
                other => other.to_string(),
            };
            encoding = match name.to_ascii_lowercase().as_str() {
                "utf8" => 8,
                "utf16" => 16,
                "utf32" => 32,
                _ => {
                    let e = PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unrecognized JSON encoding: {name}"));
                    return Err(self.error_at(e, t));
                }
            };
            c.at += 1;
        }
        Ok(Some((format!("{} {encoding}", self.position(&start)), start)))
    }

    /// The arguments of a constructor with each `value FORMAT JSON` wrapped, and the note (and
    /// `FORMAT` keyword token) of a `RETURNING type FORMAT JSON`. `object` says that `:` and `VALUE`
    /// separate a key from its value.
    pub(super) fn format_values(
        &mut self,
        toks: &[TokenWithSpan],
        object: bool,
    ) -> Result<(Vec<TokenWithSpan>, Option<FormatNoteTok>)> {
        let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
        let mut c = Cursor { toks, at: 0 };
        let mut depth = 0usize;
        // Where the current argument starts in `out`.
        let mut start = 0;
        let mut separator = if object { object_key_separator(toks, 0) } else { None };
        let mut returning = false;
        let mut output = None;
        while let Some(t) = toks.get(c.at) {
            if depth == 0 {
                if let Some((note, at)) = self.format_note(&mut c)? {
                    if returning {
                        output = Some((note, at));
                    } else {
                        let value = out.split_off(start);
                        out.extend(value_format(value, note, &at, self.markers));
                    }
                    continue;
                }
                returning |= is_clause_word(toks, c.at, "RETURNING");
            }
            out.push(t.clone());
            c.at += 1;
            match t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Comma if depth == 0 => {
                    start = out.len();
                    separator = if object { object_key_separator(toks, c.at) } else { None };
                }
                _ if depth == 0 && separator == Some(c.at - 1) => start = out.len(),
                _ => {}
            }
        }
        Ok((out, output))
    }
}

/// `IS [NOT] JSON [VALUE|SCALAR|ARRAY|OBJECT] [(WITH|WITHOUT) UNIQUE [KEYS]]` at the start of `toks`:
/// the typed marker payload and the number of tokens consumed.
pub(super) fn is_json(toks: &[TokenWithSpan]) -> Option<(SyntaxMarker, usize)> {
    let mut c = Cursor { toks, at: 1 };
    let negated = c.eat("NOT");
    if !c.eat("JSON") {
        return None;
    }
    let kind: &'static str = match c.word(0).as_deref() {
        Some("VALUE") => { c.at += 1; "VALUE" }
        Some("SCALAR") => { c.at += 1; "SCALAR" }
        Some("ARRAY") => { c.at += 1; "ARRAY" }
        Some("OBJECT") => { c.at += 1; "OBJECT" }
        _ => "VALUE",
    };
    let mut unique = false;
    if matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) && c.is(1, "UNIQUE") {
        unique = c.is(0, "WITH");
        c.at += 2;
        c.eat("KEYS");
    }
    Some((SyntaxMarker::IsJson { negated, kind, unique }, c.at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::tokenizer::Tokenizer;

    #[test]
    fn nested_json_array_queries_keep_one_copy_per_level() -> Result<()> {
        let levels = 8;
        let query = format!("SELECT {}1{}", "JSON_ARRAY(SELECT ".repeat(levels), ")".repeat(levels));
        let src = SourceMap::new(&query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &query)
            .tokenize_with_location().expect("tokenize");
        let mut markers = Vec::new();
        let rewritten = rewrite(&tokens, &src, &mut markers)?.expect("rewritten");
        let calls = rewritten.iter().filter(|t| matches!(&t.token,
            Token::Word(w) if w.quote_style == Some('"') && w.value == crate::table_layout::SQLJSON_PLACEHOLDER)
            && markers.iter().any(|m| m.span == t.span && m.marker == SyntaxMarker::SqlJson)).count();
        assert_eq!(calls, levels);
        Ok(())
    }

    #[test]
    fn exists_column_takes_no_on_empty_clause() {
        // PG grammar: an EXISTS column's behavior is only `... ON ERROR`; the `empty` after `ON` is the error.
        let query = "SELECT * FROM JSON_TABLE(jsonb '1', '$' COLUMNS (a int exists empty object on empty))";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"empty\"");
        assert_eq!(err.position, Some(79));
    }

    #[test]
    fn json_table_outside_a_table_reference_stops_at_its_parenthesis() {
        // PG: `SELECT JSON_TABLE('[]', '$')` is a syntax error at the `(` that follows the name.
        let query = "SELECT JSON_TABLE('[]', '$')";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");
        assert_eq!(err.position, Some(18));
    }

    #[test]
    fn json_table_after_delete_using_or_merge_using_is_a_table_reference() {
        // PG: the USING of DELETE and of MERGE takes table references; `ALTER COLUMN .. USING` takes an expression.
        for query in [
            "DELETE FROM dst USING JSON_TABLE('[1]', '$[*]' COLUMNS (n int PATH '$')) AS jt WHERE dst.id = jt.n",
            "MERGE INTO dst USING JSON_TABLE('[1]', '$[*]' COLUMNS (n int PATH '$')) AS jt ON dst.n = jt.n WHEN MATCHED THEN DELETE",
        ] {
            let src = SourceMap::new(query);
            let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
            assert!(rewrite(&tokens, &src, &mut Vec::new()).is_ok(), "{query}");
        }
        let query = "ALTER TABLE dst ALTER COLUMN n TYPE int USING JSON_TABLE('[1]', '$')";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");
        assert_eq!(err.position, Some(57));
    }

    #[test]
    fn json_without_an_argument_is_a_syntax_error_at_the_closing_parenthesis() {
        let query = "SELECT JSON()";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \")\"");
        assert_eq!(err.position, Some(13));
    }

    #[test]
    fn wide_statement_table_factor_context_matches_sql_rules() {
        let items = (0..500).map(|i| format!("({i})")).collect::<Vec<_>>().join(", ");
        // Parenthesized elements after `,` in a SELECT list are not table references.
        let select_query = format!("SELECT {items}, (JSON_TABLE('[1]', '$[*]'))");
        let src = SourceMap::new(&select_query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &select_query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");

        // Parenthesized elements after `,` in a FROM list are table references.
        let from_query = format!(
            "SELECT * FROM t, {items}, (JSON_TABLE('[1]', '$[*]' COLUMNS (n int PATH '$'))) AS jt"
        );
        let src = SourceMap::new(&from_query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &from_query).tokenize_with_location().expect("tokenize");
        assert!(rewrite(&tokens, &src, &mut Vec::new()).is_ok());
        let sig: Vec<_> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).cloned().collect();
        let tf = compute_table_factors(&sig);
        let jt_idx = sig.iter().position(|t| word(t).as_deref() == Some("JSON_TABLE")).unwrap();
        assert!(tf[jt_idx]);

        // Statement boundary clears DELETE/MERGE USING context.
        let multi = "DELETE FROM a USING b; ALTER TABLE c ALTER COLUMN d TYPE int USING JSON_TABLE('[1]', '$')";
        let src = SourceMap::new(multi);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, multi).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");

        // Nested SELECT inside FROM resets `, (` back to SELECT list.
        let nested = "SELECT * FROM (SELECT 1, (JSON_TABLE('[1]', '$')))";
        let src = SourceMap::new(nested);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, nested).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src, &mut Vec::new()).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");
    }
}
