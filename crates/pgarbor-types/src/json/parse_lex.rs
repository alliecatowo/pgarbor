//! JSON lexer/scanner (`jsonapi.c` `json_lex` and friends), split from `parse.rs`.
use super::not_in_encoding;
use crate::text::encoding::unicode_to_server;
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// Errors (lexer)
// ---------------------------------------------------------------------------------------------

fn syntax_error(detail: String) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type json").with_detail(detail)
}

fn untranslatable_error() -> PgError {
    PgError::new(SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence")
        .with_detail("\\u0000 cannot be converted to text.")
}

fn escape_format_error() -> PgError {
    syntax_error("\"\\u\" must be followed by four hexadecimal digits.".to_string())
}

fn high_surrogate_error() -> PgError {
    syntax_error("Unicode high surrogate must not follow a high surrogate.".to_string())
}

fn low_surrogate_error() -> PgError {
    syntax_error("Unicode low surrogate must follow a high surrogate.".to_string())
}

// ---------------------------------------------------------------------------------------------
// Lexer (jsonapi.c json_lex and friends)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    ObjStart,
    ObjEnd,
    ArrStart,
    ArrEnd,
    Comma,
    Colon,
    Str,
    Num,
    True,
    False,
    Null,
    End,
}

#[derive(Debug)]
pub(super) struct Token {
    pub(super) kind: Kind,
    /// Byte offsets into the input (`start` is meaningless for `End`).
    pub(super) start: usize,
    pub(super) end: usize,
    /// Decoded contents of a `Str` token when decoding is enabled; empty otherwise.
    pub(super) text: String,
}

/// Parser context for `report_parse_error` (jsonapi.c `JsonParseContext`).
#[derive(Clone, Copy)]
pub(super) enum Ctx {
    Value,
    String,
    ArrayNext,
    ObjectStart,
    ObjectLabel,
    ObjectNext,
    End,
}

/// `JSON_ALPHANUMERIC_CHAR`: letters, digits, `_`, and any high-bit byte.
fn is_alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

fn hex_value(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a') as u32 + 10),
        b'A'..=b'F' => Some((c - b'A') as u32 + 10),
        _ => None,
    }
}

pub(super) struct Scanner<'a> {
    /// Of the database.
    encoding: i32,
    src: &'a str,
    pos: usize,
    decode: bool,
    pub(super) cur: Token,
}

impl<'a> Scanner<'a> {
    pub(super) fn new(encoding: i32, src: &'a str, decode: bool) -> Result<Scanner<'a>> {
        let mut sc = Scanner {
            encoding,
            src,
            pos: 0,
            decode,
            cur: Token { kind: Kind::End, start: src.len(), end: src.len(), text: String::new() },
        };
        sc.cur = sc.lex()?;
        Ok(sc)
    }

    /// Slice of the input, or "" if the offsets are not valid (never panics on user data).
    pub(super) fn slice(&self, start: usize, end: usize) -> &'a str {
        let src: &'a str = self.src;
        src.get(start..end).unwrap_or("")
    }

    pub(super) fn advance(&mut self) -> Result<()> {
        self.cur = self.lex()?;
        Ok(())
    }

    pub(super) fn expect(&mut self, kind: Kind, ctx: Ctx) -> Result<()> {
        if self.cur.kind == kind { self.advance() } else { Err(self.report(ctx)) }
    }

    /// `report_parse_error` + `json_errdetail`: the error for an unexpected current token.
    pub(super) fn report(&self, ctx: Ctx) -> PgError {
        if self.cur.kind == Kind::End {
            let end = self.src.len();
            return self.context(syntax_error("The input string ended unexpectedly.".to_string()), end, false);
        }
        let t = self.slice(self.cur.start, self.cur.end);
        let detail = match ctx {
            Ctx::Value => format!("Expected JSON value, but found \"{t}\"."),
            Ctx::String => format!("Expected string, but found \"{t}\"."),
            Ctx::ArrayNext => format!("Expected \",\" or \"]\", but found \"{t}\"."),
            Ctx::ObjectStart => format!("Expected string or \"}}\", but found \"{t}\"."),
            Ctx::ObjectLabel => format!("Expected \":\", but found \"{t}\"."),
            Ctx::ObjectNext => format!("Expected \",\" or \"}}\", but found \"{t}\"."),
            Ctx::End => format!("Expected end of input, but found \"{t}\"."),
        };
        self.context(syntax_error(detail), self.cur.end, true)
    }

    /// PG `report_json_context`: the offending line up to `end` (the end of the bad token), cut to
    /// less than 50 bytes. `more` appends "..." when input follows on the same line.
    fn context(&self, err: PgError, end: usize, more: bool) -> PgError {
        let upto = self.src.get(..end).unwrap_or(self.src);
        let line = 1 + upto.bytes().filter(|&c| c == b'\n').count();
        let line_start = upto.rfind('\n').map_or(0, |i| i + 1);
        let mut start = line_start;
        while upto.len() - start >= 50 {
            start += upto.get(start..).and_then(|t| t.chars().next()).map_or(1, char::len_utf8);
        }
        if start - line_start <= 3 {
            start = line_start;
        }
        let prefix = if start > line_start { "..." } else { "" };
        let rest = self.src.as_bytes().get(upto.len());
        let suffix = if more && !matches!(rest, None | Some(b'\n' | b'\r')) { "..." } else { "" };
        err.with_context_line(format!("JSON data, line {line}: {prefix}{}{suffix}", self.slice(start, upto.len())))
    }

    /// End offset of the character starting at `s`.
    fn char_end(&self, s: usize) -> usize {
        s + self.src.get(s..).and_then(|t| t.chars().next()).map_or(1, char::len_utf8)
    }

    /// Consume a `Str` token that is the current token, then the `:` after it.
    pub(super) fn take_key(&mut self) -> Result<String> {
        let key = std::mem::take(&mut self.cur.text);
        self.advance()?;
        self.expect(Kind::Colon, Ctx::ObjectLabel)?;
        Ok(key)
    }

    fn invalid_token(&self, start: usize, end: usize) -> PgError {
        let err = syntax_error(format!("Token \"{}\" is invalid.", self.slice(start, end)));
        self.context(err, end, true)
    }

    fn escape_invalid(&self, s: usize) -> PgError {
        // The escaped character, whole (it may be multi-byte).
        let len = self.src.get(s..).and_then(|t| t.chars().next()).map_or(1, |c| c.len_utf8());
        let err = syntax_error(format!("Escape sequence \"\\{}\" is invalid.", self.slice(s, s + len)));
        self.context(err, s + len, true)
    }

    /// Lex the next token starting at `self.pos` (json_lex).
    fn lex(&mut self) -> Result<Token> {
        let src = self.src;
        let b = src.as_bytes();
        let n = b.len();
        let mut s = self.pos;
        while s < n && matches!(b[s], b' ' | b'\t' | b'\n' | b'\r') {
            s += 1;
        }
        if s >= n {
            self.pos = n;
            return Ok(Token { kind: Kind::End, start: n, end: n, text: String::new() });
        }
        let punct = match b[s] {
            b'{' => Some(Kind::ObjStart),
            b'}' => Some(Kind::ObjEnd),
            b'[' => Some(Kind::ArrStart),
            b']' => Some(Kind::ArrEnd),
            b',' => Some(Kind::Comma),
            b':' => Some(Kind::Colon),
            _ => None,
        };
        if let Some(kind) = punct {
            self.pos = s + 1;
            return Ok(Token { kind, start: s, end: s + 1, text: String::new() });
        }
        match b[s] {
            b'"' => {
                let (end, text) = self.lex_string(s)?;
                self.pos = end;
                Ok(Token { kind: Kind::Str, start: s, end, text })
            }
            b'-' => self.lex_number(s, s + 1),
            b'0'..=b'9' => self.lex_number(s, s),
            c if is_alnum(c) => {
                let mut p = s;
                while p < n && is_alnum(b[p]) {
                    p += 1;
                }
                let word = &b[s..p];
                let kind = if word == b"true" {
                    Kind::True
                } else if word == b"false" {
                    Kind::False
                } else if word == b"null" {
                    Kind::Null
                } else {
                    return Err(self.invalid_token(s, p));
                };
                self.pos = p;
                Ok(Token { kind, start: s, end: p, text: String::new() })
            }
            _ => Err(self.invalid_token(s, s + 1)),
        }
    }

    /// json_lex_number. `start` is the token start (may be a `-`); `first` is the first digit position.
    fn lex_number(&mut self, start: usize, first: usize) -> Result<Token> {
        let src = self.src;
        let b = src.as_bytes();
        let n = b.len();
        let mut s = first;
        let mut error = false;
        // Part 2: integer part.
        if s < n && b[s] == b'0' {
            s += 1;
        } else if s < n && (b'1'..=b'9').contains(&b[s]) {
            s += 1;
            while s < n && b[s].is_ascii_digit() {
                s += 1;
            }
        } else {
            error = true;
        }
        // Part 3: optional fraction.
        if s < n && b[s] == b'.' {
            s += 1;
            if s >= n || !b[s].is_ascii_digit() {
                error = true;
            } else {
                s += 1;
                while s < n && b[s].is_ascii_digit() {
                    s += 1;
                }
            }
        }
        // Part 4: optional exponent.
        if s < n && (b[s] == b'e' || b[s] == b'E') {
            s += 1;
            if s < n && (b[s] == b'+' || b[s] == b'-') {
                s += 1;
            }
            if s >= n || !b[s].is_ascii_digit() {
                error = true;
            } else {
                s += 1;
                while s < n && b[s].is_ascii_digit() {
                    s += 1;
                }
            }
        }
        // Trailing alphanumeric junk is part of the bad token.
        while s < n && is_alnum(b[s]) {
            s += 1;
            error = true;
        }
        self.pos = s;
        if error {
            return Err(self.invalid_token(start, s));
        }
        Ok(Token { kind: Kind::Num, start, end: s, text: String::new() })
    }

    /// json_lex_string. `start` is the opening quote. Returns (end offset after closing quote, decoded text).
    fn lex_string(&self, start: usize) -> Result<(usize, String)> {
        let src = self.src;
        let b = src.as_bytes();
        let n = b.len();
        let decode = self.decode;
        let mut out = String::new();
        // Pending high surrogate (decode mode only).
        let mut hi: Option<u32> = None;
        let mut s = start + 1;
        loop {
            if s >= n {
                return Err(self.invalid_token(start, n));
            }
            let c = b[s];
            if c == b'"' {
                if hi.is_some() {
                    return Err(self.context(low_surrogate_error(), s + 1, true));
                }
                return Ok((s + 1, out));
            }
            if c == b'\\' {
                s += 1;
                if s >= n {
                    return Err(self.invalid_token(start, n));
                }
                let e = b[s];
                if e == b'u' {
                    let mut ch: u32 = 0;
                    for _ in 0..4 {
                        s += 1;
                        if s >= n {
                            return Err(self.invalid_token(start, n));
                        }
                        match hex_value(b[s]) {
                            Some(d) => ch = ch * 16 + d,
                            None => return Err(self.context(escape_format_error(), self.char_end(s), true)),
                        }
                    }
                    if decode {
                        if (0xD800..=0xDBFF).contains(&ch) {
                            if hi.is_some() {
                                return Err(self.context(high_surrogate_error(), s + 1, true));
                            }
                            hi = Some(ch);
                            s += 1;
                            continue;
                        }
                        if (0xDC00..=0xDFFF).contains(&ch) {
                            match hi.take() {
                                Some(h) => ch = 0x10000 + ((h - 0xD800) << 10) + (ch - 0xDC00),
                                None => return Err(self.context(low_surrogate_error(), s + 1, true)),
                            }
                        }
                        if hi.is_some() {
                            return Err(self.context(low_surrogate_error(), s + 1, true));
                        }
                        if ch == 0 {
                            return Err(self.context(untranslatable_error(), s + 1, true));
                        }
                        match char::from_u32(ch) {
                            Some(chr) if unicode_to_server(self.encoding, chr).is_ok() => out.push(chr),
                            Some(_) => return Err(self.context(not_in_encoding(self.encoding), s + 1, true)),
                            None => return Err(self.context(low_surrogate_error(), s + 1, true)),
                        }
                    }
                } else {
                    if decode {
                        if hi.is_some() {
                            return Err(self.context(low_surrogate_error(), self.char_end(s), true));
                        }
                        let chr = match e {
                            b'"' => '"',
                            b'\\' => '\\',
                            b'/' => '/',
                            b'b' => '\u{08}',
                            b'f' => '\u{0C}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            _ => return Err(self.escape_invalid(s)),
                        };
                        out.push(chr);
                    } else if !matches!(e, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') {
                        return Err(self.escape_invalid(s));
                    }
                }
                s += 1;
            } else {
                // A run of ordinary characters up to the next quote or backslash.
                if hi.is_some() {
                    return Err(self.context(low_surrogate_error(), self.char_end(s), true));
                }
                let mut p = s;
                while p < n && b[p] != b'"' && b[p] != b'\\' {
                    if b[p] <= 31 {
                        let err = syntax_error(format!("Character with value 0x{:02x} must be escaped.", b[p]));
                        return Err(self.context(err, p, true));
                    }
                    p += 1;
                }
                if decode {
                    out.push_str(self.slice(s, p));
                }
                s = p;
            }
        }
    }
}
