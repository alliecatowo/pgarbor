//! SQL/XML syntax sqlparser cannot read (gram.y `func_expr_common_subexpr`, `a_expr IS DOCUMENT_P`).
//!
//! Each construct becomes a call `"\0xml"('<spec>', args..)`, where `<spec>` is the construct name and
//! its keywords and labels written by [`encode_spec`]; `binder::expr_xml` reads it back.
//! `x IS [NOT] DOCUMENT` becomes `x IS NULL IN ("\0isdocument <not>")`, `XMLSERIALIZE` a cast of the
//! call to its target type (which also gets a typed NULL argument), and `XMLEXISTS` the `xmlexists`
//! function.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use pgarbor_common::{PgError, Result};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::source::SourceMap;
use crate::strict_check::is_reserved;

/// Function name standing for a rewritten XML construct.
pub const XML_MARKER: &str = "\0xml";
/// Prefix of the identifier standing for an `IS DOCUMENT` predicate.
pub const IS_DOCUMENT_MARKER: &str = "\0isdocument";
/// Separates the fields of a construct's spec string.
const LENGTH_END: char = ':';

/// Writes the spec fields of a marker call, each prefixed with its byte length because a quoted
/// name may hold any character.
pub(crate) fn encode_spec<S: AsRef<str>>(fields: &[S]) -> String {
    fields.iter().map(|f| format!("{}{LENGTH_END}{}", f.as_ref().len(), f.as_ref())).collect()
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
pub(crate) fn rewrite(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Option<Vec<TokenWithSpan>>> {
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
    Rewriter { src, rewritten: RefCell::default(), searches: Cell::new(0), kept: Cell::new(0) }.expand(&sig).map(Some)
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
            if let Some(k) = i.checked_sub(1) {
                if matches!(toks[k].token, Token::Word(_)) && (toks[k].token.to_string().starts_with('"') || item_word(k).is_some()) {
                    i = k;
                }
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
                    let marker = format!("{IS_DOCUMENT_MARKER} {}", u8::from(negated));
                    out.push(t.clone());
                    out.push(keyword("NULL", t));
                    out.push(keyword("IN", t));
                    out.push(synth(Token::LParen, document));
                    out.push(quoted(&marker, document));
                    out.push(synth(Token::RParen, document));
                    i = at + 1;
                    continue;
                }
            }
            let name = w.filter(|w| NAMES.contains(&w.as_str()) && (w != "XMLTABLE" || xmltable_from_position(toks, i)));
            let open = toks.get(i + 1).is_some_and(|t| t.token == Token::LParen);
            // A prepared statement or relation may carry one of these names before its own list.
            let names_object = out.last().and_then(word).is_some_and(|w| matches!(w.as_str(), "PREPARE" | "EXECUTE" | "INTO" | "TABLE" | "REFERENCES"));
            if let (Some(name), false, true) = (name, after_dot || names_object, open && !name_position(toks, i)) {
                if let Some(close) = closing(toks, i + 1) {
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
        out.push(quoted(XML_MARKER, head));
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

    /// Does this prefix form one complete expression, ending before the next XMLTABLE option?
    fn complete_expr(&self, toks: &[TokenWithSpan], close: &TokenWithSpan) -> bool {
        let Ok(mut expanded) = self.expr(toks, close) else { return false };
        expanded.push(synth(Token::EOF, close));
        let dialect = sqlparser::dialect::PostgreSqlDialect {};
        let Ok(mut parser) = crate::nesting::parser(&dialect, expanded) else { return false };
        parser.parse_expr().is_ok() && parser.peek_token().token == Token::EOF
    }

    /// The position of the clause keyword `name`. A column may be spelled like it (`d.passing`), so
    /// it is the first such word that follows a complete operand.
    fn clause(name: &str, toks: &[TokenWithSpan], operand: &dyn Fn(&[TokenWithSpan]) -> bool) -> Option<usize> {
        let found = top_level(toks, |t| word(t).as_deref() == Some(name));
        found.iter().copied().find(|&k| operand(&toks[..k])).or_else(|| found.first().copied())
    }

    /// `a_expr [AS ColLabel]`; an absent label is recorded as empty.
    fn labelled(&self, part: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let mut expr = part;
        let mut name = String::new();
        if let [head @ .., kw, last] = part {
            if word(kw).as_deref() == Some("AS") {
                name = label(last).ok_or_else(|| self.syntax(last))?;
                expr = head;
            }
        }
        call.spec.push(name);
        call.args.push(self.expr(expr, close)?);
        Ok(())
    }

    /// `NAME ColLabel`.
    fn name_clause(&self, part: &[TokenWithSpan], close: &TokenWithSpan) -> Result<String> {
        match part {
            [kw, name] if word(kw).as_deref() == Some("NAME") => label(name).ok_or_else(|| self.syntax(name)),
            [kw, _, extra, ..] if word(kw).as_deref() == Some("NAME") => Err(self.syntax(extra)),
            [first, ..] => Err(self.syntax(first)),
            [] => Err(self.syntax(close)),
        }
    }

    fn document_or_content(&self, body: &[TokenWithSpan], close: &TokenWithSpan) -> Result<String> {
        let first = body.first().ok_or_else(|| self.syntax(close))?;
        match word(first).as_deref() {
            Some("DOCUMENT") => Ok("document".to_string()),
            Some("CONTENT") => Ok("content".to_string()),
            _ => Err(self.syntax(first)),
        }
    }

    /// `NAME ColLabel [, XMLATTRIBUTES(attr, ..)] [, a_expr, ..]`. The spec holds the element name, the
    /// number of attributes and their labels.
    fn element(&self, body: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let parts = split_commas(body);
        call.spec.push(self.name_clause(parts[0], close)?);
        let mut rest = &parts[1..];
        let mut attributes = Call { spec: Vec::new(), args: Vec::new() };
        if let Some((first, others)) = rest.split_first() {
            let is_attributes = first.first().and_then(word).as_deref() == Some("XMLATTRIBUTES")
                && first.get(1).is_some_and(|t| t.token == Token::LParen)
                && closing(first, 1) == Some(first.len() - 1);
            if is_attributes {
                for part in split_commas(&first[2..first.len() - 1]) {
                    self.labelled(part, close, &mut attributes)?;
                }
                rest = others;
            }
        }
        call.spec.push(attributes.spec.len().to_string());
        call.spec.append(&mut attributes.spec);
        call.args.append(&mut attributes.args);
        for part in rest {
            call.args.push(self.expr(part, close)?);
        }
        Ok(())
    }

    /// `a_expr, VERSION (a_expr | NO VALUE) [, STANDALONE (YES | NO | NO VALUE)]`.
    fn root(&self, body: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let parts = split_commas(body);
        let (value, version, standalone) = match parts.as_slice() {
            [v, ver] => (*v, *ver, None),
            [v, ver, s] => (*v, *ver, Some(*s)),
            _ => return Err(self.syntax(close)),
        };
        call.args.push(self.expr(value, close)?);
        let Some((kw, version)) = version.split_first() else { return Err(self.syntax(close)) };
        if word(kw).as_deref() != Some("VERSION") {
            return Err(self.syntax(kw));
        }
        let words = |toks: &[TokenWithSpan]| toks.iter().map(word).collect::<Option<Vec<_>>>().map(|w| w.join(" "));
        if let [no, value, extra, ..] = version {
            if word(no).as_deref() == Some("NO") && word(value).as_deref() == Some("VALUE") {
                return Err(self.syntax(extra));
            }
        }
        if words(version).as_deref() != Some("NO VALUE") {
            call.args.push(self.expr(version, close)?);
        }
        let mode = match standalone {
            None => "omitted",
            Some(s) => match words(s).as_deref() {
                Some("STANDALONE YES") => "yes",
                Some("STANDALONE NO") => "no",
                Some("STANDALONE NO VALUE") => "novalue",
                _ => return Err(self.syntax(s.first().unwrap_or(close))),
            },
        };
        call.spec.push(mode.to_string());
        Ok(())
    }

    /// `[XMLNAMESPACES(..),] c_expr PASSING .. COLUMNS column, ..`. The spec holds the number of
    /// namespaces and their names, then per column its name and option letters; the arguments are the
    /// namespace URIs, the row path, the document and per column a typed NULL, path and default.
    fn table(&self, body: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let row_ends = |prefix: &[TokenWithSpan]| {
            split_commas(prefix).last().is_some_and(|row| self.complete_expr(row, close))
        };
        let passing = Self::clause("PASSING", body, &row_ends).ok_or_else(|| self.syntax(close))?;
        let head = split_commas(&body[..passing]);
        let (namespaces, row) = match head.as_slice() {
            [row] => (None, *row),
            [ns, row] => (Some(*ns), *row),
            _ => return Err(self.syntax(close)),
        };
        let mut names = Vec::new();
        if let Some(ns) = namespaces {
            let wrapped = ns.first().and_then(word).as_deref() == Some("XMLNAMESPACES")
                && ns.get(1).is_some_and(|t| t.token == Token::LParen)
                && closing(ns, 1) == Some(ns.len() - 1);
            if !wrapped {
                return Err(self.syntax(ns.first().unwrap_or(close)));
            }
            for part in split_commas(&ns[2..ns.len() - 1]) {
                if part.first().and_then(word).as_deref() == Some("DEFAULT") {
                    names.push(String::new());
                    call.args.push(self.expr(&part[1..], close)?);
                } else {
                    let mut named = Call { spec: Vec::new(), args: Vec::new() };
                    self.labelled(part, close, &mut named)?;
                    if named.spec.iter().any(String::is_empty) {
                        return Err(self.syntax(close));
                    }
                    names.append(&mut named.spec);
                    call.args.append(&mut named.args);
                }
            }
        }
        call.spec.push(names.len().to_string());
        call.spec.append(&mut names);
        call.args.push(self.operand(row, close)?);
        let rest = &body[passing + 1..];
        let mechanism = |toks: &[TokenWithSpan]| {
            matches!(toks, [by, how] if word(by).as_deref() == Some("BY")
                && matches!(word(how).as_deref(), Some("REF" | "VALUE")))
        };
        fn strip<'t>(mut document: &'t [TokenWithSpan], mechanism: &dyn Fn(&[TokenWithSpan]) -> bool) -> &'t [TokenWithSpan] {
            if document.len() > 2 && mechanism(&document[..2]) {
                document = &document[2..];
            }
            if document.len() > 2 && mechanism(&document[document.len() - 2..]) {
                document = &document[..document.len() - 2];
            }
            document
        }
        let document_ends = |prefix: &[TokenWithSpan]| self.complete_expr(strip(prefix, &mechanism), close);
        let columns = Self::clause("COLUMNS", rest, &document_ends).ok_or_else(|| self.syntax(close))?;
        call.args.push(self.operand(strip(&rest[..columns], &mechanism), close)?);
        for column in split_commas(&rest[columns + 1..]) {
            self.table_column(column, close, call)?;
        }
        Ok(())
    }

    /// `name FOR ORDINALITY` or `name type [PATH e] [DEFAULT e] [NOT NULL | NULL]`.
    fn table_column(&self, column: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let Some((first, rest)) = column.split_first() else { return Err(self.syntax(close)) };
        call.spec.push(label(first).ok_or_else(|| self.syntax(first))?);
        if rest.iter().filter_map(word).collect::<Vec<_>>() == ["FOR", "ORDINALITY"] && rest.len() == 2 {
            let position = self.src.char_pos(first.span.start).map_or_else(String::new, |p| p.to_string());
            call.spec.push(format!("o{position}"));
            return Ok(());
        }
        let is_option = |t: &TokenWithSpan| matches!(word(t).as_deref(), Some("PATH" | "DEFAULT" | "NOT" | "NULL"));
        let mut candidates = top_level(rest, is_option);
        // The grammar is `name type options`, so a leading `path`, which is not reserved, names the
        // built-in type rather than the option. So does any word qualified by a preceding period.
        candidates.retain(|&n| match n.checked_sub(1) {
            Some(before) => rest[before].token != Token::Period,
            None => word(&rest[n]).as_deref() != Some("PATH"),
        });
        // The type ends at the first option. Each expression option consumes a complete expression,
        // including a NULL literal or a CASE expression, before the next option starts.
        let mut starts = Vec::new();
        let mut at = candidates.first().copied();
        while let Some(start) = at {
            starts.push(start);
            let option = word(&rest[start]);
            if matches!(option.as_deref(), Some("PATH" | "DEFAULT")) {
                at = None;
                for next in candidates.iter().copied().filter(|&n| n > start + 1) {
                    if self.complete_expr(&rest[start + 1..next], close) {
                        at = Some(next);
                        break;
                    }
                }
            } else {
                let after = if option.as_deref() == Some("NOT") { start + 2 } else { start + 1 };
                at = candidates.iter().copied().find(|&n| n >= after);
            }
        }
        // PG `xmltable_column_option_el`: an option written as an identifier is refused by name.
        if let Some(t) = rest.iter().find(|t| word(t).as_deref() == Some("__PG__IS_NOT_NULL")) {
            let e = PgError::syntax("option name \"__pg__is_not_null\" cannot be used in XMLTABLE", None);
            return Err(match self.src.char_pos(t.span.start) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
        let type_end = starts.first().copied().unwrap_or(rest.len());
        if type_end == 0 {
            return Err(self.syntax(rest.first().unwrap_or(close)));
        }
        let mut null = vec![keyword("CAST", first), synth(Token::LParen, first), keyword("NULL", first)];
        null.push(keyword("AS", first));
        null.extend_from_slice(&rest[..type_end]);
        null.push(synth(Token::RParen, first));
        call.args.push(null);
        let (mut path, mut default, mut nullability) = (None, None, None);
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(rest.len());
            let operand = &rest[start + 1..end];
            let option = word(&rest[start]).unwrap_or_default();
            let repeated = match option.as_str() {
                "PATH" => path.replace(operand).is_some(),
                "DEFAULT" => default.replace(operand).is_some(),
                "NULL" if operand.is_empty() => nullability.replace(false).is_some(),
                "NOT" if operand.len() == 1 && word(&operand[0]).as_deref() == Some("NULL") => {
                    nullability.replace(true).is_some()
                }
                _ => return Err(self.syntax(&rest[start])),
            };
            if repeated {
                return Err(self.syntax(&rest[start]));
            }
        }
        let mut letters = String::new();
        if nullability == Some(true) {
            letters.push('n');
        }
        if let Some(path) = path {
            letters.push('p');
            call.args.push(self.expr(path, close)?);
        }
        if let Some(default) = default {
            letters.push('d');
            call.args.push(self.expr(default, close)?);
        }
        call.spec.push(letters);
        Ok(())
    }

    /// `c_expr PASSING [BY {REF|VALUE}] c_expr [BY {REF|VALUE}]` -> `"xmlexists"(path, document)`.
    fn exists(
        &self,
        head: &TokenWithSpan,
        close: &TokenWithSpan,
        body: &[TokenWithSpan],
        out: &mut Vec<TokenWithSpan>,
    ) -> Result<()> {
        let path = |prefix: &[TokenWithSpan]| self.complete_expr(prefix, close);
        let passing = Self::clause("PASSING", body, &path).ok_or_else(|| self.syntax(close))?;
        let mechanism = |toks: &[TokenWithSpan]| {
            matches!(toks, [by, how] if word(by).as_deref() == Some("BY")
                && matches!(word(how).as_deref(), Some("REF" | "VALUE")))
        };
        let mut document = &body[passing + 1..];
        if document.len() > 2 && mechanism(&document[..2]) {
            document = &document[2..];
        }
        if document.len() > 2 && mechanism(&document[document.len() - 2..]) {
            document = &document[..document.len() - 2];
        }
        out.push(quoted("pg_catalog", head));
        out.push(synth(Token::Period, head));
        out.push(quoted("xmlexists", head));
        out.push(synth(Token::LParen, head));
        out.extend(self.operand(&body[..passing], close)?);
        out.push(synth(Token::Comma, head));
        out.extend(self.operand(document, close)?);
        out.push(synth(Token::RParen, close));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// Each level is the operand of two `XMLEXISTS`, so expanding an operand again after finding
    /// `PASSING` would double the work per level and never finish here.
    #[test]
    fn nested_xmlexists_paths_expand_each_operand_once() {
        let mut path = "'/r'".to_string();
        for _ in 0..24 {
            path = format!("(CASE WHEN XMLEXISTS({path} PASSING ('<r/>'::xml)) THEN '/r' ELSE '/x' END)");
        }
        let sql = format!("SELECT XMLEXISTS({path} PASSING BY REF ('<r/>'::xml) BY VALUE)");
        // Parsing expressions this deep needs more than a test thread's stack in a debug build.
        let parse = move || crate::parser::parse(&sql).map(|statements| statements.len());
        let parsed = std::thread::Builder::new().stack_size(64 << 20).spawn(parse).expect("thread").join();
        assert_eq!(parsed.expect("no panic").expect("valid SQL"), 1);
    }
}
