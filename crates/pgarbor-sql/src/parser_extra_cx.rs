//! Token cursor and error/literal helpers for [`super`].
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{DataType, Expr, Ident, ObjectName};
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::diag;
use crate::nesting;
use crate::source::SourceMap;
use crate::syntax_error::location_from_message;

// ---------------------------------------------------------------------------------------------
// Cursor and error helpers
// ---------------------------------------------------------------------------------------------

/// PostgreSQL's hint for `RecursionLimitExceeded` (same text as `syntax_error`).
const RECURSION_HINT: &str = "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.";

/// Token cursor over one statement chunk. `tokens` is a copy of the chunk, used to find the token
/// named by a sqlparser error message.
pub(super) struct Cx<'a> {
    pub(super) p: Parser<'a>,
    pub(super) tokens: Vec<TokenWithSpan>,
    pub(super) src: &'a SourceMap,
}

pub(super) fn is_word(t: &TokenWithSpan, kw: &str) -> bool {
    match &t.token {
        Token::Word(w) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw),
        _ => false,
    }
}

pub(super) fn is_eof(t: &TokenWithSpan) -> bool {
    matches!(t.token, Token::EOF)
}

/// Syntax error at a token: `syntax error at or near "<source text>"`, or end-of-input for EOF.
pub(crate) fn fail_at_token(t: &TokenWithSpan, src: &SourceMap) -> PgError {
    if is_eof(t) {
        return diag::syntax_error_eof(src.end_pos());
    }
    let pos = src.pos_of_span(t.span);
    match (src.byte_offset(t.span.start), src.byte_offset(t.span.end)) {
        (Some(s), Some(e)) => diag::syntax_error_near(src.slice(s, e), pos),
        _ => diag::syntax("syntax error", pos),
    }
}

/// 42601 `conflicting or redundant options` at a repeated option (PG `errorConflictingDefElem`).
pub(super) fn conflicting(cx: &Cx<'_>, t: &TokenWithSpan) -> PgError {
    diag::syntax("conflicting or redundant options", cx.src.pos_of_span(t.span))
}

impl<'a> Cx<'a> {
    pub(super) fn peek(&self) -> TokenWithSpan {
        self.p.peek_token()
    }

    pub(super) fn fail_at(&self, t: &TokenWithSpan) -> PgError {
        fail_at_token(t, self.src)
    }

    pub(super) fn fail_here(&self) -> PgError {
        self.fail_at(&self.peek())
    }

    /// Consume the next token if it is the unquoted keyword `kw`.
    pub(super) fn word(&mut self, kw: &str) -> bool {
        if is_word(&self.p.peek_token(), kw) {
            self.p.next_token();
            true
        } else {
            false
        }
    }

    pub(super) fn expect_word(&mut self, kw: &str) -> Result<()> {
        if self.word(kw) { Ok(()) } else { Err(self.fail_here()) }
    }

    pub(super) fn token(&mut self, t: &Token) -> bool {
        self.p.consume_token(t)
    }

    pub(super) fn expect_token(&mut self, t: &Token) -> Result<()> {
        if self.token(t) { Ok(()) } else { Err(self.fail_here()) }
    }

    /// Translate a sqlparser error. The offending token is the one named by the message location
    /// (`Expected: ..., found: X at Line: L, Column: C`); otherwise the cursor's next token.
    pub(super) fn parser_error(&self, e: ParserError) -> PgError {
        match e {
            ParserError::RecursionLimitExceeded => {
                PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(RECURSION_HINT)
            }
            ParserError::TokenizerError(msg) | ParserError::ParserError(msg) => {
                if let Some(loc) = location_from_message(&msg)
                    && let Some(t) = self
                        .tokens
                        .iter()
                        .find(|t| t.span.start.line == loc.line && t.span.start.column == loc.column)
                    {
                        return self.fail_at(t);
                    }
                self.fail_here()
            }
        }
    }

    pub(super) fn lift<T>(&self, r: std::result::Result<T, ParserError>) -> Result<T> {
        r.map_err(|e| self.parser_error(e))
    }

    pub(super) fn object_name(&mut self) -> Result<ObjectName> {
        let r = self.p.parse_object_name(false);
        self.lift(r)
    }

    pub(super) fn ident(&mut self) -> Result<Ident> {
        let r = self.p.parse_identifier();
        self.lift(r)
    }

    pub(super) fn expr(&mut self) -> Result<Expr> {
        let r = self.p.parse_expr();
        let mut e = self.lift(r)?;
        nesting::limit(&mut e)?;
        Ok(e)
    }

    pub(super) fn data_type(&mut self) -> Result<DataType> {
        let r = self.p.parse_data_type();
        self.lift(r)
    }

    /// Require end of statement (the next token must be EOF).
    pub(super) fn finish(&self) -> Result<()> {
        if is_eof(&self.peek()) { Ok(()) } else { Err(self.fail_here()) }
    }

    /// `item (, item)*`.
    pub(super) fn comma_list<T, F>(&mut self, mut f: F) -> Result<Vec<T>>
    where
        F: FnMut(&mut Self) -> Result<T>,
    {
        let mut out = vec![f(self)?];
        while self.token(&Token::Comma) {
            out.push(f(self)?);
        }
        Ok(out)
    }

    /// Consume a standard, escape, unicode or dollar-quoted string constant (PG `Sconst`), returning
    /// its contents. Consumes nothing and returns `None` for any other token.
    pub(super) fn string_const(&mut self) -> Option<String> {
        let t = self.peek();
        let s = match &t.token {
            Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) | Token::UnicodeStringLiteral(s) => s.clone(),
            Token::DollarQuotedString(d) => d.value.clone(),
            _ => return None,
        };
        self.p.next_token();
        Some(s)
    }

    /// PG `NumericOnly`: optional sign, then a number literal. The text keeps the sign.
    pub(super) fn numeric(&mut self) -> Result<String> {
        let sign = if self.token(&Token::Plus) {
            "+"
        } else if self.token(&Token::Minus) {
            "-"
        } else {
            ""
        };
        let t = self.peek();
        match &t.token {
            Token::Number(digits, _) => {
                let text = format!("{sign}{digits}");
                self.p.next_token();
                Ok(text)
            }
            _ => Err(self.fail_at(&t)),
        }
    }

    /// PG `SignedIconst` as an `i32` (ALTER DATABASE CONNECTION LIMIT).
    pub(super) fn signed_int(&mut self) -> Result<i32> {
        let t = self.peek();
        let text = self.numeric()?;
        let digits_only = text.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'+');
        if !digits_only {
            return Err(self.fail_at(&t));
        }
        text.parse::<i32>().map_err(|_| {
            PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{text}\" is out of range for type integer"))
        })
    }

    /// PG `defGetBoolean` input: TRUE/FALSE/ON/OFF, a string, or 0/1.
    pub(super) fn bool_value(&mut self, opt: &str) -> Result<bool> {
        let t = self.peek();
        let text = match &t.token {
            Token::Word(w) => {
                let v = w.value.to_ascii_lowercase();
                self.p.next_token();
                v
            }
            Token::Number(digits, _) => {
                let v = digits.clone();
                self.p.next_token();
                v
            }
            _ => match self.string_const() {
                Some(s) => s.to_ascii_lowercase(),
                None => return Err(self.fail_at(&t)),
            },
        };
        match text.as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => Ok(true),
            "false" | "f" | "no" | "n" | "off" | "0" => Ok(false),
            _ => Err(PgError::syntax(format!("{opt} requires a Boolean value"), None)),
        }
    }
}

/// `IF EXISTS` (returns whether it was present).
pub(super) fn parse_if_exists(cx: &mut Cx<'_>) -> Result<bool> {
    if cx.word("IF") {
        cx.expect_word("EXISTS")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Optional `CASCADE` / `RESTRICT` (PG `opt_drop_behavior`); returns true for CASCADE.
pub(super) fn parse_drop_behavior(cx: &mut Cx<'_>) -> bool {
    if cx.word("CASCADE") {
        true
    } else {
        cx.word("RESTRICT");
        false
    }
}

/// PG `RoleSpec` as used by OWNER TO, DROP OWNED, REASSIGN OWNED: `CURRENT_USER`, `SESSION_USER`,
/// `CURRENT_ROLE` (kept as idents with their upper-case keyword text) or a role name.
pub(super) fn role_spec(cx: &mut Cx<'_>) -> Result<Ident> {
    const ROLE_KEYWORDS: [&str; 3] = ["CURRENT_USER", "SESSION_USER", "CURRENT_ROLE"];
    let t = cx.peek();
    for kw in ROLE_KEYWORDS.iter() {
        if is_word(&t, kw) {
            cx.p.next_token();
            return Ok(Ident { value: (*kw).to_string(), quote_style: None, span: t.span });
        }
    }
    if let Token::Word(w) = &t.token {
        // `RoleSpec: NonReservedWord`. The name "none" is refused however it is written.
        let lower = w.value.to_ascii_lowercase();
        if w.quote_style.is_none() && crate::strict_check::is_reserved(&lower) {
            return Err(cx.fail_at(&t));
        }
        if w.value == "none" || (w.quote_style.is_none() && lower == "none") {
            let e = PgError::new(SqlState::RESERVED_NAME, "role name \"none\" is reserved");
            return Err(match cx.src.pos_of_span(t.span) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
    }
    cx.ident()
}

/// Case folding for GUC names and values: unquoted words are lower-cased (as PG's lexer does),
/// quoted ones are kept.
fn guc_part(id: &Ident) -> String {
    if id.quote_style.is_none() { id.value.to_ascii_lowercase() } else { id.value.clone() }
}

/// `a.b.c` GUC name (dotted parts joined with `.`).
pub(super) fn dotted_name(cx: &mut Cx<'_>) -> Result<String> {
    let mut parts = vec![guc_part(&cx.ident()?)];
    while cx.token(&Token::Period) {
        parts.push(guc_part(&cx.ident()?));
    }
    Ok(parts.join("."))
}

/// PG `var_value`: string constant, word (case-folded when unquoted) or number.
pub(super) fn var_value(cx: &mut Cx<'_>) -> Result<String> {
    if let Some(s) = cx.string_const() {
        return Ok(s);
    }
    let t = cx.peek();
    match &t.token {
        Token::Word(w) => {
            let v = if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() };
            cx.p.next_token();
            Ok(v)
        }
        Token::Number(..) | Token::Plus | Token::Minus => cx.numeric(),
        _ => Err(cx.fail_at(&t)),
    }
}
