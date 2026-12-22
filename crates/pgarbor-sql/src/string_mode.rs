//! Lexer settings that change how string literals are read: `standard_conforming_strings`,
//! `escape_string_warning` and `backslash_quote`.
//!
//! The tokenizer and everything behind it read literals the standard way. When
//! `standard_conforming_strings` is off, a plain literal with backslashes means what the same `E'...'`
//! literal means, so [`apply`] rewrites those literals to escape strings before the text is tokenized and
//! the [`SourceMap`] keeps positions and quoted source text in terms of what the user sent. A literal
//! continued on the next line becomes one literal, followed by the white space that separated its parts, so
//! line numbers do not change.
//!
//! Rules (PostgreSQL's scanner, checked against the oracle):
//! * a backslash in a plain literal is a 22P06 WARNING (once per literal) if `escape_string_warning` is on;
//! * `\'` is a 22P06 ERROR, also in `E'...'`, if `backslash_quote` is off, or is `safe_encoding` and the
//!   client encoding can hide an ASCII byte inside a multibyte character;
//! * `U&'...'` is a 0A000 ERROR if `standard_conforming_strings` is off.
use pgarbor_common::{PgError, Result, Severity, SqlState};

use crate::source::{Mark, SourceMap};

/// `nonstandard_use_of_escape_character`.
const NONSTANDARD_ESCAPE: SqlState = SqlState(*b"22P06");

/// Session settings the scanner depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LexSettings {
    pub standard_conforming_strings: bool,
    pub escape_string_warning: bool,
    /// `\'` is accepted as a quote mark in escape strings.
    pub backslash_quote: bool,
}

impl Default for LexSettings {
    fn default() -> LexSettings {
        LexSettings { standard_conforming_strings: true, escape_string_warning: true, backslash_quote: true }
    }
}

impl LexSettings {
    /// Read the settings through `get`, which returns the current value of a parameter as `SHOW` prints it.
    /// A parameter `get` does not know has its default.
    pub fn read(mut get: impl FnMut(&str) -> Option<String>) -> LexSettings {
        let standard_conforming_strings = get("standard_conforming_strings").as_deref() != Some("off");
        let escape_string_warning = get("escape_string_warning").as_deref() != Some("off");
        let backslash_quote = match get("backslash_quote").as_deref() {
            Some("off") => false,
            Some("on") => true,
            _ => !get("client_encoding").is_some_and(|e| is_client_only_encoding(&e)),
        };
        LexSettings { standard_conforming_strings, escape_string_warning, backslash_quote }
    }

    /// No literal reads differently under these settings than under the defaults.
    pub fn is_standard(&self) -> bool {
        self.standard_conforming_strings && self.backslash_quote
    }
}

/// Encodings that may be used by a client only: a trailing byte of a character can be an ASCII byte.
fn is_client_only_encoding(name: &str) -> bool {
    ["SJIS", "BIG5", "GBK", "UHC", "GB18030", "JOHAB", "SHIFT_JIS_2004"].iter().any(|e| name.eq_ignore_ascii_case(e))
}

/// The source map of `sql` as the standard scanner should read it. Warnings are added to `warnings` in
/// source order, also when the result is an error.
pub fn apply(sql: &str, settings: &LexSettings, warnings: &mut Vec<PgError>) -> Result<SourceMap> {
    if settings.is_standard() {
        return Ok(SourceMap::new(sql));
    }
    let mut scan = Scan { sql, bytes: sql.as_bytes(), settings, warnings, out: String::new(), copied: 0, marks: Vec::new() };
    scan.run()?;
    let src = if scan.marks.is_empty() {
        SourceMap::new(sql)
    } else {
        scan.out.push_str(&sql[scan.copied..]);
        SourceMap::rewritten(&scan.out, sql, scan.marks)
    };
    Ok(src.with_settings(*settings))
}

/// Drop the warnings of literals after a syntax error: the scanner never reached them.
pub(crate) fn keep_scanned(warnings: &mut Vec<PgError>, from: usize, error: &PgError) {
    if let Some(stop) = error.position {
        let mut index = 0;
        warnings.retain(|w| {
            index += 1;
            index <= from || w.position.is_none_or(|p| p <= stop)
        });
    }
}

struct Scan<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    settings: &'a LexSettings,
    warnings: &'a mut Vec<PgError>,
    out: String,
    /// `sql[..copied]` is already in `out`.
    copied: usize,
    marks: Vec<Mark>,
}

/// A scanned literal that starts at its first quote.
struct Literal {
    /// Bodies of the parts, joined.
    body: String,
    has_backslash: bool,
    /// Byte offset after the last quote.
    end: usize,
    /// White space and comments between the parts.
    gaps: String,
    terminated: bool,
}

impl Scan<'_> {
    fn at(&self, i: usize) -> u8 {
        self.bytes.get(i).copied().unwrap_or(0)
    }

    fn position(&self, byte: usize) -> u32 {
        (self.sql[..byte].chars().count() + 1) as u32
    }

    fn run(&mut self) -> Result<()> {
        let mut i = 0;
        while i < self.bytes.len() {
            let c = self.at(i);
            i = match c {
                b'\'' => self.plain(i, i)?,
                b'"' => self.skip_quoted(i, b'"'),
                b'-' if self.at(i + 1) == b'-' => self.line_end(i),
                b'/' if self.at(i + 1) == b'*' => self.skip_comment(i),
                b'$' => self.skip_dollar(i),
                b'0'..=b'9' => self.word_end(i),
                _ if is_ident_start(c) => self.word(i)?,
                _ => i + 1,
            };
        }
        Ok(())
    }

    /// An identifier or keyword, or the prefix of a literal.
    fn word(&mut self, start: usize) -> Result<usize> {
        let next = self.at(start + 1);
        match self.at(start).to_ascii_lowercase() {
            b'e' if next == b'\'' => {
                let lit = self.literal(start, start + 1, false)?;
                Ok(lit.end)
            }
            b'b' | b'x' if next == b'\'' => Ok(self.skip_quoted(start + 1, b'\'')),
            b'n' if next == b'\'' => self.plain(start, start + 1),
            b'u' if next == b'&' && self.at(start + 2) == b'"' => Ok(self.skip_quoted(start + 2, b'"')),
            b'u' if next == b'&' && self.at(start + 2) == b'\'' => {
                if self.settings.standard_conforming_strings {
                    return Ok(self.skip_quoted(start + 2, b'\''));
                }
                Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "unsafe use of string constant with Unicode escapes")
                    .with_detail("String constants with Unicode escapes cannot be used when \"standard_conforming_strings\" is off.")
                    .with_position(self.position(start)))
            }
            _ => Ok(self.word_end(start)),
        }
    }

    fn word_end(&self, mut i: usize) -> usize {
        while i < self.bytes.len() && (is_ident_start(self.at(i)) || self.at(i).is_ascii_digit() || self.at(i) == b'$') {
            i += 1;
        }
        i
    }

    /// A literal without `E`: its first quote is at `quote`, its token (with an `N` prefix) at `start`.
    fn plain(&mut self, start: usize, quote: usize) -> Result<usize> {
        if self.settings.standard_conforming_strings {
            return Ok(self.skip_quoted(quote, b'\''));
        }
        let lit = self.literal(quote, quote, self.settings.escape_string_warning)?;
        if !lit.has_backslash {
            return Ok(lit.end);
        }
        self.out.push_str(&self.sql[self.copied..start]);
        if start < quote {
            // `N'...'` is the keyword NCHAR and a literal.
            self.mark(start);
            self.out.push_str("NCHAR ");
        }
        self.mark(quote);
        self.out.push('E');
        self.mark(quote);
        self.out.push('\'');
        self.out.push_str(&lit.body);
        if lit.terminated {
            self.out.push('\'');
        }
        self.mark(lit.end);
        if !lit.gaps.is_empty() {
            self.out.push_str(&lit.gaps);
            self.mark(lit.end);
        }
        self.copied = lit.end;
        Ok(lit.end)
    }

    /// The end of `out` stands for byte `original` of the submitted text.
    fn mark(&mut self, original: usize) {
        self.marks.push(Mark { byte: self.out.len(), original });
    }

    /// Scan a literal with backslash escapes from its first quote. `token` is where errors point.
    fn literal(&mut self, token: usize, quote: usize, mut warn: bool) -> Result<Literal> {
        let mut lit = Literal { body: String::new(), has_backslash: false, end: 0, gaps: String::new(), terminated: true };
        let mut i = quote + 1;
        let mut from = i;
        loop {
            match self.at(i) {
                _ if i >= self.bytes.len() => {
                    lit.body.push_str(&self.sql[from..]);
                    lit.terminated = false;
                    lit.end = self.bytes.len();
                    return Ok(lit);
                }
                b'\'' if self.at(i + 1) == b'\'' => i += 2,
                b'\'' => {
                    lit.end = i + 1;
                    let Some(next) = self.continuation(i + 1) else {
                        lit.body.push_str(&self.sql[from..i]);
                        return Ok(lit);
                    };
                    lit.body.push_str(&close_escape(&self.sql[from..i]));
                    lit.gaps.push_str(&self.sql[i + 1..next]);
                    i = next + 1;
                    from = i;
                }
                b'\\' => {
                    lit.has_backslash = true;
                    let escaped = self.at(i + 1);
                    if escaped == b'\'' && !self.settings.backslash_quote {
                        return Err(PgError::new(NONSTANDARD_ESCAPE, "unsafe use of \\' in a string literal")
                            .with_hint("Use '' to write quotes in strings. \\' is insecure in client-only encodings.")
                            .with_position(self.position(token)));
                    }
                    if warn {
                        warn = false;
                        let warning = escape_warning(escaped).with_position(self.position(token));
                        self.warnings.push(warning);
                    }
                    // Step over an escaped ASCII character; a multibyte one holds no quote or backslash.
                    i += if escaped.is_ascii() { 2 } else { 1 };
                }
                _ => i += 1,
            }
        }
    }

    /// The quote that continues a literal which ended before `i`: only white space and `--` comments with at
    /// least one newline may stand between.
    fn continuation(&self, mut i: usize) -> Option<usize> {
        let mut newline = false;
        loop {
            match self.at(i) {
                b'\n' | b'\r' => {
                    newline = true;
                    i += 1;
                }
                b' ' | b'\t' | 0x0b | 0x0c => i += 1,
                b'-' if self.at(i + 1) == b'-' => i = self.line_end(i),
                b'\'' if newline => return Some(i),
                _ => return None,
            }
        }
    }

    /// After a quoted token without backslash escapes; a doubled quote reads as two adjacent tokens.
    fn skip_quoted(&self, open: usize, quote: u8) -> usize {
        self.bytes[open + 1..].iter().position(|b| *b == quote).map_or(self.bytes.len(), |n| open + 2 + n)
    }

    fn line_end(&self, i: usize) -> usize {
        self.bytes[i..].iter().position(|b| matches!(b, b'\n' | b'\r')).map_or(self.bytes.len(), |n| i + n)
    }

    fn skip_comment(&self, mut i: usize) -> usize {
        let mut depth = 0usize;
        while i < self.bytes.len() {
            match (self.at(i), self.at(i + 1)) {
                (b'/', b'*') => {
                    depth += 1;
                    i += 2;
                }
                (b'*', b'/') => {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => i += 1,
            }
        }
        self.bytes.len()
    }

    /// `$tag$ ... $tag$`, or just the `$` of a parameter or a stray one.
    fn skip_dollar(&self, start: usize) -> usize {
        let mut i = start + 1;
        while is_ident_start(self.at(i)) || (i > start + 1 && self.at(i).is_ascii_digit()) {
            i += 1;
        }
        if self.at(i) != b'$' {
            return start + 1;
        }
        let tag = &self.sql[start..=i];
        self.sql[i + 1..].find(tag).map_or(self.bytes.len(), |n| i + 1 + n + tag.len())
    }
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn escape_warning(escaped: u8) -> PgError {
    let (message, hint) = match escaped {
        b'\'' => (
            "nonstandard use of \\' in a string literal",
            "Use '' to write quotes in strings, or use the escape string syntax (E'...').",
        ),
        b'\\' => (
            "nonstandard use of \\\\ in a string literal",
            "Use the escape string syntax for backslashes, e.g., E'\\\\'.",
        ),
        _ => (
            "nonstandard use of escape in a string literal",
            "Use the escape string syntax for escapes, e.g., E'\\r\\n'.",
        ),
    };
    PgError::new(NONSTANDARD_ESCAPE, message).with_hint(hint).with_severity(Severity::Warning)
}

/// `body` with a short octal or hexadecimal escape at its end written in full, so that digits of the next
/// part of the literal do not join it.
fn close_escape(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut last = None;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            last = Some(i);
            i += 1;
        }
        i += 1;
    }
    let Some(start) = last else { return body.to_string() };
    let digits = &body[start + 1..];
    if (1..3).contains(&digits.len()) && digits.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return format!("{}\\{digits:0>3}", &body[..start]);
    }
    match digits.strip_prefix('x') {
        Some("") => format!("{}x", &body[..start]),
        Some(hex) if hex.len() == 1 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => format!("{}\\x0{hex}", &body[..start]),
        _ => body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFF: LexSettings = LexSettings { standard_conforming_strings: false, escape_string_warning: true, backslash_quote: true };

    fn rewritten(sql: &str) -> String {
        apply(sql, &OFF, &mut Vec::new()).expect("scans").text().to_string()
    }

    #[test]
    fn plain_literals_with_backslashes_become_escape_strings() {
        assert_eq!(rewritten(r"select 'a\\b\'c', 'd', E'\n'"), r"select E'a\\b\'c', 'd', E'\n'");
        assert_eq!(rewritten(r"select N'a\n', X'1f', ab'\n'"), r"select NCHAR E'a\n', X'1f', abE'\n'");
        assert_eq!(rewritten("select 'a' -- c\n 'b\\'q' x"), "select E'ab\\'q' -- c\n  x");
        assert_eq!(rewritten("select 'a\\1'\n'01'"), "select E'a\\00101'\n");
    }

    #[test]
    fn other_quoting_is_left_alone() {
        for sql in [r#"select "a\", $$'\n'$$, $x$ '\' $x$ -- '\'"#, r"/* '\' /* */ '\n' */ select $1", r"select a$b$'x'"] {
            assert_eq!(rewritten(sql), sql);
        }
    }

    #[test]
    fn positions_and_text_are_the_submitted_ones() {
        let sql = "select 'a\\n', 'b'\n 'c\\n', foo";
        let src = apply(sql, &OFF, &mut Vec::new()).expect("scans");
        let foo = src.text().find("foo").expect("foo");
        assert_eq!(src.pos_of_byte(foo) as usize, sql.find("foo").expect("foo") + 1);
        let second = src.text().find("E'bc").expect("literal");
        assert_eq!(src.pos_of_byte(second), 15);
        assert_eq!(src.submitted(second, second + "E'bc\\n'".len()), "'b'\n 'c\\n'");
        assert_eq!(src.end_pos() as usize, sql.len() + 1);
    }

    #[test]
    fn warnings_and_errors() {
        let mut warnings = Vec::new();
        apply(r"select 'a\\b\'', '\q', E'\\', 'x'", &OFF, &mut warnings).expect("scans");
        let seen: Vec<_> = warnings.iter().map(|w| (w.message.as_str(), w.position)).collect();
        assert_eq!(
            seen,
            [
                (r"nonstandard use of \\ in a string literal", Some(8)),
                ("nonstandard use of escape in a string literal", Some(18)),
            ]
        );
        let err = apply(r"select U&'a'", &OFF, &mut Vec::new()).expect_err("unicode literal");
        assert_eq!((err.sqlstate, err.position), (SqlState::FEATURE_NOT_SUPPORTED, Some(8)));
        let strict = LexSettings { backslash_quote: false, ..LexSettings::default() };
        let err = apply(r"select E'a\'b'", &strict, &mut Vec::new()).expect_err("backslash quote");
        assert_eq!((err.message.as_str(), err.position), (r"unsafe use of \' in a string literal", Some(8)));
        assert!(apply(r"select 'a\', 'b'", &strict, &mut Vec::new()).is_ok());
    }
}
