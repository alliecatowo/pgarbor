//! jsonpath tokens (PG `jsonpath_scan.l`).
use crate::numeric::io::{format_numeric, parse_numeric};
use pgarbor_common::{PgError, Result, SqlState};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Tok {
    /// Punctuation or operator.
    Punct(&'static str),
    /// Bare identifier or keyword (escapes already decoded).
    Word(String),
    Str(String),
    Variable(String),
    /// Numeric literal as written, without `_`, converted to decimal notation.
    Number(String),
    End,
}

pub(super) struct Lexed {
    pub tok: Tok,
    /// The source text of the token, for "at or near" messages.
    pub text: String,
}

pub(super) fn syntax(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, msg)
}

pub(super) fn near(msg: &str, text: &str) -> PgError {
    if text.is_empty() {
        syntax(format!("{msg} at end of jsonpath input"))
    } else {
        syntax(format!("{msg} at or near \"{text}\" of jsonpath input"))
    }
}

/// Characters that end a bare identifier.
fn is_special(c: char) -> bool {
    "?%$.[]{}()|&!=<>@#,*:-+/\\\"' \t\n\r\x0c".contains(c)
}

struct Cursor<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<char> {
        self.src.get(self.pos..)?.chars().next()
    }
    fn peek2(&self) -> Option<char> {
        self.src.get(self.pos..)?.chars().nth(1)
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }
    fn since(&self, start: usize) -> &'a str {
        let src: &'a str = self.src;
        src.get(start..self.pos).unwrap_or("")
    }

    fn hex(&mut self, n: usize) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = v * 16 + self.bump()?.to_digit(16)?;
        }
        Some(v)
    }

    /// The code point after `\u`: `XXXX` or `{X..}`.
    fn code_point(&mut self) -> Result<u32> {
        let bad = || syntax("invalid Unicode escape sequence");
        if self.peek() != Some('{') {
            return self.hex(4).ok_or_else(bad);
        }
        self.bump();
        let mut v = 0u32;
        let mut n = 0;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
            self.bump();
            v = v * 16 + d;
            n += 1;
            if n > 6 {
                return Err(bad());
            }
        }
        if n == 0 || self.bump() != Some('}') {
            return Err(bad());
        }
        Ok(v)
    }

    /// Decode the escape after a backslash into `out`.
    fn escape(&mut self, out: &mut String) -> Result<()> {
        let start = self.pos - 1;
        let Some(c) = self.bump() else { return Err(near("unexpected end after backslash", "")) };
        match c {
            'b' => out.push('\u{08}'),
            'f' => out.push('\u{0c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{0b}'),
            'x' => {
                let v = self.hex(2).ok_or_else(|| near("invalid hexadecimal character sequence", self.since(start)))?;
                push_code(out, v)?;
            }
            'u' => {
                let mut v = self.code_point()?;
                if (0xD800..=0xDBFF).contains(&v) {
                    let low = if self.bump() == Some('\\') && self.bump() == Some('u') { self.code_point()? } else { 0 };
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type jsonpath")
                            .with_detail("Unicode low surrogate must follow a high surrogate."));
                    }
                    v = 0x10000 + ((v - 0xD800) << 10) + (low - 0xDC00);
                } else if (0xDC00..=0xDFFF).contains(&v) {
                    return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type jsonpath")
                        .with_detail("Unicode low surrogate must follow a high surrogate."));
                }
                push_code(out, v)?;
            }
            other => out.push(other),
        }
        Ok(())
    }

    fn quoted(&mut self) -> Result<String> {
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(near("unterminated quoted string", "")),
                Some('"') => return Ok(out),
                Some('\\') => self.escape(&mut out)?,
                Some(c) => out.push(c),
            }
        }
    }

    fn word(&mut self, out: &mut String) -> Result<()> {
        while let Some(c) = self.peek() {
            if c == '\\' {
                self.bump();
                self.escape(out)?;
            } else if is_special(c) {
                break;
            } else {
                self.bump();
                out.push(c);
            }
        }
        Ok(())
    }

    /// `d(_?d)*`; returns false when there is no leading digit.
    fn digits(&mut self, radix: u32, out: &mut String) -> bool {
        let mut any = false;
        loop {
            match self.peek() {
                Some(c) if c.is_digit(radix) => {
                    self.bump();
                    out.push(c);
                    any = true;
                }
                Some('_') if any && self.peek2().is_some_and(|d| d.is_digit(radix)) => {
                    self.bump();
                }
                _ => return any,
            }
        }
    }

    fn number(&mut self) -> Result<String> {
        let start = self.pos;
        let mut out = String::new();
        let radix = match (self.peek(), self.peek2()) {
            (Some('0'), Some('x' | 'X')) => 16,
            (Some('0'), Some('o' | 'O')) => 8,
            (Some('0'), Some('b' | 'B')) => 2,
            _ => 10,
        };
        if radix != 10 {
            self.bump();
            self.bump();
            if self.digits(radix, &mut out) {
                let prefix = match radix {
                    16 => "0x",
                    8 => "0o",
                    _ => "0b",
                };
                out = format_numeric(&parse_numeric(&format!("{prefix}{out}"))?)?;
                return self.no_junk(start, out);
            }
            return self.junk(start);
        }
        if self.peek() == Some('0') {
            self.bump();
            out.push('0');
        } else {
            self.digits(10, &mut out);
        }
        if self.peek() == Some('.') {
            self.bump();
            if out.is_empty() {
                out.push('0');
            }
            out.push('.');
            if !self.digits(10, &mut out) {
                out.pop();
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            out.push('e');
            if let Some(sign @ ('+' | '-')) = self.peek() {
                self.bump();
                out.push(sign);
            }
            if !self.digits(10, &mut out) {
                return Err(near("invalid numeric literal", self.since(start)));
            }
        }
        self.no_junk(start, out)
    }

    fn no_junk(&mut self, start: usize, out: String) -> Result<String> {
        if self.peek().is_some_and(|c| !is_special(c)) {
            return self.junk(start);
        }
        Ok(out)
    }

    fn junk(&mut self, start: usize) -> Result<String> {
        self.bump();
        // PG's scanner keeps going after flagging junk, so with input left over the parser's own
        // "at end of input" error is the one reported.
        if self.peek().is_some() {
            return Err(syntax("syntax error at end of jsonpath input"));
        }
        Err(near("trailing junk after numeric literal", self.since(start)))
    }
}

fn push_code(out: &mut String, v: u32) -> Result<()> {
    if v == 0 {
        return Err(PgError::new(SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence")
            .with_detail("\\u0000 cannot be converted to text."));
    }
    out.push(char::from_u32(v).ok_or_else(|| syntax("invalid Unicode escape sequence"))?);
    Ok(())
}

pub(super) fn lex(src: &str) -> Result<Vec<Lexed>> {
    let mut c = Cursor { src, pos: 0 };
    let mut out = Vec::new();
    loop {
        while c.peek().is_some_and(|ch| " \t\n\r\x0c".contains(ch)) {
            c.bump();
        }
        let start = c.pos;
        let Some(ch) = c.peek() else {
            out.push(Lexed { tok: Tok::End, text: String::new() });
            return Ok(out);
        };
        if ch == '/' && c.peek2() == Some('*') {
            c.bump();
            c.bump();
            let Some(end) = c.src.get(c.pos..).and_then(|s| s.find("*/")) else {
                return Err(near("unexpected end of comment", ""));
            };
            c.pos += end + 2;
            continue;
        }
        let two = |p: &str| c.src.get(c.pos..).is_some_and(|s| s.starts_with(p));
        let double = ["==", "!=", "<>", "<=", ">=", "&&", "||", "**"].into_iter().find(|p| two(p));
        let single = ["(", ")", "[", "]", "{", "}", ",", ".", "*", "?", ":", "@", "+", "-", "/", "%", "!", "<", ">"]
            .into_iter()
            .find(|p| p.starts_with(ch));
        let tok = if let Some(p) = double {
            c.pos += p.len();
            Tok::Punct(p)
        } else if ch.is_ascii_digit() || (ch == '.' && c.peek2().is_some_and(|d| d.is_ascii_digit())) {
            Tok::Number(c.number()?)
        } else if let Some(p) = single {
            c.pos += 1;
            Tok::Punct(p)
        } else if ch == '"' {
            c.bump();
            Tok::Str(c.quoted()?)
        } else if ch == '$' {
            c.bump();
            if c.peek() == Some('"') {
                c.bump();
                Tok::Variable(c.quoted()?)
            } else {
                let mut name = String::new();
                c.word(&mut name)?;
                if name.is_empty() { Tok::Punct("$") } else { Tok::Variable(name) }
            }
        } else {
            let mut name = String::new();
            c.word(&mut name)?;
            if name.is_empty() {
                c.bump();
                return Err(near("syntax error", c.since(start)));
            }
            // PG's scanner drops a bare word that a comment follows directly (`abc/*c*/`).
            if c.src.get(c.pos..).is_some_and(|rest| rest.starts_with("/*")) {
                continue;
            }
            Tok::Word(name)
        };
        // PG's scanner ends a word on the blank run after it, or on nothing at all (shown as
        // "at end"), and a string on its closing quote; that last match is what
        // "at or near" shows.
        let text = match &tok {
            Tok::Word(_) => {
                let rest = c.src.get(c.pos..).unwrap_or_default();
                let blanks = rest.len() - rest.trim_start_matches([' ', '\t', '\n', '\r']).len();
                rest.get(..blanks).unwrap_or_default()
            }
            Tok::Str(_) => "\"",
            _ => c.since(start),
        };
        out.push(Lexed { tok, text: text.to_string() });
    }
}
