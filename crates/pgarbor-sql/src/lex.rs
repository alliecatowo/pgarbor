//! Lossless-enough token spans for editors (shell highlighting and completion), produced by the
//! same tokenizer and dialect the parser uses. Unterminated input is not an error here.

use std::ops::Range;

use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, Tokenizer, Whitespace};

/// Coarse class of one token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexKind {
    /// Unquoted word: keyword or identifier (the caller decides which).
    Word,
    QuotedIdent,
    /// Any string literal, including an unterminated one.
    String,
    Number,
    /// Comment, including an unterminated block comment.
    Comment,
    Punct,
}

/// Byte spans of the non-whitespace tokens of `text`, in order.
pub fn lex_spans(text: &str) -> Vec<(Range<usize>, LexKind)> {
    let mut tokens = Vec::with_capacity((text.len() / 4).min(1024));
    let failed = Tokenizer::new(&PostgreSqlDialect {}, text)
        .tokenize_with_location_into_buf(&mut tokens)
        .is_err();
    let mut offsets = Offsets::new(text);
    let mut spans = Vec::with_capacity(tokens.len());
    let mut end = 0;
    for token in &tokens {
        let start = offsets.byte(token.span.start).max(end);
        end = offsets.byte(token.span.end).max(start);
        let kind = match &token.token {
            Token::EOF => continue,
            Token::Whitespace(Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_)) => LexKind::Comment,
            Token::Whitespace(_) => continue,
            Token::Word(word) if word.quote_style.is_some() => LexKind::QuotedIdent,
            Token::Word(_) => LexKind::Word,
            Token::Number(..) => LexKind::Number,
            Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::SingleQuotedByteStringLiteral(_) => LexKind::String,
            _ => LexKind::Punct,
        };
        spans.push((start..end, kind));
    }
    if failed {
        let rest = text.get(end..).unwrap_or("");
        let start = end + (rest.len() - rest.trim_start().len());
        let rest = rest.trim_start();
        if !rest.is_empty() {
            let kind = if rest.starts_with("/*") {
                LexKind::Comment
            } else if rest.starts_with('"') {
                LexKind::QuotedIdent
            } else {
                LexKind::String
            };
            spans.push((start..text.len(), kind));
        }
    }
    spans
}

/// Forward-only conversion from the tokenizer's 1-based line/column (in chars) to byte offsets.
struct Offsets<'a> {
    text: &'a str,
    is_ascii: bool,
    byte: usize,
    line: u64,
    column: u64,
}

impl<'a> Offsets<'a> {
    fn new(text: &'a str) -> Self {
        Offsets { text, is_ascii: text.is_ascii(), byte: 0, line: 1, column: 1 }
    }

    fn byte(&mut self, at: Location) -> usize {
        if self.is_ascii {
            let bytes = self.text.as_bytes();
            while (self.line, self.column) < (at.line, at.column) {
                let Some(&b) = bytes.get(self.byte) else { break };
                self.byte += 1;
                if b == b'\n' {
                    self.line += 1;
                    self.column = 1;
                } else {
                    self.column += 1;
                }
            }
            return self.byte;
        }
        while (self.line, self.column) < (at.line, at.column) {
            let Some(ch) = self.text.get(self.byte..).and_then(|rest| rest.chars().next()) else { break };
            self.byte += ch.len_utf8();
            if ch == '\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
        }
        self.byte
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_cover_multibyte_and_unterminated_input() {
        let text = "select 'é', 1 -- c\n'open";
        let got: Vec<_> = lex_spans(text).into_iter().map(|(r, k)| (&text[r], k)).collect();
        assert_eq!(got.first(), Some(&("select", LexKind::Word)));
        assert!(got.contains(&("'é'", LexKind::String)));
        assert_eq!(got.last(), Some(&("'open", LexKind::String)));
    }
}
