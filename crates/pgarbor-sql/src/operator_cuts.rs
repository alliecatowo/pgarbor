//! scan.l's rule that a comment opener inside a run of operator characters ends the operator
//! there (`~/*x*/` is `~` and a comment), which sqlparser's tokenizer does not apply. The text is
//! cut before each such opener, and after each operator `&>`, and every piece is tokenized once.

use pgarbor_common::Result;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Span, TokenWithSpan, Tokenizer};

use crate::source::SourceMap;
use crate::syntax_error;

const OPERATOR_CHARS: &[u8] = b"~!@#^&|`?+-*/%<>=";

/// Tokenize `sql`; token locations are those in `sql`.
pub(crate) fn tokenize(sql: &str, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut tokens = Vec::new();
    let mut origin = Location { line: 1, column: 1 };
    let mut start = 0;
    for end in cuts(sql).into_iter().chain([sql.len()]) {
        let piece = &sql[start..end];
        let shift = |l: Location| match l.line {
            0 => l,
            1 => Location { line: origin.line, column: origin.column + l.column - 1 },
            n => Location { line: origin.line + n - 1, column: l.column },
        };
        match Tokenizer::new(&PostgreSqlDialect {}, piece).tokenize_with_location() {
            Ok(part) => tokens.extend(part.into_iter().map(|mut t| {
                t.span = Span::new(shift(t.span.start), shift(t.span.end));
                t
            })),
            Err(e) => return Err(syntax_error::translate_tokenizer_error(&e.message, shift(e.location), src)?),
        }
        for c in piece.chars() {
            if c == '\n' {
                origin = Location { line: origin.line + 1, column: 1 };
            } else {
                origin.column += 1;
            }
        }
        start = end;
    }
    Ok(tokens)
}

/// The byte offsets of the comment openers that directly follow an operator character, and of what follows `&>`,
/// outside literals, quoted names and comments.
fn cuts(sql: &str) -> Vec<usize> {
    let b = sql.as_bytes();
    let mut cuts = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => i = line_end(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = block_comment_end(b, i),
            b'"' | b'\'' => i = quoted_end(b, i, false),
            b'$' => i = dollar_end(b, i),
            c if OPERATOR_CHARS.contains(&c) => {
                let run = i;
                i += 1;
                let mut cut = false;
                while !cut && i < b.len() && OPERATOR_CHARS.contains(&b[i]) {
                    cut = b[i..].starts_with(b"/*") || b[i..].starts_with(b"--");
                    i += usize::from(!cut);
                }
                // The tokenizer makes the character after `&>` part of the operator, whatever it is.
                if cut || &b[run..i] == b"&>" {
                    cuts.push(i);
                }
                // Names sqlparser only knows as the start of a longer operator; the parser joins the
                // tokens of a run again (`parser::spell_operator_runs`).
                if matches!(&b[run..i], b"|&" | b"|>" | b"@-") {
                    let at = cuts.partition_point(|c| *c <= run + 1);
                    cuts.insert(at, run + 1);
                }
            }
            // A word is read whole: `a$$` is a name, and only the word `e` starts an escape string.
            c if is_word_start(c) => {
                let word = i;
                while i < b.len() && (is_word_start(b[i]) || b[i].is_ascii_digit() || b[i] == b'$') {
                    i += 1;
                }
                if b[word..i].eq_ignore_ascii_case(b"e") && b.get(i) == Some(&b'\'') {
                    i = quoted_end(b, i, true);
                }
            }
            _ => i += 1,
        }
    }
    cuts
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || !c.is_ascii()
}

fn line_end(b: &[u8], from: usize) -> usize {
    b[from..].iter().position(|&c| c == b'\n' || c == b'\r').map_or(b.len(), |n| from + n)
}

/// The byte after the (nesting) block comment opened at `from`.
fn block_comment_end(b: &[u8], from: usize) -> usize {
    let (mut i, mut depth) = (from, 0usize);
    while i < b.len() {
        if b[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if b[i..].starts_with(b"*/") {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// The byte after the quoted text opened at `open`; a doubled quote reads as two adjacent ones,
/// which ends at the same place, except in an escape string, where it must not end the escapes.
fn quoted_end(b: &[u8], open: usize, escapes: bool) -> usize {
    let quote = b[open];
    let mut i = open + 1;
    while i < b.len() {
        match b[i] {
            b'\\' if escapes => i += 2,
            c if c == quote && escapes && b.get(i + 1) == Some(&quote) => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

/// The byte after the dollar-quoted text opened at `open`, or after the `$` when it opens none.
fn dollar_end(b: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    if b.get(i).is_some_and(|&c| is_word_start(c)) {
        while i < b.len() && (is_word_start(b[i]) || b[i].is_ascii_digit()) {
            i += 1;
        }
    }
    if b.get(i) != Some(&b'$') {
        return open + 1;
    }
    let tag = &b[open..=i];
    let body = i + 1;
    b[body..].windows(tag.len()).position(|w| w == tag).map_or(b.len(), |n| body + n + tag.len())
}
