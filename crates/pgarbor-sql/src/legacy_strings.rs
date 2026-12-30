//! Lexing under `standard_conforming_strings = off` (PG `scan.l`, state `xe` for plain literals).
//!
//! The tokenizer only knows standard strings, so backslashes (and the quotes they escape) are
//! masked before tokenizing, one byte for one byte so that every position is unchanged, and the
//! values of the affected literal tokens are then replaced by the escape-decoded text.

use std::collections::HashMap;

use pgarbor_common::{PgError, Result, Severity, SqlState};

use crate::binder::literal::{decode_escape_bytes, escaped_text};
use crate::diag;
use crate::source::SourceMap;

/// The result of scanning a query string.
#[derive(Debug, Default)]
pub(crate) struct Masked {
    /// The query text with the same byte length, safe for a standard-strings tokenizer.
    pub text: String,
    /// Decoded value of each literal that held a backslash, keyed by the byte offset of its token.
    pub values: HashMap<usize, String>,
}

/// Scan `sql`, appending the `escape_string_warning` warnings to `warnings` (also on error, as the
/// lexer has already reported them by then).
pub(crate) fn mask(sql: &str, src: &SourceMap, warn: bool, warnings: &mut Vec<PgError>) -> Result<Masked> {
    let b = sql.as_bytes();
    let mut out = b.to_vec();
    let mut values = HashMap::new();
    let mut state = LiteralMask { warnings, out: &mut out, values: &mut values };
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => i = line_end(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = block_comment_end(b, i),
            b'"' => i = plain_end(b, i),
            b'$' => i = dollar_end(b, i),
            b'\'' => i = literal(sql, src, i, i, warn, &mut state)?,
            c if is_word_start(c) => {
                let start = i;
                while i < b.len() && (is_word_start(b[i]) || b[i].is_ascii_digit() || b[i] == b'$') {
                    i += 1;
                }
                let word = &b[start..i];
                if word.eq_ignore_ascii_case(b"u") && b[i..].starts_with(b"&'") {
                    let e = PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "unsafe use of string constant with Unicode escapes",
                    )
                    .with_detail(
                        "String constants with Unicode escapes cannot be used when \
                         \"standard_conforming_strings\" is off.",
                    );
                    return Err(diag::with_position(e, Some(src.pos_of_byte(start))));
                }
                if b.get(i) != Some(&b'\'') {
                    continue;
                }
                if word.eq_ignore_ascii_case(b"e") {
                    i = escape_string_end(b, i);
                    // Continuations of an `E''` string keep its escape rules.
                    while let Some(next) = continuation(b, i) {
                        i = escape_string_end(b, next);
                        mask_pairs(b, next, i.saturating_sub(1), state.out);
                    }
                } else if word.eq_ignore_ascii_case(b"n") {
                    i = literal(sql, src, start, i, warn, &mut state)?;
                } else if word.eq_ignore_ascii_case(b"b") || word.eq_ignore_ascii_case(b"x") {
                    i = plain_end(b, i);
                }
            }
            _ => i += 1,
        }
    }
    let text = String::from_utf8(out).map_err(|_| PgError::internal("masked query text is not UTF-8"))?;
    Ok(Masked { text, values })
}

/// `backslash_quote = off` (PG `scan.l`, `xequote`): `\'` is refused in an escape string, and in a
/// plain literal when standard strings are off. The error points at the literal.
pub(crate) fn forbid_backslash_quote(sql: &str, src: &SourceMap, standard_strings: bool) -> Result<()> {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => i = line_end(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = block_comment_end(b, i),
            b'"' => i = plain_end(b, i),
            b'$' => i = dollar_end(b, i),
            b'\'' if standard_strings => i = plain_end(b, i),
            b'\'' => i = checked_escape_end(b, src, i, i)?,
            c if is_word_start(c) => {
                let start = i;
                while i < b.len() && (is_word_start(b[i]) || b[i].is_ascii_digit() || b[i] == b'$') {
                    i += 1;
                }
                if b.get(i) == Some(&b'\'') && b[start..i].eq_ignore_ascii_case(b"e") {
                    i = checked_escape_end(b, src, start, i)?;
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

/// [`escape_string_end`] that refuses `\'`, in the literal and in its continuations, which keep its
/// escape rules; `start` is where the literal's token begins.
fn checked_escape_end(b: &[u8], src: &SourceMap, start: usize, mut open: usize) -> Result<usize> {
    loop {
        let end = escape_string_end(b, open);
        let mut i = open + 1;
        while i < end {
            match b[i] {
                b'\\' if b.get(i + 1) == Some(&b'\'') => {
                    let e = PgError::new(SqlState(*b"22P06"), "unsafe use of \\' in a string literal")
                        .with_hint(
                            "Use '' to write quotes in strings. \\' is insecure in client-only encodings.",
                        );
                    return Err(diag::with_position(e, Some(src.pos_of_byte(start))));
                }
                b'\\' => i += 2,
                _ => i += 1,
            }
        }
        match continuation(b, end) {
            Some(next) => open = next,
            None => return Ok(end),
        }
    }
}

struct LiteralMask<'a> {
    warnings: &'a mut Vec<PgError>,
    out: &'a mut [u8],
    values: &'a mut HashMap<usize, String>,
}

/// One plain literal whose opening quote is at `quote`, with its continuations. Returns the byte
/// after it.
fn literal(
    sql: &str,
    src: &SourceMap,
    token: usize,
    quote: usize,
    warn: bool,
    state: &mut LiteralMask<'_>,
) -> Result<usize> {
    let mut first = true;
    let b = sql.as_bytes();
    let position = src.pos_of_byte(quote);
    let (mut quote, mut token) = (quote, token);
    // The value belongs to the continued literal as a whole: one character may be split between
    // fragments. The first fragment's token takes it and the others are left empty.
    let mut bytes = Vec::new();
    let mut tokens = Vec::new();
    let mut escaped = false;
    loop {
        let end = escape_string_end(b, quote);
        let closed = end > quote + 1 && b[end - 1] == b'\'';
        let body_end = if closed { end - 1 } else { end };
        let body = &sql[quote + 1..body_end];
        if let Some(slash) = body.find('\\') {
            if warn && first {
                state.warnings.push(warning(body.as_bytes().get(slash + 1).copied(), position));
                first = false;
            }
            mask_pairs(b, quote, body_end, state.out);
        }
        if closed {
            tokens.push(token);
            escaped |= body.contains('\\');
            decode_escape_bytes(body, src.encoding(), &mut bytes)
                .map_err(|(e, at)| diag::with_position(e, Some(src.pos_of_byte(quote + 1 + at))))?;
        }
        match continuation(b, end) {
            Some(next) if closed => (quote, token) = (next, next),
            _ => {
                if escaped {
                    let mut value = escaped_text(&std::mem::take(&mut bytes), src.encoding())?;
                    for token in tokens {
                        state.values.insert(token, std::mem::take(&mut value));
                    }
                }
                return Ok(end);
            }
        }
    }
}

/// Mask the escape pairs of the literal body between `open` and `end`, so an escaped backslash
/// never takes the closing quote with it.
fn mask_pairs(b: &[u8], open: usize, end: usize, out: &mut [u8]) {
    let mut k = open + 1;
    while k < end {
        if b[k] != b'\\' {
            k += 1;
            continue;
        }
        out[k] = b'a';
        if matches!(b.get(k + 1), Some(b'\'' | b'\\')) {
            out[k + 1] = b'a';
            k += 1;
        }
        k += 1;
    }
}

/// The text to tokenize under standard strings. The tokenizer decodes the escapes of `E''` and `U&''`
/// strings itself and fails on the ones it does not take, with errors of its own; it also reads a
/// continuation of an `E''` string as a plain literal. So the escapes are masked: the values and the
/// errors come from the source.
pub(crate) fn mask_escapes(sql: &str) -> Option<String> {
    let b = sql.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => i = line_end(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = block_comment_end(b, i),
            b'"' | b'\'' => i = plain_end(b, i),
            b'$' => i = dollar_end(b, i),
            c if is_word_start(c) => {
                let start = i;
                while i < b.len() && (is_word_start(b[i]) || b[i].is_ascii_digit() || b[i] == b'$') {
                    i += 1;
                }
                let word = &b[start..i];
                if word.eq_ignore_ascii_case(b"e") && b.get(i) == Some(&b'\'') {
                    let quote = i;
                    i = escape_string_end(b, i);
                    mask_pairs(b, quote, i.saturating_sub(1), &mut out);
                    while let Some(next) = continuation(b, i) {
                        i = escape_string_end(b, next);
                        mask_pairs(b, next, i.saturating_sub(1), &mut out);
                    }
                } else if word.eq_ignore_ascii_case(b"u") && b.get(i..i + 2) == Some(b"&'") {
                    // A backslash never takes the quote of a `U&''` string with it.
                    let mut open = i + 1;
                    loop {
                        i = plain_end(b, open);
                        for k in open..i {
                            if b[k] == b'\\' {
                                out[k] = b'a';
                            }
                        }
                        match continuation(b, i) {
                            Some(next) => open = next,
                            None => break,
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    (out != b).then(|| String::from_utf8(out).ok()).flatten()
}

/// The `escape_string_warning` warnings of one plain `'...'` literal (PG `check_string_escape_warning`), as a
/// PL/pgSQL body's lexer raises them: each is raised at the literal's start. Positions are not set.
pub(crate) fn plain_literal_warnings(literal: &str) -> Vec<PgError> {
    let mut warnings = Vec::new();
    // A literal that is not a plain one is not scanned here: the caller passes token text only.
    if literal.starts_with('\'') {
        let _ = mask(literal, &SourceMap::new(literal), true, &mut warnings);
    }
    warnings.into_iter().map(|mut w| {
        w.position = None;
        w
    }).collect()
}

fn warning(escaped: Option<u8>, position: u32) -> PgError {
    let (message, hint) = match escaped {
        Some(b'\'') => (
            "nonstandard use of \\' in a string literal",
            "Use '' to write quotes in strings, or use the escape string syntax (E'...').",
        ),
        Some(b'\\') => (
            "nonstandard use of \\\\ in a string literal",
            "Use the escape string syntax for backslashes, e.g., E'\\\\'.",
        ),
        _ => (
            "nonstandard use of escape in a string literal",
            "Use the escape string syntax for escapes, e.g., E'\\r\\n'.",
        ),
    };
    let mut e = PgError::notice(message).with_hint(hint).with_severity(Severity::Warning);
    e.sqlstate = SqlState(*b"22P06");
    diag::with_position(e, Some(position))
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || !c.is_ascii()
}

fn line_end(b: &[u8], from: usize) -> usize {
    b[from..].iter().position(|&c| c == b'\n' || c == b'\r').map_or(b.len(), |n| from + n)
}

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
    i
}

/// The byte after the quoted text opened at `open`, without backslash escapes (a doubled quote
/// reads as two adjacent strings, which ends at the same place).
fn plain_end(b: &[u8], open: usize) -> usize {
    b[open + 1..].iter().position(|&c| c == b[open]).map_or(b.len(), |n| open + n + 2)
}

/// The byte after the escape string whose opening quote is at `open`.
pub(crate) fn escape_string_end(b: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'\'' if b.get(i + 1) == Some(&b'\'') => i += 2,
            b'\'' => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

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

/// The quote that continues a literal ending before `from`: whitespace and `--` comments holding
/// at least one newline, then `'`.
pub(crate) fn continuation(b: &[u8], from: usize) -> Option<usize> {
    let (mut i, mut newline) = (from, false);
    while i < b.len() {
        match b[i] {
            b'\n' | b'\r' => newline = true,
            b' ' | b'\t' | 0x0b | 0x0c => {}
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = line_end(b, i);
                continue;
            }
            b'\'' => return newline.then_some(i),
            _ => return None,
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(sql: &str) -> (Masked, Vec<PgError>) {
        let mut warnings = Vec::new();
        let masked = mask(sql, &SourceMap::new(sql), true, &mut warnings).expect(sql);
        (masked, warnings)
    }

    #[test]
    fn backslashes_escape_in_plain_literals_only() {
        let sql = r#"select 'it\'s', E'a\'', $$\'$$, "a\", '\n' -- '\"#;
        let (masked, warnings) = run(sql);
        assert_eq!(masked.text.len(), sql.len());
        let mut values: Vec<_> = masked.values.values().cloned().collect();
        values.sort();
        assert_eq!(values, ["\n", "it's"]);
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0].message, "nonstandard use of \\' in a string literal");
        assert_eq!(warnings[0].position, Some(8));
    }
}
