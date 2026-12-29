//! The SQL/JSON syntax sqlparser 0.63 cannot parse (PG `gram.y` `json_func_expr`, `json_table`,
//! `json_predicate`, `json_array_constructor`), rewritten on the token stream.
//!
//! * `JSON_VALUE` / `JSON_QUERY` / `JSON_EXISTS` / `JSON_TABLE` calls become a call of the function
//!   `"\0sqljson"` (PostgreSQL identifiers cannot hold NUL). Its first argument is a jsonb
//!   description of the clauses; the expressions and type names follow as ordinary arguments
//!   (`CAST(NULL AS type)` for a type), which the description refers to by number.
//!   `binder::expr_sqljson` reads it back.
//! * `x IS [NOT] JSON [kind] [WITH UNIQUE KEYS]` becomes `x IS NULL IN ("\0isjson..")`.
//! * `FORMAT JSON` on a constructor argument becomes a `::json` cast; `JSON(x ..)` with clauses
//!   becomes `"\0jsonctor"(x)`; `JSON_ARRAY(query ..)` becomes the `"\0sqljson"` call above.
use std::collections::HashSet;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::json::Jsonb;
use pgarbor_types::numeric::Numeric;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::source::SourceMap;

/// Function name standing for a rewritten SQL/JSON call.
pub const SQLJSON_MARKER: &str = "\0sqljson";
/// Prefix of the identifier standing for an `IS JSON` predicate: `"\0isjson <not> <kind> <unique>"`.
pub const IS_JSON_MARKER: &str = "\0isjson";
/// Function name standing for `JSON(x ...)` with `WITH UNIQUE KEYS`.
pub const JSON_CTOR_UNIQUE_MARKER: &str = "\0jsonunique";

/// Name of the call wrapping a constructor argument that has `FORMAT JSON`; its second argument is
/// `"<position> <encoding>"`, the encoding `0` when none was written.
pub const VALUE_FORMAT_MARKER: &str = "\0jsonformat";
/// Separates a constructor's name from the note of its `RETURNING type FORMAT JSON` clause.
pub const OUTPUT_FORMAT_MARKER: &str = "\0format ";

/// Rewrite the SQL/JSON syntax of a statement; `None` when it has none.
pub(crate) fn rewrite(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Option<Vec<TokenWithSpan>>> {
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
    Rewriter { src }.expand(&sig, 0, &parens, table_factors.as_deref()).map(Some)
}

fn word(t: &TokenWithSpan) -> Option<String> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

fn str_value(s: &str) -> Jsonb {
    Jsonb::String(s.to_string())
}

fn num_value(n: u64) -> Jsonb {
    Jsonb::Number(Numeric::from_i64(n as i64))
}

fn object(pairs: Vec<(&str, Jsonb)>) -> Jsonb {
    Jsonb::object_from_pairs(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// A position in a token slice.
struct Cursor<'a> {
    toks: &'a [TokenWithSpan],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn word(&self, k: usize) -> Option<String> {
        self.toks.get(self.at + k).and_then(word)
    }
    fn is(&self, k: usize, w: &str) -> bool {
        self.word(k).as_deref() == Some(w)
    }
    fn eat(&mut self, w: &str) -> bool {
        if self.is(0, w) {
            self.at += 1;
            return true;
        }
        false
    }
    fn done(&self) -> bool {
        self.at >= self.toks.len()
    }
    fn peek(&self) -> Option<&'a Token> {
        self.toks.get(self.at).map(|t| &t.token)
    }

    /// Tokens up to the first position (at parenthesis depth 0, after the first token) where `stop`
    /// holds, or to the end.
    fn until(&mut self, stop: impl Fn(&Cursor<'a>) -> bool) -> &'a [TokenWithSpan] {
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
fn close_of(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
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
fn mark_cte_names(toks: &[TokenWithSpan], base: usize, parens: &[Option<usize>], with: usize, names: &mut HashSet<usize>) {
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

fn split_commas(toks: &[TokenWithSpan]) -> Vec<&[TokenWithSpan]> {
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

fn behavior_target(c: &Cursor, k: usize) -> bool {
    c.is(k, "ON") && matches!(c.word(k + 1).as_deref(), Some("EMPTY" | "ERROR"))
}

/// Does a clause of a SQL/JSON function start here?
fn starts_clause(c: &Cursor) -> bool {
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
fn eat_format(c: &mut Cursor) -> bool {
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
struct Args {
    list: Vec<Vec<TokenWithSpan>>,
}

struct Rewriter<'s> {
    src: &'s SourceMap,
}

fn synth(token: Token, like: &TokenWithSpan) -> TokenWithSpan {
    TokenWithSpan::new(token, like.span)
}

fn quoted(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    synth(Token::Word(Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), like)
}

/// Quote character of the alias of a sub-query in FROM that must have exactly one column. The tokenizer never
/// makes it from SQL text, so no statement can ask for the check.
pub(crate) const ONE_COLUMN_ALIAS: char = '[';

fn one_column_alias(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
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
fn is_clause_word(toks: &[TokenWithSpan], at: usize, name: &str) -> bool {
    let field = at > 0 && toks[at - 1].token == Token::Period;
    !field && toks.get(at).and_then(word).as_deref() == Some(name)
}

fn keyword(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    synth(Token::make_keyword(name), like)
}

impl Rewriter<'_> {
    fn position(&self, t: &TokenWithSpan) -> u32 {
        self.src.char_pos(t.span.start).unwrap_or(0)
    }

    /// Position of the token the cursor is at: where a name that follows `AS` starts.
    fn name_position(&self, c: &Cursor) -> u32 {
        c.toks.get(c.at).map_or(0, |t| self.position(t))
    }

    fn error_at(&self, e: PgError, t: &TokenWithSpan) -> PgError {
        match self.src.char_pos(t.span.start) {
            Some(p) => e.with_position(p),
            None => e,
        }
    }

    fn near(&self, c: &Cursor, name: &TokenWithSpan) -> PgError {
        match c.toks.get(c.at) {
            Some(t) => {
                let e = PgError::syntax(format!("syntax error at or near \"{}\"", t.token), None);
                self.error_at(e, t)
            }
            None => self.error_at(PgError::syntax("syntax error at or near \")\"", None), name),
        }
    }

    fn expand(
        &mut self,
        toks: &[TokenWithSpan],
        base: usize,
        parens: &[Option<usize>],
        table_factors: Option<&[bool]>,
    ) -> Result<Vec<TokenWithSpan>> {
        pgarbor_common::stack::check()?;
        // Not sized for all of `toks`: every level of a nest would reserve room for the levels below.
        let mut out: Vec<TokenWithSpan> = Vec::new();
        let mut cte_names = HashSet::new();
        let mut i = 0;
        while i < toks.len() {
            let t = &toks[i];
            let w = word(t);
            if w.as_deref() == Some("WITH") {
                mark_cte_names(toks, base, parens, i, &mut cte_names);
            }
            if w.as_deref() == Some("IS") {
                if let Some((marker, used)) = is_json(&toks[i..]) {
                    // Both halves are postfix, so what follows applies to the whole predicate.
                    let last = &toks[i + used - 1];
                    out.push(t.clone());
                    out.push(keyword("NULL", t));
                    out.push(keyword("IN", t));
                    out.push(synth(Token::LParen, last));
                    out.push(quoted(&marker, last));
                    out.push(synth(Token::RParen, last));
                    i += used;
                    continue;
                }
            }
            // `WITH UNIQUE KEYS` has already renamed its constructor.
            let marked = match &t.token {
                Token::Word(w) => w.value.strip_suffix(crate::parser::JSON_UNIQUE_KEYS_MARKER).map(str::to_ascii_uppercase),
                _ => None,
            };
            let candidate = marked.as_deref().or(w.as_deref());
            let is_target = matches!(
                candidate,
                Some(
                    "JSON_VALUE"
                        | "JSON_QUERY"
                        | "JSON_EXISTS"
                        | "JSON_TABLE"
                        | "JSON_ARRAY"
                        | "JSON"
                        | "JSON_OBJECT"
                        | "JSON_ARRAYAGG"
                        | "JSON_OBJECTAGG"
                        | "JSON_SERIALIZE"
                )
            );
            let qualified = i > 0 && matches!(toks[i - 1].token, Token::Period | Token::DoubleColon);
            // `AS name(...)` is an alias, not a call.
            let alias = i > 0 && word(&toks[i - 1]).as_deref() == Some("AS");
            let call = is_target
                && !qualified
                && !alias
                && !cte_names.contains(&i)
                && matches!(toks.get(i + 1).map(|t| &t.token), Some(Token::LParen));
            let end = if call { parens[base + i + 1].map(|g| g - base) } else { None };
            if let (Some(name), Some(end)) = (candidate, end) {
                let inner = &toks[i + 2..end];
                let inner_base = base + i + 2;
                let replaced = match name {
                    "JSON_VALUE" | "JSON_QUERY" | "JSON_EXISTS" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        Some(self.query_function(name, t, &inner)?)
                    }
                    // Only a table reference can be JSON_TABLE; anywhere else the grammar stops at its `(`.
                    "JSON_TABLE" if !(i > 0 && table_factors.is_some_and(|tf| tf[base + i])) => {
                        let at = toks.get(i + 1).unwrap_or(t);
                        return Err(self.error_at(PgError::syntax("syntax error at or near \"(\"", None), at));
                    }
                    "JSON_TABLE" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        Some(self.table(t, &inner)?)
                    }
                    "JSON_ARRAY" if matches!(inner.first().and_then(word).as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE")) => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        Some(self.array_query(t, &inner)?)
                    }
                    "JSON" if inner.is_empty() => {
                        // PG `json_expr`: the grammar wants a value before the `)`.
                        let close = toks.get(end).unwrap_or(t);
                        return Err(self.error_at(PgError::syntax("syntax error at or near \")\"", None), close));
                    }
                    "JSON" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        self.constructor(t, &inner)?
                    }
                    "JSON_ARRAY" | "JSON_OBJECT" | "JSON_ARRAYAGG" | "JSON_OBJECTAGG" | "JSON_SERIALIZE" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        let object = matches!(name, "JSON_OBJECT" | "JSON_OBJECTAGG");
                        let (args, output) = self.format_values(&inner, object)?;
                        let named = match output {
                            Some(note) => {
                                let base = match &t.token {
                                    Token::Word(w) if marked.is_some() => w.value.clone(),
                                    _ => name.to_ascii_lowercase(),
                                };
                                quoted(&format!("{base}{OUTPUT_FORMAT_MARKER}{note}"), t)
                            }
                            None => t.clone(),
                        };
                        let mut call = vec![named, toks[i + 1].clone()];
                        call.extend(args);
                        call.push(toks[end].clone());
                        Some(call)
                    }
                    _ => None,
                };
                if let Some(replaced) = replaced {
                    out.extend(replaced);
                    i = end + 1;
                    continue;
                }
            }
            out.push(t.clone());
            i += 1;
        }
        Ok(out)
    }

    /// The `"\0sqljson"('<description>', args...)` call.
    fn call(&self, name: &TokenWithSpan, spec: Jsonb, args: Args) -> Result<Vec<TokenWithSpan>> {
        let text = pgarbor_types::json::io::format_jsonb(&spec)?;
        let mut out = vec![
            quoted(SQLJSON_MARKER, name),
            synth(Token::LParen, name),
            synth(Token::SingleQuotedString(text), name),
        ];
        for a in args.list {
            out.push(synth(Token::Comma, name));
            out.extend(a);
        }
        out.push(synth(Token::RParen, name));
        Ok(out)
    }

    fn expr_arg(&self, args: &mut Args, expr: &[TokenWithSpan], near: &TokenWithSpan) -> Result<Jsonb> {
        if expr.is_empty() {
            return Err(self.error_at(PgError::syntax("syntax error at or near \")\"", None), near));
        }
        args.list.push(expr.to_vec());
        Ok(num_value(args.list.len() as u64 - 1))
    }

    fn type_arg(&self, args: &mut Args, ty: &[TokenWithSpan], near: &TokenWithSpan) -> Result<Jsonb> {
        let first = ty.first().unwrap_or(near);
        let mut cast = vec![keyword("CAST", first), synth(Token::LParen, first), keyword("NULL", first), keyword("AS", first)];
        cast.extend_from_slice(ty);
        cast.push(synth(Token::RParen, ty.last().unwrap_or(near)));
        self.expr_arg(args, &cast, near)
    }

    /// `[PASSING expr AS name, ...]`
    fn passing(&self, c: &mut Cursor, args: &mut Args, name: &TokenWithSpan) -> Result<Jsonb> {
        let mut list = Vec::new();
        if c.eat("PASSING") {
            loop {
                let expr = c.until(|c| c.is(0, "AS") || matches!(c.peek(), Some(Token::Comma)));
                if !c.eat("AS") {
                    return Err(self.near(c, name));
                }
                let var = match c.peek() {
                    Some(Token::Word(w)) if w.quote_style.is_some() => w.value.clone(),
                    Some(Token::Word(w)) => w.value.to_ascii_lowercase(),
                    _ => return Err(self.near(c, name)),
                };
                c.at += 1;
                let arg = self.expr_arg(args, expr, name)?;
                list.push(object(vec![("name", str_value(&var)), ("arg", arg)]));
                if !matches!(c.peek(), Some(Token::Comma)) {
                    break;
                }
                c.at += 1;
            }
        }
        Ok(Jsonb::Array(list))
    }

    /// `[WITHOUT|WITH [CONDITIONAL|UNCONDITIONAL] [ARRAY] WRAPPER] [KEEP|OMIT QUOTES [ON SCALAR STRING]]`
    fn wrapper_quotes(&self, c: &mut Cursor, name: &TokenWithSpan, pairs: &mut Vec<(&str, Jsonb)>) -> Result<bool> {
        let mut wrapper = None;
        if matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) {
            let with = c.is(0, "WITH");
            c.at += 1;
            let mut kind = if with { "uncond" } else { "none" };
            if with && c.eat("CONDITIONAL") {
                kind = "cond";
            } else if with {
                c.eat("UNCONDITIONAL");
            }
            c.eat("ARRAY");
            if !c.eat("WRAPPER") {
                return Err(self.near(c, name));
            }
            wrapper = Some(kind);
        }
        let mut quotes = None;
        if matches!(c.word(0).as_deref(), Some("KEEP" | "OMIT")) {
            let keep = c.is(0, "KEEP");
            c.at += 1;
            if !c.eat("QUOTES") {
                return Err(self.near(c, name));
            }
            if c.eat("ON") && !(c.eat("SCALAR") && c.eat("STRING")) {
                return Err(self.near(c, name));
            }
            quotes = Some(if keep { "keep" } else { "omit" });
        }
        let conflict = quotes == Some("omit") && matches!(wrapper, Some("cond" | "uncond"));
        if let Some(w) = wrapper {
            pairs.push(("wrapper", str_value(w)));
        }
        if let Some(q) = quotes {
            pairs.push(("quotes", str_value(q)));
        }
        Ok(conflict)
    }

    /// `[behavior ON EMPTY] [behavior ON ERROR]`, pushed as `empty` / `error`.
    /// An `EXISTS` column has only an `ON ERROR` clause (PG `json_exists_error_clause_opt`): any behavior
    /// may be written there, and the binder refuses the ones that EXISTS columns do not allow.
    fn behaviors(&self, c: &mut Cursor, args: &mut Args, name: &TokenWithSpan, pairs: &mut Vec<(&str, Jsonb)>, exists: bool) -> Result<()> {
        let mut seen: Option<&str> = None;
        while matches!(c.word(0).as_deref(), Some("ERROR" | "NULL" | "TRUE" | "FALSE" | "UNKNOWN" | "EMPTY" | "DEFAULT")) {
            let start = &c.toks[c.at];
            let first = c.word(0).unwrap_or_default();
            c.at += 1;
            let mut expr = None;
            let behavior = match first.as_str() {
                "EMPTY" if c.eat("OBJECT") => "empty_object",
                "EMPTY" if c.eat("ARRAY") => "empty_array",
                "EMPTY" => "empty",
                "DEFAULT" => {
                    let e = c.until(|c| behavior_target(c, 0));
                    expr = Some(self.expr_arg(args, e, name)?);
                    "default"
                }
                "ERROR" => "error",
                "NULL" => "null",
                "TRUE" => "true",
                "FALSE" => "false",
                _ => "unknown",
            };
            if !c.eat("ON") {
                return Err(self.near(c, name));
            }
            let target = if exists {
                if c.eat("ERROR") {
                    "error"
                } else {
                    return Err(self.near(c, name));
                }
            } else if seen.is_none() && c.eat("EMPTY") {
                "empty"
            } else if seen != Some("error") && c.eat("ERROR") {
                "error"
            } else {
                return Err(self.near(c, name));
            };
            seen = Some(target);
            let mut b = vec![("b", str_value(behavior)), ("at", num_value(u64::from(self.position(start))))];
            if let Some(e) = expr {
                b.push(("arg", e));
            }
            pairs.push((target, object(b)));
        }
        Ok(())
    }

    /// `JSON_VALUE | JSON_QUERY | JSON_EXISTS (context, path [clauses])`
    fn query_function(&self, func: &str, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let mut args = Args::default();
        let context = c.until(|c| matches!(c.peek(), Some(Token::Comma)) || (c.is(0, "FORMAT") && c.is(1, "JSON")));
        eat_format(&mut c);
        if !matches!(c.peek(), Some(Token::Comma)) {
            return Err(self.near(&c, name));
        }
        c.at += 1;
        let path = c.until(starts_clause);
        let mut pairs = vec![("fn", str_value(func)), ("at", num_value(u64::from(self.position(name))))];
        pairs.push(("context", self.expr_arg(&mut args, context, name)?));
        pairs.push(("path", self.expr_arg(&mut args, path, name)?));
        pairs.push(("passing", self.passing(&mut c, &mut args, name)?));
        if func != "JSON_EXISTS" && c.eat("RETURNING") {
            let ty = c.until(starts_clause);
            pairs.push(("returning", self.type_arg(&mut args, ty, name)?));
            if let Some((_, format)) = self.format_note(&mut c)? {
                pairs.push(("format", Jsonb::Bool(true)));
                pairs.push(("format_at", num_value(u64::from(self.position(&format)))));
            }
        }
        if func == "JSON_QUERY" && self.wrapper_quotes(&mut c, name, &mut pairs)? {
            let e = PgError::syntax("SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used", None);
            return Err(self.error_at(e, name));
        }
        self.behaviors(&mut c, &mut args, name, &mut pairs, false)?;
        if !c.done() {
            return Err(self.near(&c, name));
        }
        let call = self.call(name, object(pairs), args)?;
        Ok(call)
    }

    fn table(&self, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let mut args = Args::default();
        let context = c.until(|c| matches!(c.peek(), Some(Token::Comma)) || (c.is(0, "FORMAT") && c.is(1, "JSON")));
        eat_format(&mut c);
        if !matches!(c.peek(), Some(Token::Comma)) {
            return Err(self.near(&c, name));
        }
        c.at += 1;
        let path = c.until(|c| matches!(c.word(0).as_deref(), Some("AS" | "PASSING" | "COLUMNS")));
        let mut pairs = vec![("fn", str_value("JSON_TABLE")), ("at", num_value(u64::from(self.position(name))))];
        pairs.push(("context", self.expr_arg(&mut args, context, name)?));
        pairs.push(("path", self.path_constant(path, name)?));
        if c.eat("AS") {
            pairs.push(("pathname_at", num_value(u64::from(self.name_position(&c)))));
            pairs.push(("pathname", str_value(&self.identifier(&mut c, name)?)));
        }
        pairs.push(("passing", self.passing(&mut c, &mut args, name)?));
        if !c.is(0, "COLUMNS") {
            return Err(self.near(&c, name));
        }
        c.at += 1;
        pairs.push(("columns", self.columns(&mut c, &mut args, name)?));
        let error_at = c.at;
        let mut tail = Vec::new();
        if !c.done() {
            self.behaviors(&mut c, &mut args, name, &mut tail, false).map_err(|e| self.top_level_error(e, inner, error_at))?;
        }
        if let Some((_, b)) = tail.iter().find(|(k, _)| *k == "error") {
            let ok = matches!(b.get_key("b"), Some(Jsonb::String(s)) if matches!(s.as_str(), "empty" | "empty_array" | "error"));
            if !ok {
                return Err(self.top_level_error(PgError::syntax("", None), inner, error_at));
            }
        }
        if !c.done() || tail.iter().any(|(k, _)| *k == "empty") {
            return Err(self.near(&c, name));
        }
        pairs.extend(tail);
        self.call(name, object(pairs), args)
    }

    fn top_level_error(&self, e: PgError, inner: &[TokenWithSpan], at: usize) -> PgError {
        let has_on_error = inner[at.min(inner.len())..].windows(2).any(|w| word(&w[0]).as_deref() == Some("ON") && word(&w[1]).as_deref() == Some("ERROR"));
        match inner.get(at) {
            Some(t) if has_on_error => self.error_at(
                PgError::syntax("invalid ON ERROR behavior", None)
                    .with_detail("Only EMPTY [ ARRAY ] or ERROR is allowed in the top-level ON ERROR clause."),
                t,
            ),
            _ => e,
        }
    }

    fn path_constant(&self, path: &[TokenWithSpan], name: &TokenWithSpan) -> Result<Jsonb> {
        match path {
            [TokenWithSpan { token: Token::SingleQuotedString(s), span }] => {
                let at = self.src.char_pos(span.start).unwrap_or(0);
                Ok(object(vec![("text", str_value(s)), ("at", num_value(u64::from(at)))]))
            }
            _ => Err(self.error_at(
                PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "only string constants are supported in JSON_TABLE path specification"),
                path.first().unwrap_or(name),
            )),
        }
    }

    fn identifier(&self, c: &mut Cursor, name: &TokenWithSpan) -> Result<String> {
        let id = match c.peek() {
            Some(Token::Word(w)) if w.quote_style.is_some() => w.value.clone(),
            Some(Token::Word(w)) => w.value.to_ascii_lowercase(),
            _ => return Err(self.near(c, name)),
        };
        c.at += 1;
        Ok(id)
    }

    /// `( column, ... )` of `COLUMNS`.
    fn columns(&self, c: &mut Cursor, args: &mut Args, name: &TokenWithSpan) -> Result<Jsonb> {
        let Some(end) = matches!(c.peek(), Some(Token::LParen)).then(|| close_of(c.toks, c.at)).flatten() else {
            return Err(self.near(c, name));
        };
        let body = &c.toks[c.at + 1..end];
        // An empty column list is a syntax error at its closing parenthesis, as the grammar reports it.
        if body.is_empty() {
            let close = c.toks.get(end).unwrap_or(name);
            return Err(self.error_at(PgError::syntax("syntax error at or near \")\"", None), close));
        }
        c.at = end + 1;
        let mut list = Vec::new();
        let mut ordinality = false;
        for item in split_commas(body) {
            let mut c = Cursor { toks: item, at: 0 };
            let first = item.first().unwrap_or(name);
            let column = if c.is(0, "NESTED") && !matches!(item.get(1).map(|t| &t.token), None) && (c.is(1, "PATH") || matches!(item.get(1).map(|t| &t.token), Some(Token::SingleQuotedString(_)))) {
                c.at += 1;
                c.eat("PATH");
                let path = c.until(|c| matches!(c.word(0).as_deref(), Some("AS" | "COLUMNS")));
                let mut pairs = vec![("k", str_value("nested")), ("path", self.path_constant(path, name)?)];
                if c.eat("AS") {
                    pairs.push(("pathname_at", num_value(u64::from(self.name_position(&c)))));
                    pairs.push(("pathname", str_value(&self.identifier(&mut c, name)?)));
                }
                if !c.eat("COLUMNS") {
                    return Err(self.near(&c, name));
                }
                pairs.push(("columns", self.columns(&mut c, args, name)?));
                object(pairs)
            } else {
                let column = self.identifier(&mut c, name)?;
                let mut pairs = vec![("name", str_value(&column)), ("at", num_value(u64::from(self.position(first))))];
                if c.is(0, "FOR") && c.is(1, "ORDINALITY") {
                    c.at += 2;
                    if ordinality {
                        return Err(self.error_at(PgError::syntax("only one FOR ORDINALITY column is allowed", None), first));
                    }
                    ordinality = true;
                    pairs.push(("k", str_value("ordinality")));
                } else {
                    let ty = c.until(|c| starts_clause(c) || matches!(c.word(0).as_deref(), Some("PATH" | "EXISTS")));
                    pairs.push(("type", self.type_arg(args, ty, name)?));
                    let exists = c.eat("EXISTS");
                    let format = !exists && eat_format(&mut c);
                    if c.eat("PATH") {
                        let path = c.until(starts_clause);
                        pairs.push(("path", self.path_constant(path, name)?));
                    }
                    let conflict = !exists && self.wrapper_quotes(&mut c, name, &mut pairs)?;
                    if conflict {
                        let e = PgError::syntax("SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used", None);
                        return Err(self.error_at(e, first));
                    }
                    self.behaviors(&mut c, args, name, &mut pairs, exists)?;
                    pairs.push(("k", str_value(if exists { "exists" } else { "column" })));
                    pairs.push(("format", Jsonb::Bool(format)));
                }
                object(pairs)
            };
            if !c.done() {
                return Err(self.near(&c, name));
            }
            list.push(column);
        }
        if list.is_empty() {
            return Err(self.near(c, name));
        }
        if matches!(body.last().map(|t| &t.token), Some(Token::Comma)) {
            return Err(self.near(&Cursor { toks: c.toks, at: end }, name));
        }
        Ok(Jsonb::Array(list))
    }

    /// `JSON_ARRAY(query [FORMAT JSON] [RETURNING type [FORMAT JSON]])`
    fn array_query(&self, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let query = c.until(|c| is_clause_word(c.toks, c.at, "RETURNING") || (c.is(0, "FORMAT") && c.is(1, "JSON")));
        self.format_note(&mut c)?;
        let clauses = c.toks.get(c.at..).unwrap_or_default();
        if c.eat("RETURNING") {
            c.until(|c| c.is(0, "FORMAT") && c.is(1, "JSON"));
            self.format_note(&mut c)?;
        }
        if !c.done() {
            return Err(self.near(&c, name));
        }
        let word = |w: &str| quoted(w, name);
        let punct = |t: Token| synth(t, name);
        // `(SELECT JSON_ARRAYAGG(q.a ...) FROM (query) AS q (a))`
        let mut call = vec![keyword("JSON_ARRAYAGG", name), punct(Token::LParen), word("q"), punct(Token::Period), word("a")];
        call.extend_from_slice(clauses);
        call.push(punct(Token::RParen));
        let (args_of_call, output) = self.format_values(&call[2..call.len() - 1], false)?;
        if let Some(note) = output {
            call[0] = quoted(&format!("json_arrayagg{OUTPUT_FORMAT_MARKER}{note}"), name);
        }
        call.splice(2..call.len() - 1, args_of_call);
        let mut aggregate = vec![punct(Token::LParen), keyword("SELECT", name)];
        aggregate.extend(call);
        aggregate.extend([keyword("FROM", name), punct(Token::LParen)]);
        aggregate.extend_from_slice(query);
        aggregate.extend([punct(Token::RParen), keyword("AS", name), one_column_alias("q", name), punct(Token::LParen), word("a")]);
        aggregate.extend([punct(Token::RParen), punct(Token::RParen)]);

        let mut args = Args::default();
        let mut pairs = vec![("fn", str_value("JSON_ARRAY_QUERY")), ("at", num_value(u64::from(self.position(name))))];
        pairs.push(("aggregate", self.expr_arg(&mut args, &aggregate, name)?));
        self.call(name, object(pairs), args)
    }

    /// `JSON(x [FORMAT JSON] [WITH|WITHOUT UNIQUE [KEYS]])`; `None` leaves a plain `json(x)` alone.
    fn constructor(&self, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Option<Vec<TokenWithSpan>>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let clause = |c: &Cursor| (c.is(0, "FORMAT") && c.is(1, "JSON")) || (matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) && c.is(1, "UNIQUE"));
        let value = c.until(clause);
        if c.done() {
            return Ok(None);
        }
        let format = self.format_note(&mut c)?;
        let mut unique = false;
        if matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) && c.is(1, "UNIQUE") {
            unique = c.is(0, "WITH");
            c.at += 2;
            c.eat("KEYS");
        }
        if !c.done() {
            return Err(self.near(&c, name));
        }
        let mut out = if unique { vec![quoted(JSON_CTOR_UNIQUE_MARKER, name)] } else { vec![name.clone()] };
        out.push(synth(Token::LParen, name));
        match format {
            Some((note, t)) => out.extend(value_format(value.to_vec(), note, &t)),
            None => out.extend_from_slice(value),
        }
        out.push(synth(Token::RParen, name));
        Ok(Some(out))
    }
}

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

/// `"\0jsonformat"(value, note)`
fn value_format(value: Vec<TokenWithSpan>, note: String, at: &TokenWithSpan) -> Vec<TokenWithSpan> {
    let mut out = vec![quoted(VALUE_FORMAT_MARKER, at), synth(Token::LParen, at)];
    out.extend(value);
    out.push(synth(Token::Comma, at));
    out.push(synth(Token::SingleQuotedString(note), at));
    out.push(synth(Token::RParen, at));
    out
}

impl Rewriter<'_> {
    /// Eat `FORMAT JSON [ENCODING name]`: its note and its first token.
    fn format_note(&self, c: &mut Cursor) -> Result<Option<(String, TokenWithSpan)>> {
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

    /// The arguments of a constructor with each `value FORMAT JSON` wrapped, and the note of a
    /// `RETURNING type FORMAT JSON`. `object` says that `:` and `VALUE` separate a key from its value.
    fn format_values(&self, toks: &[TokenWithSpan], object: bool) -> Result<(Vec<TokenWithSpan>, Option<String>)> {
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
                        output = Some(note);
                    } else {
                        let value = out.split_off(start);
                        out.extend(value_format(value, note, &at));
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
/// the marker identifier and the number of tokens consumed.
fn is_json(toks: &[TokenWithSpan]) -> Option<(String, usize)> {
    let mut c = Cursor { toks, at: 1 };
    let negated = c.eat("NOT");
    if !c.eat("JSON") {
        return None;
    }
    let kind = match c.word(0).as_deref() {
        Some(k @ ("VALUE" | "SCALAR" | "ARRAY" | "OBJECT")) => {
            c.at += 1;
            k.to_string()
        }
        _ => "VALUE".to_string(),
    };
    let mut unique = false;
    if matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) && c.is(1, "UNIQUE") {
        unique = c.is(0, "WITH");
        c.at += 2;
        c.eat("KEYS");
    }
    Some((format!("{IS_JSON_MARKER} {} {kind} {}", u8::from(negated), u8::from(unique)), c.at))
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
        let rewritten = rewrite(&tokens, &src)?.expect("rewritten");
        let calls = rewritten.iter().filter(|t| matches!(&t.token,
            Token::Word(w) if w.quote_style == Some('"') && w.value == SQLJSON_MARKER)).count();
        assert_eq!(calls, levels);
        Ok(())
    }

    #[test]
    fn exists_column_takes_no_on_empty_clause() {
        // PG grammar: an EXISTS column's behavior is only `... ON ERROR`; the `empty` after `ON` is the error.
        let query = "SELECT * FROM JSON_TABLE(jsonb '1', '$' COLUMNS (a int exists empty object on empty))";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"empty\"");
        assert_eq!(err.position, Some(79));
    }

    #[test]
    fn json_table_outside_a_table_reference_stops_at_its_parenthesis() {
        // PG: `SELECT JSON_TABLE('[]', '$')` is a syntax error at the `(` that follows the name.
        let query = "SELECT JSON_TABLE('[]', '$')";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src).err().expect("syntax error");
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
            assert!(rewrite(&tokens, &src).is_ok(), "{query}");
        }
        let query = "ALTER TABLE dst ALTER COLUMN n TYPE int USING JSON_TABLE('[1]', '$')";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");
        assert_eq!(err.position, Some(57));
    }

    #[test]
    fn json_without_an_argument_is_a_syntax_error_at_the_closing_parenthesis() {
        let query = "SELECT JSON()";
        let src = SourceMap::new(query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, query).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src).err().expect("syntax error");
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
        let err = rewrite(&tokens, &src).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");

        // Parenthesized elements after `,` in a FROM list are table references.
        let from_query = format!(
            "SELECT * FROM t, {items}, (JSON_TABLE('[1]', '$[*]' COLUMNS (n int PATH '$'))) AS jt"
        );
        let src = SourceMap::new(&from_query);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &from_query).tokenize_with_location().expect("tokenize");
        assert!(rewrite(&tokens, &src).is_ok());
        let sig: Vec<_> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).cloned().collect();
        let tf = compute_table_factors(&sig);
        let jt_idx = sig.iter().position(|t| word(t).as_deref() == Some("JSON_TABLE")).unwrap();
        assert!(tf[jt_idx]);

        // Statement boundary clears DELETE/MERGE USING context.
        let multi = "DELETE FROM a USING b; ALTER TABLE c ALTER COLUMN d TYPE int USING JSON_TABLE('[1]', '$')";
        let src = SourceMap::new(multi);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, multi).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");

        // Nested SELECT inside FROM resets `, (` back to SELECT list.
        let nested = "SELECT * FROM (SELECT 1, (JSON_TABLE('[1]', '$')))";
        let src = SourceMap::new(nested);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, nested).tokenize_with_location().expect("tokenize");
        let err = rewrite(&tokens, &src).err().expect("syntax error");
        assert_eq!(err.message, "syntax error at or near \"(\"");
    }
}
