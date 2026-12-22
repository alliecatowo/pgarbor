//! `CREATE RULE`, `ALTER RULE`, `DROP RULE` and `COMMENT ON RULE` (sqlparser has none of them).
//! PG references: `gram.y` `RuleStmt`, `RenameStmt`, `DropStmt`, `CommentStmt`.
//!
//! The rule condition and each action command are kept as SOURCE TEXT padded with blanks up to the
//! position they were written at, so parsing and binding them later reports PostgreSQL's cursor
//! positions.
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{Ident, ObjectName, ObjectNamePart};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::diag;
use crate::source::SourceMap;

/// The event of a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleEvent {
    Select,
    Update,
    Insert,
    Delete,
}

impl RuleEvent {
    /// `pg_rewrite.ev_type`.
    pub fn code(self) -> u8 {
        match self {
            RuleEvent::Select => b'1',
            RuleEvent::Update => b'2',
            RuleEvent::Insert => b'3',
            RuleEvent::Delete => b'4',
        }
    }
}

/// One parsed rule command.
#[derive(Clone, Debug, PartialEq)]
pub enum RuleSyntax {
    Create {
        or_replace: bool,
        name: Ident,
        event: RuleEvent,
        table: ObjectName,
        /// The `WHERE` condition, padded (module docs).
        qual: Option<String>,
        instead: bool,
        /// The action commands, padded; empty = `NOTHING`.
        actions: Vec<String>,
    },
    Rename { name: Ident, table: ObjectName, new_name: Ident },
    Drop { if_exists: bool, name: Ident, table: ObjectName },
    Comment { name: Ident, table: ObjectName, comment: Option<String> },
}

struct Cursor<'a> {
    /// The statement's tokens without whitespace; the last one is EOF.
    tokens: Vec<&'a TokenWithSpan>,
    at: usize,
    src: &'a SourceMap,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> &'a TokenWithSpan {
        self.tokens[self.at.min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> &'a TokenWithSpan {
        let t = self.peek();
        if self.at + 1 < self.tokens.len() {
            self.at += 1;
        }
        t
    }

    fn fail_at(&self, t: &TokenWithSpan) -> PgError {
        if matches!(t.token, Token::EOF) {
            return diag::syntax_error_eof(self.src.end_pos());
        }
        let pos = self.src.pos_of_span(t.span.clone());
        match (self.src.byte_offset(t.span.start), self.src.byte_offset(t.span.end)) {
            (Some(s), Some(e)) => diag::syntax_error_near(self.src.slice(s, e), pos),
            _ => diag::syntax("syntax error", pos),
        }
    }

    fn fail(&self) -> PgError {
        self.fail_at(self.peek())
    }

    fn is(&self, kw: &str) -> bool {
        matches!(&self.peek().token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw))
    }

    fn word(&mut self, kw: &str) -> bool {
        let found = self.is(kw);
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, kw: &str) -> Result<()> {
        if self.word(kw) {
            Ok(())
        } else {
            Err(self.fail())
        }
    }

    fn ident(&mut self) -> Result<Ident> {
        let t = self.peek();
        match &t.token {
            Token::Word(w) => {
                self.advance();
                Ok(Ident { value: w.value.clone(), quote_style: w.quote_style, span: t.span.clone() })
            }
            _ => Err(self.fail()),
        }
    }

    fn name(&mut self) -> Result<ObjectName> {
        let mut parts = vec![ObjectNamePart::Identifier(self.ident()?)];
        while matches!(self.peek().token, Token::Period) {
            self.advance();
            parts.push(ObjectNamePart::Identifier(self.ident()?));
        }
        Ok(ObjectName(parts))
    }

    fn finish(&self) -> Result<()> {
        if matches!(self.peek().token, Token::EOF) {
            Ok(())
        } else {
            Err(self.fail())
        }
    }

    /// The source text of tokens `from..to`, preceded by one blank per earlier character.
    fn padded(&self, from: usize, to: usize) -> Result<String> {
        let bad = || PgError::internal("rule command without a source position");
        let first = self.tokens.get(from).ok_or_else(bad)?;
        let last = self.tokens.get(to.checked_sub(1).ok_or_else(bad)?).ok_or_else(bad)?;
        let start = self.src.byte_offset(first.span.start).ok_or_else(bad)?;
        let end = self.src.byte_offset(last.span.end).ok_or_else(bad)?;
        let mut out: String = self.src.slice(0, start).chars().map(|c| if c == '\n' { '\n' } else { ' ' }).collect();
        out.push_str(self.src.slice(start, end));
        Ok(out)
    }
}

/// Parse one statement chunk that starts with a rule command head (`tokens` end with EOF).
pub fn parse(tokens: &[TokenWithSpan], src: &SourceMap) -> Result<RuleSyntax> {
    let tokens: Vec<&TokenWithSpan> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    if tokens.is_empty() {
        return Err(PgError::internal("empty rule statement"));
    }
    let mut c = Cursor { tokens, at: 0, src };
    if c.word("CREATE") {
        return create(&mut c);
    }
    if c.word("ALTER") {
        c.expect("RULE")?;
        let name = c.ident()?;
        c.expect("ON")?;
        let table = c.name()?;
        c.expect("RENAME")?;
        c.expect("TO")?;
        let new_name = c.ident()?;
        c.finish()?;
        return Ok(RuleSyntax::Rename { name, table, new_name });
    }
    if c.word("DROP") {
        c.expect("RULE")?;
        let if_exists = c.word("IF");
        if if_exists {
            c.expect("EXISTS")?;
        }
        let name = c.ident()?;
        c.expect("ON")?;
        let table = c.name()?;
        let _ = c.word("CASCADE") || c.word("RESTRICT");
        c.finish()?;
        return Ok(RuleSyntax::Drop { if_exists, name, table });
    }
    c.expect("COMMENT")?;
    c.expect("ON")?;
    c.expect("RULE")?;
    let name = c.ident()?;
    c.expect("ON")?;
    let table = c.name()?;
    c.expect("IS")?;
    let comment = if c.word("NULL") {
        None
    } else {
        let t = c.peek();
        let s = match &t.token {
            Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) | Token::UnicodeStringLiteral(s) => s.clone(),
            Token::DollarQuotedString(d) => d.value.clone(),
            _ => return Err(c.fail()),
        };
        c.advance();
        Some(s)
    };
    c.finish()?;
    Ok(RuleSyntax::Comment { name, table, comment })
}

fn create(c: &mut Cursor<'_>) -> Result<RuleSyntax> {
    let or_replace = c.word("OR");
    if or_replace {
        c.expect("REPLACE")?;
    }
    c.expect("RULE")?;
    let name = c.ident()?;
    c.expect("AS")?;
    c.expect("ON")?;
    let event = if c.word("SELECT") {
        RuleEvent::Select
    } else if c.word("INSERT") {
        RuleEvent::Insert
    } else if c.word("UPDATE") {
        RuleEvent::Update
    } else if c.word("DELETE") {
        RuleEvent::Delete
    } else {
        return Err(c.fail());
    };
    c.expect("TO")?;
    let table = c.name()?;
    let qual = if c.word("WHERE") {
        let from = c.at;
        let mut depth = 0i32;
        loop {
            match &c.peek().token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::EOF => return Err(c.fail()),
                _ if depth == 0 && c.is("DO") => break,
                _ => {}
            }
            c.advance();
        }
        if c.at == from {
            return Err(c.fail());
        }
        Some(c.padded(from, c.at)?)
    } else {
        None
    };
    c.expect("DO")?;
    let instead = c.word("INSTEAD");
    if !instead {
        c.word("ALSO");
    }
    let mut actions = Vec::new();
    if c.word("NOTHING") {
        c.finish()?;
    } else if matches!(c.peek().token, Token::LParen) && !starts_parenthesized_query(c) {
        c.advance();
        let mut from = c.at;
        let mut depth = 0i32;
        loop {
            let t = c.peek();
            match &t.token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => break,
                Token::RParen => depth -= 1,
                Token::SemiColon if depth == 0 => {
                    if c.at > from {
                        actions.push(command(c, from, c.at)?);
                    }
                    from = c.at + 1;
                }
                Token::EOF => return Err(c.fail()),
                _ => {}
            }
            c.advance();
        }
        if c.at > from {
            actions.push(command(c, from, c.at)?);
        }
        c.advance();
        c.finish()?;
    } else {
        let from = c.at;
        while !matches!(c.peek().token, Token::EOF) {
            c.advance();
        }
        if c.at == from {
            return Err(c.fail());
        }
        actions.push(command(c, from, c.at)?);
    }
    Ok(RuleSyntax::Create { or_replace, name, event, table, qual, instead, actions })
}

/// `((SELECT ..) UNION ..)` written as the single action, not an action list.
fn starts_parenthesized_query(c: &Cursor<'_>) -> bool {
    matches!(c.tokens.get(c.at + 1).map(|t| &t.token), Some(Token::LParen))
}

/// The action command in tokens `from..to`: the grammar admits only queries, DML and NOTIFY.
fn command(c: &Cursor<'_>, from: usize, to: usize) -> Result<String> {
    let first = c.tokens[from];
    let allowed = match &first.token {
        Token::LParen => true,
        Token::Word(w) => ["SELECT", "INSERT", "UPDATE", "DELETE", "NOTIFY", "WITH", "VALUES", "TABLE"]
            .iter()
            .any(|k| w.quote_style.is_none() && w.value.eq_ignore_ascii_case(k)),
        _ => false,
    };
    if !allowed {
        return Err(c.fail_at(first));
    }
    c.padded(from, to)
}
