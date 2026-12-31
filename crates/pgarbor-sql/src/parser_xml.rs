//! SQL/XML syntax sqlparser cannot read (gram.y `func_expr_common_subexpr`, `a_expr IS DOCUMENT_P`).
//!
//! Each construct becomes a call `XML_PLACEHOLDER('<spec>', args..)` backed by a typed
//! [`crate::table_layout::SyntaxMarker::Xml`] entry keyed by its exact token `Span`, where `<spec>`
//! is the construct name and its keywords and labels written by [`encode_spec`]; `binder::expr_xml`
//! reads it back. `x IS [NOT] DOCUMENT` becomes `x IS NULL IN (IS_DOCUMENT_PLACEHOLDER)` backed by
//! [`crate::table_layout::SyntaxMarker::IsDocument`], `XMLSERIALIZE` a cast of the call to its target
//! type (which also gets a typed NULL argument), and `XMLEXISTS` the `xmlexists` function.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use pgarbor_common::{PgError, Result};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::source::SourceMap;
use crate::strict_check::is_reserved;
use crate::table_layout::{SyntaxMarker, SyntaxMarkerEntry, IS_DOCUMENT_PLACEHOLDER, XML_PLACEHOLDER};
/// Separates the fields of a construct's spec string.
const LENGTH_END: char = ':';

/// Writes the spec fields of a marker call, each prefixed with its byte length because a quoted
/// name may hold any character.
pub(crate) fn encode_spec<S: AsRef<str>>(fields: &[S]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(fields.iter().map(|f| f.as_ref().len() + 4).sum());
    for f in fields {
        let f = f.as_ref();
        let _ = write!(out, "{}{LENGTH_END}{f}", f.len());
    }
    out
}

/// Reads [`encode_spec`] back; `None` for text it did not write.
pub(crate) fn decode_spec(mut spec: &str) -> Option<Vec<&str>> {
    let mut fields = Vec::new();
    while !spec.is_empty() {
        let (length, rest) = spec.split_once(LENGTH_END)?;
        let length = length.parse().ok()?;
        fields.push(rest.get(..length)?);
        spec = rest.get(length..)?;
    }
    Some(fields)
}

const NAMES: [&str; 9] =
    ["XMLTABLE", "XMLCONCAT", "XMLELEMENT", "XMLEXISTS", "XMLFOREST", "XMLPARSE", "XMLPI", "XMLROOT", "XMLSERIALIZE"];

/// Rewrite the XML syntax of a statement; `None` when it has none.
pub(crate) fn rewrite(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Option<Vec<TokenWithSpan>>> {
    let relevant = |t: &TokenWithSpan| word(t).is_some_and(|w| w == "DOCUMENT" || NAMES.contains(&w.as_str()));
    if !toks.iter().any(relevant) {
        return Ok(None);
    }
    // These take relation and column names only.
    let first = toks.iter().find(|t| !matches!(t.token, Token::Whitespace(_))).and_then(word);
    if matches!(first.as_deref(), Some("VACUUM" | "ANALYZE" | "ANALYSE")) {
        return Ok(None);
    }
    let sig: Vec<TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).cloned().collect();
    Rewriter {
        src,
        rewritten: RefCell::default(),
        searches: Cell::new(0),
        kept: Cell::new(0),
        markers: RefCell::new(syntax_markers),
    }
    .expand(&sig)
    .map(Some)
}

fn word(t: &TokenWithSpan) -> Option<String> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// The value of a `ColLabel`: folded to lower case unless quoted.
fn label(t: &TokenWithSpan) -> Option<String> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_lowercase()),
        Token::Word(w) => Some(w.value.clone()),
        _ => None,
    }
}

fn synth(token: Token, like: &TokenWithSpan) -> TokenWithSpan {
    TokenWithSpan::new(token, like.span)
}

fn quoted(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    synth(Token::Word(Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), like)
}

fn keyword(name: &str, like: &TokenWithSpan) -> TokenWithSpan {
    synth(Token::make_keyword(name), like)
}

/// Index of the parenthesis closing the one at `open`.
fn closing(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// Positions of the tokens at bracket depth 0 for which `pred` holds.
fn top_level(toks: &[TokenWithSpan], pred: impl Fn(&TokenWithSpan) -> bool) -> Vec<usize> {
    let mut depth = 0usize;
    let mut found = Vec::new();
    for (k, t) in toks.iter().enumerate() {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ if depth == 0 && pred(t) => found.push(k),
            _ => {}
        }
    }
    found
}

/// The type name before a trailing `option` word of `XMLSERIALIZE`. `indent` and `no` can also name
/// the type, so the word is an option only if a whole type name, not a dangling qualifier, precedes it.
fn before_type_option<'t>(ty: &'t [TokenWithSpan], option: &str) -> Option<&'t [TokenWithSpan]> {
    match ty {
        [head @ .., last] if word(last).as_deref() == Some(option) => {
            head.last().is_some_and(|t| t.token != Token::Period).then_some(head)
        }
        _ => None,
    }
}

/// XMLTABLE is a table-function grammar construct only in a FROM item; a table name in DDL
/// may use the same spelling. For comma-separated items, find the preceding FROM at this level.
fn xmltable_from_position(toks: &[TokenWithSpan], mut index: usize) -> bool {
    while index > 0 && toks[index - 1].token == Token::LParen {
        index -= 1;
    }
    let Some(prev) = index.checked_sub(1).and_then(|i| toks.get(i)) else { return false };
    if matches!(word(prev).as_deref(), Some("FROM" | "JOIN" | "LATERAL")) {
        return true;
    }
    if word(prev).as_deref() == Some("USING") {
        return opens_using_sources(&toks[..index - 1]);
    }
    if prev.token != Token::Comma { return false; }
    let mut depth = 0usize;
    for t in toks[..index - 1].iter().rev() {
        match t.token {
            Token::RParen | Token::RBracket => depth += 1,
            Token::LParen | Token::LBracket if depth == 0 => return false,
            Token::LParen | Token::LBracket => depth -= 1,
            _ if depth == 0 => match word(t).as_deref() {
                Some("FROM" | "JOIN") => return true,
                Some("SELECT" | "WHERE" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "RETURNING" | "VALUES") => return false,
                _ => {}
            },
            _ => {}
        }
    }
    false
}

/// Whether a `USING` after `toks` starts the sources of `DELETE FROM` or `MERGE INTO`, rather than
/// being that of a join or an expression.
fn opens_using_sources(toks: &[TokenWithSpan]) -> bool {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().rev() {
        match t.token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => return false,
            Token::LParen => depth -= 1,
            _ if depth == 0 => {
                let next = toks.get(k + 1).and_then(word);
                match (word(t).as_deref(), next.as_deref()) {
                    (Some("DELETE"), Some("FROM")) | (Some("MERGE"), Some("INTO")) => return true,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    false
}

/// The XML keywords are `col_name_keyword`s, so a relation, type or alias may be spelled like one
/// and be followed by a column list: is `name (..)` at `index` such a name and not a construct?
fn name_position(toks: &[TokenWithSpan], index: usize) -> bool {
    let at = |back: usize| index.checked_sub(back).and_then(|i| toks.get(i)).and_then(word);
    // `[WITH] name (columns) AS [[NOT] MATERIALIZED] (query)`. Without the name's position and the
    // parenthesis, `AS materialized` is the alias of a construct.
    let cte = || {
        let Some(close) = closing(toks, index + 1) else { return false };
        let word_at = |k: usize| toks.get(k).and_then(word);
        let mut k = close + 1;
        if word_at(k).as_deref() != Some("AS") {
            return false;
        }
        k += 1;
        if word_at(k).as_deref() == Some("NOT") {
            k += 1;
        }
        if word_at(k).as_deref() == Some("MATERIALIZED") {
            k += 1;
        }
        toks.get(k).is_some_and(|t| t.token == Token::LParen) && in_with_list(toks, index)
    };
    // `FROM item name (columns)`, an alias without `AS`: the item is a relation or function name,
    // or ends in a parenthesis.
    let bare_alias = || {
        // A function or relation name, which may be a keyword sqlparser knows (`UNNEST`, `CAST`).
        let item_word = |k: usize| word(&toks[k]).filter(|w| !matches!(w.as_str(), "FROM" | "JOIN" | "LATERAL"));
        // `function(..) WITH ORDINALITY name (columns)`: the item ends before `WITH`.
        let ordinality = at(1).as_deref() == Some("ORDINALITY")
            && at(2).as_deref() == Some("WITH")
            && index.checked_sub(3).is_some_and(|k| toks[k].token == Token::RParen);
        let Some(mut i) = index.checked_sub(if ordinality { 3 } else { 1 }) else { return false };
        if toks[i].token == Token::RParen {
            let mut depth = 0usize;
            loop {
                match toks[i].token {
                    Token::RParen => depth += 1,
                    Token::LParen => depth = depth.saturating_sub(1),
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
                let Some(k) = i.checked_sub(1) else { return false };
                i = k;
            }
            if let Some(k) = i.checked_sub(1)
                && matches!(toks[k].token, Token::Word(_)) && (toks[k].token.to_string().starts_with('"') || item_word(k).is_some()) {
                    i = k;
                }
        } else if !matches!(&toks[i].token, Token::Word(w) if w.quote_style.is_some()) {
            // A reserved word names an item only after a schema.
            let qualified = i.checked_sub(1).is_some_and(|k| toks[k].token == Token::Period);
            let named = item_word(i).is_some_and(|w| qualified || !is_reserved(&w.to_ascii_lowercase()));
            if !named {
                return false;
            }
        }
        while i >= 2 && toks[i - 1].token == Token::Period {
            i -= 2;
        }
        if i.checked_sub(1).and_then(|k| word(&toks[k])).as_deref() == Some("ONLY") {
            i -= 1;
        }
        xmltable_from_position(toks, i)
    };
    // `CREATE [UNIQUE] INDEX .. ON [ONLY] relation (..)`; later `ON`s belong to expressions.
    let indexed = || {
        let back = if at(1).as_deref() == Some("ONLY") { 2 } else { 1 };
        let Some(on) = index.checked_sub(back).filter(|_| at(back).as_deref() == Some("ON")) else { return false };
        toks.first().and_then(word).as_deref() == Some("CREATE")
            && toks[..on].iter().any(|t| word(t).as_deref() == Some("INDEX"))
            && !toks[..on].iter().any(|t| word(t).as_deref() == Some("ON"))
    };
    match at(1).as_deref() {
        Some("PREPARE" | "TABLE" | "INTO" | "REFERENCES" | "COPY" | "VIEW" | "TYPE" | "OF" | "AS") => true,
        Some("EXISTS") => at(2).as_deref() == Some("NOT") && at(3).as_deref() == Some("IF"),
        Some("ON" | "ONLY") => indexed(),
        _ => cte() || bare_alias(),
    }
}

/// Whether `toks[index]` is where a `WITH` list names a query: after `WITH [RECURSIVE]`, or after a
/// comma of that list.
fn in_with_list(toks: &[TokenWithSpan], index: usize) -> bool {
    let Some(prev) = index.checked_sub(1).and_then(|i| toks.get(i)) else { return false };
    if matches!(word(prev).as_deref(), Some("WITH" | "RECURSIVE")) {
        return true;
    }
    if prev.token != Token::Comma {
        return false;
    }
    let mut depth = 0usize;
    for (k, t) in toks[..index - 1].iter().enumerate().rev() {
        match t.token {
            Token::RParen | Token::RBracket => depth += 1,
            Token::LParen | Token::LBracket if depth == 0 => return false,
            Token::LParen | Token::LBracket => depth -= 1,
            _ if depth == 0 => {
                let next = |n: usize| toks.get(k + n).and_then(word);
                match word(t).as_deref() {
                    // `WITH ORDINALITY` and `WITH TIME ZONE` open no list.
                    Some("WITH") => match (next(1).as_deref(), next(2).as_deref()) {
                        (Some("ORDINALITY"), _) | (Some("TIME"), Some("ZONE")) => {}
                        _ => return true,
                    },
                    Some("SELECT" | "FROM") => return false,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    false
}

fn split_commas(toks: &[TokenWithSpan]) -> Vec<&[TokenWithSpan]> {
    let mut parts = Vec::new();
    let mut start = 0;
    for k in top_level(toks, |t| t.token == Token::Comma) {
        parts.push(&toks[start..k]);
        start = k + 1;
    }
    parts.push(&toks[start..]);
    parts
}

/// Tokens kept for searches: enough for over a hundred nested XMLTABLEs. Their number grows with the
/// square of the nesting; beyond this the statement is refused as nested too deeply (54001).
const MAX_KEPT: usize = 1_000_000;

struct Rewriter<'a> {
    src: &'a SourceMap,
    /// What each construct became, keyed by the address of its name in the statement's tokens.
    /// Finding where an operand ends expands it before its clause does, so without this the work
    /// would double at every level of nesting. Every expanded slice borrows from those tokens.
    rewritten: RefCell<HashMap<*const TokenWithSpan, Result<Vec<TokenWithSpan>>>>,
    /// Constructs being rewritten that look for the end of an operand by trying prefixes
    /// ([`Self::complete_expr`]). Only what is inside one is rewritten again, so only that is kept:
    /// every level of a nest holds a copy of the levels below it.
    searches: Cell<u32>,
    /// Tokens in `rewritten`, at most [`MAX_KEPT`].
    kept: Cell<usize>,
    markers: RefCell<&'a mut Vec<SyntaxMarkerEntry>>,
}

/// A rewritten construct: the spec fields and the argument expressions.
struct Call {
    spec: Vec<String>,
    args: Vec<Vec<TokenWithSpan>>,
}

impl Rewriter<'_> {
    fn syntax(&self, t: &TokenWithSpan) -> PgError {
        let e = PgError::syntax(format!("syntax error at or near \"{}\"", t.token), None);
        match self.src.char_pos(t.span.start) {
            Some(p) => e.with_position(p),
            None => e,
        }
    }

    /// Once this fails, every [`Self::expand`] does: a search takes the error for an incomplete operand
    /// and would go on.
    fn check_kept(&self) -> Result<()> {
        if self.kept.get() > MAX_KEPT { Err(pgarbor_common::stack::depth_error()) } else { Ok(()) }
    }

    fn expand(&self, toks: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        pgarbor_common::stack::check()?;
        self.check_kept()?;
        // Not sized for all of `toks`: every level of a nest would reserve room for the levels below.
        let mut out: Vec<TokenWithSpan> = Vec::new();
        let mut i = 0;
        while let Some(t) = toks.get(i) {
            let w = word(t);
            // After a qualification dot, `is` is a field name.
            let after_dot = out.last().is_some_and(|t| t.token == Token::Period);
            if w.as_deref() == Some("IS") && !after_dot {
                let negated = toks.get(i + 1).and_then(word).as_deref() == Some("NOT");
                let at = i + 1 + usize::from(negated);
                if let Some(document) = toks.get(at).filter(|d| word(d).as_deref() == Some("DOCUMENT")) {
                    // Both halves are postfix, so what follows applies to the whole predicate.
                    let marker = SyntaxMarker::IsDocument { negated };
                    let mut markers = self.markers.borrow_mut();
                    if !markers.iter().any(|e| e.span == document.span && e.marker == marker) {
                        markers.push(SyntaxMarkerEntry { span: document.span, marker });
                    }
                    drop(markers);
                    out.push(t.clone());
                    out.push(keyword("NULL", t));
                    out.push(keyword("IN", t));
                    out.push(synth(Token::LParen, document));
                    out.push(quoted(IS_DOCUMENT_PLACEHOLDER, document));
                    out.push(synth(Token::RParen, document));
                    i = at + 1;
                    continue;
                }
            }
            let name = w.filter(|w| NAMES.contains(&w.as_str()) && (w != "XMLTABLE" || xmltable_from_position(toks, i)));
            let open = toks.get(i + 1).is_some_and(|t| t.token == Token::LParen);
            // A prepared statement or relation may carry one of these names before its own list.
            let names_object = out.last().and_then(word).is_some_and(|w| matches!(w.as_str(), "PREPARE" | "EXECUTE" | "INTO" | "TABLE" | "REFERENCES"));
            if let (Some(name), false, true) = (name, after_dot || names_object, open && !name_position(toks, i))
                && let Some(close) = closing(toks, i + 1) {
                    let body = &toks[i + 2..close];
                    let key = std::ptr::from_ref(t);
                    let done = self.rewritten.borrow().get(&key).cloned();
                    let rewritten = done.unwrap_or_else(|| {
                        let mut call = Vec::new();
                        let search = u32::from(matches!(name.as_str(), "XMLTABLE" | "XMLEXISTS"));
                        self.searches.set(self.searches.get() + search);
                        let result = self.construct(&name, t, &toks[close], body, &mut call).map(|()| call);
                        self.searches.set(self.searches.get() - search);
                        if self.searches.get() > 0 {
                            self.kept.set(self.kept.get() + result.as_ref().map_or(0, Vec::len));
                            self.check_kept()?;
                            self.rewritten.borrow_mut().insert(key, result.clone());
                        }
                        result
                    });
                    out.extend(rewritten?);
                    i = close + 1;
                    continue;
                }
            out.push(t.clone());
            i += 1;
        }
        Ok(out)
    }

    fn construct(
        &self,
        name: &str,
        head: &TokenWithSpan,
        close: &TokenWithSpan,
        body: &[TokenWithSpan],
        out: &mut Vec<TokenWithSpan>,
    ) -> Result<()> {
        let mut call = Call { spec: vec![name.to_ascii_lowercase()], args: Vec::new() };
        let mut cast_to = None;
        match name {
            "XMLCONCAT" => {
                for part in split_commas(body) {
                    call.args.push(self.expr(part, close)?);
                }
            }
            "XMLFOREST" => {
                for part in split_commas(body) {
                    self.labelled(part, close, &mut call)?;
                }
            }
            "XMLELEMENT" => self.element(body, close, &mut call)?,
            "XMLPI" => {
                let parts = split_commas(body);
                call.spec.push(self.name_clause(parts[0], close)?);
                match parts.as_slice() {
                    [_] => {}
                    [_, content] => call.args.push(self.expr(content, close)?),
                    [_, _, extra, ..] => return Err(self.syntax(extra.first().unwrap_or(close))),
                    [] => return Err(self.syntax(close)),
                }
            }
            "XMLROOT" => self.root(body, close, &mut call)?,
            "XMLPARSE" => {
                call.spec.push(self.document_or_content(body, close)?);
                let mut rest = &body[1..];
                let mut preserve = false;
                if let [head @ .., a, b] = rest {
                    let mode = word(a).filter(|m| m == "PRESERVE" || m == "STRIP");
                    if let (Some(mode), Some("WHITESPACE")) = (mode, word(b).as_deref()) {
                        preserve = mode == "PRESERVE";
                        rest = head;
                    }
                }
                call.spec.push(u8::from(preserve).to_string());
                call.args.push(self.expr(rest, close)?);
            }
            "XMLSERIALIZE" => {
                call.spec.push(self.document_or_content(body, close)?);
                let rest = &body[1..];
                let Some(&as_at) = top_level(rest, |t| word(t).as_deref() == Some("AS")).last() else {
                    return Err(self.syntax(close));
                };
                let mut ty = &rest[as_at + 1..];
                let mut indent = false;
                                if let Some(head) = before_type_option(ty, "INDENT") {
                    ty = head;
                    indent = true;
                    if let Some(head) = before_type_option(ty, "NO") {
                        ty = head;
                        indent = false;
                    }
                }
                if ty.is_empty() {
                    return Err(self.syntax(close));
                }
                call.spec.push(u8::from(indent).to_string());
                call.args.push(self.expr(&rest[..as_at], close)?);
                let mut null = vec![keyword("CAST", head), synth(Token::LParen, head), keyword("NULL", head)];
                null.push(keyword("AS", head));
                null.extend_from_slice(ty);
                null.push(synth(Token::RParen, close));
                call.args.push(null);
                cast_to = Some(ty.to_vec());
            }
            "XMLEXISTS" => return self.exists(head, close, body, out),
            "XMLTABLE" => self.table(body, close, &mut call)?,
            _ => return Err(self.syntax(head)),
        }
        if let Some(ty) = &cast_to {
            out.push(keyword("CAST", head));
            out.push(synth(Token::LParen, head));
            self.emit(call, head, close, out);
            out.push(keyword("AS", head));
            out.extend_from_slice(ty);
            out.push(synth(Token::RParen, close));
        } else {
            self.emit(call, head, close, out);
        }
        Ok(())
    }

    fn emit(&self, call: Call, head: &TokenWithSpan, close: &TokenWithSpan, out: &mut Vec<TokenWithSpan>) {
        let mut markers = self.markers.borrow_mut();
        if !markers.iter().any(|e| e.span == head.span && e.marker == SyntaxMarker::Xml) {
            markers.push(SyntaxMarkerEntry { span: head.span, marker: SyntaxMarker::Xml });
        }
        drop(markers);
        out.push(quoted(XML_PLACEHOLDER, head));
        out.push(synth(Token::LParen, head));
        let spec = encode_spec(&call.spec);
        out.push(synth(Token::SingleQuotedString(spec), head));
        for arg in call.args {
            out.push(synth(Token::Comma, head));
            out.extend(arg);
        }
        out.push(synth(Token::RParen, close));
    }

    fn expr(&self, toks: &[TokenWithSpan], close: &TokenWithSpan) -> Result<Vec<TokenWithSpan>> {
        if toks.is_empty() {
            return Err(self.syntax(close));
        }
        self.expand(toks)
    }

    /// An operand gram.y reads as `c_expr`: no operator may stand outside its own parentheses,
    /// brackets or `CASE`.
    fn operand(&self, toks: &[TokenWithSpan], close: &TokenWithSpan) -> Result<Vec<TokenWithSpan>> {
        let mut nesting = 0usize;
        let mut after_dot = false;
        for (i, t) in toks.iter().enumerate() {
            let keyword = word(t);
            let operator = match &t.token {
                Token::LParen | Token::LBracket => {
                    nesting += 1;
                    false
                }
                Token::RParen | Token::RBracket => {
                    nesting = nesting.saturating_sub(1);
                    false
                }
                // A keyword after a dot is a field name.
                Token::Word(_) if after_dot => false,
                Token::Word(_) => match keyword.as_deref() {
                    Some("CASE") => {
                        nesting += 1;
                        false
                    }
                    Some("END") => {
                        nesting = nesting.saturating_sub(1);
                        false
                    }
                    Some("NOT") => true,
                    // Past the start these continue an expression; at the start they name it.
                    Some(
                        "AND" | "OR" | "IS" | "ISNULL" | "NOTNULL" | "IN" | "LIKE" | "ILIKE" | "SIMILAR" | "BETWEEN"
                        | "OVERLAPS" | "COLLATE" | "AT" | "OPERATOR",
                    ) => i > 0,
                    _ => false,
                },
                Token::Period | Token::Number(..) => false,
                Token::Mul if after_dot => false,
                // Every other constant and parameter starts with a letter, a quote or `$`.
                other => !other.to_string().starts_with(|c: char| c.is_alphanumeric() || c == '\'' || c == '$'),
            };
            if operator && nesting == 0 {
                return Err(self.syntax(t));
            }
            after_dot = t.token == Token::Period;
        }
        self.expr(toks, close)
    }
}

#[path = "parser_xml_clauses.rs"]
mod parser_xml_clauses;

#[cfg(test)]
#[path = "parser_xml_tests.rs"]
mod tests;
