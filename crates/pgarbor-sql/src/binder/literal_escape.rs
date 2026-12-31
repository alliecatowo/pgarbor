//! Escape-string (`E'..'`) and Unicode-escape-string (`U&'..'`) decoders for [`super`].
use std::borrow::Cow;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::text::encoding::{server_bytes, server_text, unicode_to_server};

use crate::diag;

// ---------------------------------------------------------------------------------------------
// Helpers: escape strings (E'..', scan.l xe* rules and addunicode)
// ---------------------------------------------------------------------------------------------

fn hex_val(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some(u32::from(c - b'0')),
        b'a'..=b'f' => Some(u32::from(c - b'a') + 10),
        b'A'..=b'F' => Some(u32::from(c - b'A') + 10),
        _ => None,
    }
}

/// Exactly `n` hex digits starting at `start`.
fn read_hex(bytes: &[u8], start: usize, n: usize) -> Option<u32> {
    let mut val: u32 = 0;
    for k in 0..n {
        let d = hex_val(*bytes.get(start + k)?)?;
        val = val * 16 + d;
    }
    Some(val)
}

fn is_high_surrogate(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_low_surrogate(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

fn combine_surrogates(high: u32, low: u32) -> u32 {
    0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
}

fn char_of(c: u32) -> Result<char> {
    char::from_u32(c).ok_or_else(|| PgError::syntax("invalid Unicode escape value", None))
}

fn invalid_unicode_escape() -> PgError {
    PgError::new(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape")
        .with_hint("Unicode escapes must be \\uXXXX or \\UXXXXXXXX.")
}

/// The character at byte `i` of `text`.
fn char_at(text: &str, i: usize) -> &str {
    let rest = text.get(i..).unwrap_or_default();
    &rest[..rest.chars().next().map_or(0, char::len_utf8)]
}

fn surrogate_error_near(near: &str) -> PgError {
    PgError::syntax(format!("invalid Unicode surrogate pair at or near \"{near}\""), None)
}

/// Append one code point of an `E'..'` string (`addunicode`): validity first, then the UTF-16
/// surrogate pairing rules.
fn push_e_codepoint(c: u32, encoding: i32, out: &mut Vec<u8>, pending: &mut Option<u32>, near: &str) -> Result<()> {
    if c == 0 || c > 0x10FFFF {
        return Err(PgError::syntax(format!("invalid Unicode escape value at or near \"{near}\""), None));
    }
    if let Some(high) = pending.take() {
        if is_low_surrogate(c) {
            let ch = char_of(combine_surrogates(high, c))?;
            push_character(unicode_to_server(encoding, ch)?, encoding, out);
            return Ok(());
        }
        return Err(surrogate_error_near(near));
    }
    if is_high_surrogate(c) {
        *pending = Some(c);
        return Ok(());
    }
    if is_low_surrogate(c) {
        return Err(surrogate_error_near(near));
    }
    let ch = char_of(c)?;
    push_character(unicode_to_server(encoding, ch)?, encoding, out);
    Ok(())
}

/// Append `ch` as the database stores it.
fn push_character(ch: char, encoding: i32, out: &mut Vec<u8>) {
    out.extend_from_slice(&server_bytes(encoding, ch.encode_utf8(&mut [0; 4])));
}

pub(super) fn decode_e_body(body: &str, encoding: i32) -> std::result::Result<String, (PgError, usize)> {
    // Bytes of the database encoding: `\x` and octal escapes may only form valid text together.
    let mut out: Vec<u8> = Vec::with_capacity(body.len());
    decode_escape_bytes(body, encoding, &mut out)?;
    escaped_text(&out, encoding).map_err(|e| (e, 0))
}

/// The bytes of one quoted fragment of an escape string, appended to `out`. A continued literal is
/// checked as text only once all its fragments are decoded ([`escaped_text`]).
pub(crate) fn decode_escape_bytes(body: &str, encoding: i32, out: &mut Vec<u8>) -> std::result::Result<(), (PgError, usize)> {
    let bytes = body.as_bytes();
    let mut pending: Option<u32> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' {
            let near = char_at(body, i);
            let next = match bytes.get(i + 1) {
                Some(n) => *n,
                None => return Err((PgError::syntax("unterminated quoted string", None), i)),
            };
            if next != b'u' && next != b'U' && pending.is_some() {
                return Err((surrogate_error_near(near), i));
            }
            match next {
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0C);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'0'..=b'7' => {
                    // Up to three octal digits; the value is truncated to one byte like PG's
                    // `unescape_single_char`.
                    let mut val: u32 = 0;
                    let mut j = i + 1;
                    let mut n = 0;
                    while n < 3 && j < bytes.len() && (b'0'..=b'7').contains(&bytes[j]) {
                        val = val * 8 + u32::from(bytes[j] - b'0');
                        j += 1;
                        n += 1;
                    }
                    out.push((val & 0xFF) as u8);
                    i = j;
                }
                b'x' => {
                    // `\x` followed by one or two hex digits; without digits it stands for `x`.
                    let mut val: u32 = 0;
                    let mut j = i + 2;
                    let mut n = 0;
                    while n < 2 && j < bytes.len() {
                        match hex_val(bytes[j]) {
                            Some(d) => {
                                val = val * 16 + d;
                                j += 1;
                                n += 1;
                            }
                            None => break,
                        }
                    }
                    if n == 0 {
                        out.push(b'x');
                        i += 2;
                    } else {
                        out.push((val & 0xFF) as u8);
                        i = j;
                    }
                }
                b'u' | b'U' => {
                    let ndig = if next == b'u' { 4 } else { 8 };
                    let val = match read_hex(bytes, i + 2, ndig) {
                        Some(v) => v,
                        // Between the halves of a pair only a whole escape is read.
                        None if pending.is_some() => return Err((surrogate_error_near(near), i)),
                        None => return Err((invalid_unicode_escape(), i)),
                    };
                    let escape = body.get(i..i + 2 + ndig).unwrap_or(near);
                    push_e_codepoint(val, encoding, out, &mut pending, escape).map_err(|e| (e, i))?;
                    i += 2 + ndig;
                }
                _ => {
                    // Any other character stands for itself (`\\`, `\'`, `\"`, unknown escapes).
                    let ch = match body.get(i + 1..).and_then(|s| s.chars().next()) {
                        Some(ch) => ch,
                        None => return Err((PgError::syntax("unterminated quoted string", None), i)),
                    };
                    push_character(ch, encoding, out);
                    i += 1 + ch.len_utf8();
                }
            }
        } else if c == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
            if pending.is_some() {
                return Err((surrogate_error_near(char_at(body, i)), i));
            }
            out.push(b'\'');
            i += 2;
        } else {
            if pending.is_some() {
                return Err((surrogate_error_near(char_at(body, i)), i));
            }
            let ch = body.get(i..).and_then(|s| s.chars().next()).unwrap_or(char::from(c));
            push_character(ch, encoding, out);
            i += ch.len_utf8();
        }
    }
    if pending.is_some() {
        // The closing quote is what stands where the second half should.
        return Err((surrogate_error_near("'"), body.len()));
    }
    Ok(())
}

/// The string the decoded bytes of a whole literal spell.
pub(crate) fn escaped_text(out: &[u8], encoding: i32) -> Result<String> {
    server_text(encoding, out).map(Cow::into_owned)
}

// ---------------------------------------------------------------------------------------------
// Helpers: Unicode escape strings (U&'..' with the default escape character '\', parser.c
// `str_udeescape`)
// ---------------------------------------------------------------------------------------------

/// Decode a `U&'..'` body. Forms: `\XXXX`, `\+XXXXXX`, the escape character doubled for itself, and
/// `''` (one quote). `escape` is `\` unless the literal names another one with `UESCAPE`.
pub(super) fn decode_u_body(body: &str, escape: char, encoding: i32) -> Result<String> {
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::with_capacity(body.len());
    let mut pending: Option<u32> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == escape {
            if chars.get(i + 1) == Some(&escape) {
                if pending.is_some() {
                    return Err(surrogate_pair_error());
                }
                out.push(escape);
                i += 2;
                continue;
            }
            let plus = chars.get(i + 1) == Some(&'+');
            let (start, ndig) = if plus { (i + 2, 6) } else { (i + 1, 4) };
            let cp = match read_hex_chars(&chars, start, ndig) {
                Some(v) => v,
                None => return Err(invalid_unicode_escape()),
            };
            i = start + ndig;
            if cp == 0 || cp > 0x10FFFF {
                return Err(PgError::syntax("invalid Unicode escape value", None));
            }
            if let Some(high) = pending.take() {
                if !is_low_surrogate(cp) {
                    return Err(surrogate_pair_error());
                }
                out.push(unicode_to_server(encoding, char_of(combine_surrogates(high, cp))?)?);
            } else if is_high_surrogate(cp) {
                pending = Some(cp);
            } else if is_low_surrogate(cp) {
                return Err(surrogate_pair_error());
            } else {
                out.push(unicode_to_server(encoding, char_of(cp)?)?);
            }
        } else if c == '\'' && chars.get(i + 1) == Some(&'\'') {
            if pending.is_some() {
                return Err(surrogate_pair_error());
            }
            out.push('\'');
            i += 2;
        } else {
            if pending.is_some() {
                return Err(surrogate_pair_error());
            }
            out.push(c);
            i += 1;
        }
    }
    if pending.is_some() {
        return Err(surrogate_pair_error());
    }
    Ok(out)
}

/// `read_hex` over decoded characters (a non-hex character anywhere in the run yields `None`).
fn read_hex_chars(chars: &[char], start: usize, n: usize) -> Option<u32> {
    let mut val: u32 = 0;
    for k in 0..n {
        let d = chars.get(start + k)?.to_digit(16)?;
        val = val * 16 + d;
    }
    Some(val)
}

fn surrogate_pair_error() -> PgError {
    PgError::new(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode surrogate pair")
}

/// Decode a `U&'..'` body with position.
pub(super) fn decode_uescape_string(body: &str, encoding: i32, pos: Option<u32>) -> Result<String> {
    decode_u_body(body, '\\', encoding).map_err(|e| diag::with_position(e, pos))
}
