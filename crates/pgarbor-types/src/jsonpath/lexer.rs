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

    /// Consume up to `n` hexadecimal digits: their value and how many there were.
    fn hex(&mut self, n: usize) -> (u32, usize) {
        let (mut v, mut len) = (0, 0);
        while len < n {
            let Some(d) = self.peek().and_then(|c| c.to_digit(16)) else { break };
            self.bump();
            v = v * 16 + d;
            len += 1;
        }
        (v, len)
    }

    /// The code unit after `\u`: `XXXX` or `{X..}`; `None` leaves the cursor after the
    /// longest prefix of one.
    fn code_unit(&mut self) -> Option<u32> {
        if self.peek() != Some('{') {
            let (v, len) = self.hex(4);
            return (len == 4).then_some(v);
        }
        self.bump();
        let (v, len) = self.hex(6);
        if len == 0 || self.peek() != Some('}') {
            return None;
        }
        self.bump();
        Some(v)
    }

    /// A run of adjacent `\u` escapes, the first `\u` already consumed. PG's scanner matches
    /// the whole run at once, so a malformed member is reported with those before it, and
    /// surrogate pairs are matched within it.
    fn unicode(&mut self, start: usize, out: &mut String) -> Result<()> {
        let mut units = Vec::new();
        loop {
            let Some(v) = self.code_unit() else {
                return Err(near("invalid Unicode escape sequence", self.since(start)));
            };
            units.push(v);
            if !self.src.get(self.pos..).is_some_and(|rest| rest.starts_with("\\u")) {
                break;
            }
            self.pos += 2;
        }
        let surrogate = |detail: &str| {
            PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type jsonpath")
                .with_detail(detail.to_string())
        };
        let low_needed = || surrogate("Unicode low surrogate must follow a high surrogate.");
        let mut high = None;
        for unit in units {
            match (unit, high) {
                (0xD800..=0xDBFF, None) => high = Some(unit),
                (0xD800..=0xDBFF, Some(_)) => return Err(surrogate("Unicode high surrogate must not follow a high surrogate.")),
                (0xDC00..=0xDFFF, Some(h)) => {
                    push_code(out, 0x10000 + ((h - 0xD800) << 10) + (unit - 0xDC00))?;
                    high = None;
                }
                (0xDC00..=0xDFFF, None) | (_, Some(_)) => return Err(low_needed()),
                (_, None) => push_code(out, unit)?,
            }
        }
        if high.is_some() {
            return Err(low_needed());
        }
        Ok(())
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
                let (v, len) = self.hex(2);
                if len < 2 {
                    return Err(near("invalid hexadecimal character sequence", self.since(start)));
                }
                push_code(out, v)?;
            }
            'u' => self.unicode(start, out)?,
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

    /// The numeric rules of PG's scanner: the longest match wins, and among equally long ones
    /// the earlier rule. Returns `None` when the bare-word rule is the longest.
    fn number(&mut self) -> Result<Option<String>> {
        let start = self.pos;
        // Where a match starting at `start` with each rule would end.
        let radix = match (self.peek(), self.peek2()) {
            (Some('0'), Some('x' | 'X')) => 16,
            (Some('0'), Some('o' | 'O')) => 8,
            (Some('0'), Some('b' | 'B')) => 2,
            _ => 10,
        };
        let mut digits = String::new();
        let mut radix_end = None;
        if radix != 10 {
            self.bump();
            self.bump();
            if self.digits(radix, &mut digits) {
                radix_end = Some(self.pos);
            }
            self.pos = start;
        }
        let mut out = String::new();
        let integer_end = match self.peek() {
            Some('0') => {
                self.bump();
                out.push('0');
                Some(self.pos)
            }
            _ => self.digits(10, &mut out).then_some(self.pos),
        };
        let mut decimal_end = None;
        if self.peek() == Some('.') {
            self.bump();
            if out.is_empty() {
                out.push('0');
            }
            out.push('.');
            if self.digits(10, &mut out) {
                decimal_end = Some(self.pos);
            } else {
                out.pop();
                decimal_end = integer_end.map(|_| self.pos);
            }
        }
        let base_end = decimal_end.or(integer_end).unwrap_or(start);
        self.pos = base_end;
        let (mut real_end, mut fail_end) = (None, None);
        let mut exponent = String::from("e");
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            let sign = self.peek().filter(|c| matches!(c, '+' | '-'));
            if let Some(sign) = sign {
                self.bump();
                exponent.push(sign);
            }
            let after_sign = self.pos;
            if self.digits(10, &mut exponent) {
                real_end = Some(self.pos);
            } else if sign.is_some() {
                fail_end = Some(after_sign);
            }
        }
        let number_end = real_end.max(radix_end).unwrap_or(base_end);
        // One character that could continue a bare word, directly after a decimal literal.
        let junk_end = [integer_end, decimal_end, real_end]
            .into_iter()
            .flatten()
            .filter_map(|end| {
                let next = self.src.get(end..)?.chars().next().filter(|c| !is_special(*c))?;
                Some(end + next.len_utf8())
            })
            .max();
        let word_end = self.src.get(start..).filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit())).map(|rest| {
            start + rest.find(is_special).unwrap_or(rest.len())
        });
        let longest = [Some(number_end), fail_end, junk_end, word_end].into_iter().flatten().max().unwrap_or(start);
        self.pos = longest;
        if longest == number_end {
            if radix_end == Some(longest) {
                let prefix = match radix {
                    16 => "0x",
                    8 => "0o",
                    _ => "0b",
                };
                return Ok(Some(format_numeric(&parse_numeric(&format!("{prefix}{digits}"))?)?));
            }
            if real_end == Some(longest) {
                out.push_str(&exponent);
            }
            return Ok(Some(out));
        }
        if fail_end == Some(longest) {
            return Err(near("invalid numeric literal", self.since(start)));
        }
        if junk_end == Some(longest) {
            return Err(near("trailing junk after numeric literal", self.since(start)));
        }
        self.pos = start;
        Ok(None)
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
        let numeric = ch.is_ascii_digit() || (ch == '.' && c.peek2().is_some_and(|d| d.is_ascii_digit()));
        let number = if numeric { c.number()? } else { None };
        let tok = if let Some(p) = double {
            c.pos += p.len();
            Tok::Punct(p)
        } else if let Some(n) = number {
            Tok::Number(n)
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
