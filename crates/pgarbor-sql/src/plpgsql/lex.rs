//! Tokenizer for PL/pgSQL bodies (PG `pl_scanner.c` on top of the core SQL scanner `scan.l`).
//! Only token boundaries matter: SQL fragments are passed on as source text.
use pgarbor_common::{PgError, Result, SqlState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokKind {
    /// Unquoted word (`text` = folded to lower case).
    Word,
    /// `"Quoted"` identifier (`text` = unquoted, case kept).
    QuotedIdent,
    /// String constant of any form (`text` = decoded value for plain/E/dollar strings).
    Str,
    Number,
    /// `$n`.
    Param,
    /// Operator or punctuation: `;` `,` `(` `)` `[` `]` `.` `..` `:=` `::` `=` `<<` `>>` and operator runs.
    Op,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tok {
    pub kind: TokKind,
    pub text: String,
    /// Byte range in the body.
    pub start: usize,
    pub end: usize,
    /// 1-based line number of `start`.
    pub line: u32,
}

impl Tok {
    pub fn is_word(&self, w: &str) -> bool {
        self.kind == TokKind::Word && self.text == w
    }
    pub fn is_op(&self, op: &str) -> bool {
        self.kind == TokKind::Op && self.text == op
    }
    /// A word or quoted identifier.
    pub fn is_ident(&self) -> bool {
        matches!(self.kind, TokKind::Word | TokKind::QuotedIdent)
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (c as u32) >= 0x80
}

fn is_ident_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || (c as u32) >= 0x80
}

const OP_CHARS: &str = "~!@#^&|`?+-*/%<>=";

/// Syntax error at byte `at` of the body (position resolved by the caller).
pub fn lex_error(msg: &str, at: usize) -> PgError {
    let mut e = PgError::new(SqlState::SYNTAX_ERROR, msg.to_string());
    // Temporarily carry the byte offset; `parse` converts it to a character position.
    e.internal_position = Some(at as u32);
    e
}

/// Tokenize `src` (comments and whitespace dropped): the tokens before the first bad one, and the error of
/// that one with its byte offset.
pub fn tokenize(src: &str) -> (Vec<Tok>, Option<(PgError, usize)>) {
    tokenize_with(src, true)
}

/// [`tokenize`] under `standard_conforming_strings` as given: when it is off, a plain `'...'` string
/// decodes backslash escapes, as PG's lexer does for the body of a routine.
pub fn tokenize_with(src: &str, standard_strings: bool) -> (Vec<Tok>, Option<(PgError, usize)>) {
    let mut out = Vec::new();
    let error = scan(src, &mut out, standard_strings).err().map(|mut e| {
        let at = e.internal_position.take().map_or(0, |p| p as usize);
        e.message = format!("{} at or near \"{}\"", e.message, src.get(at..).unwrap_or(""));
        (e, at)
    });
    (out, error)
}

fn scan(src: &str, out: &mut Vec<Tok>, standard_strings: bool) -> Result<()> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line: u32 = 1;
    let n = bytes.len();
    let count_lines = |s: &str| s.bytes().filter(|b| *b == b'\n').count() as u32;
    while i < n {
        let c = bytes[i];
        if c == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // -- comment
        if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // /* nested comment */
        if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            let mut depth = 0;
            loop {
                if i >= n {
                    return Err(lex_error("unterminated /* comment", start));
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        let start_line = line;
        let ch = src[i..].chars().next().unwrap_or(' ');
        // String prefixes: E'..', B'..', X'..', N'..', U&'..'
        let lower = c.to_ascii_lowercase();
        if (lower == b'e' || lower == b'b' || lower == b'x' || lower == b'n') && bytes.get(i + 1) == Some(&b'\'') {
            let (val, end) = if lower == b'e' {
                read_escape_quoted(src, i + 1).map_err(|e| lex_error(&e.message, start))?
            } else {
                read_quoted(src, i + 1, false).map_err(|e| lex_error(&e.message, start))?
            };
            line += count_lines(&src[i..end]);
            out.push(Tok { kind: TokKind::Str, text: val, start, end, line: start_line });
            i = end;
            continue;
        }
        if lower == b'u' && bytes.get(i + 1) == Some(&b'&') && bytes.get(i + 2) == Some(&b'\'') {
            let (raw_val, after_quote) = read_quoted(src, i + 2, false).map_err(|e| lex_error(&e.message, start))?;
            let (escape, end) = read_optional_uescape(src, after_quote, start)?;
            let val = decode_unicode_escapes(&raw_val, escape, start)?;
            line += count_lines(&src[i..end]);
            out.push(Tok { kind: TokKind::Str, text: val, start, end, line: start_line });
            i = end;
            continue;
        }
        if lower == b'u' && bytes.get(i + 1) == Some(&b'&') && bytes.get(i + 2) == Some(&b'"') {
            let (raw_val, after_quote) = read_quoted_ident(src, i + 2).map_err(|e| lex_error(&e.message, start))?;
            let (escape, end) = read_optional_uescape(src, after_quote, start)?;
            let val = decode_unicode_escapes(&raw_val, escape, start)?;
            line += count_lines(&src[i..end]);
            out.push(Tok { kind: TokKind::QuotedIdent, text: val, start, end, line: start_line });
            i = end;
            continue;
        }
        if c == b'\'' {
            let read = if standard_strings { read_quoted(src, i, false) } else { read_escape_quoted(src, i) };
            let (val, end) = read.map_err(|e| lex_error(&e.message, start))?;
            line += count_lines(&src[i..end]);
            out.push(Tok { kind: TokKind::Str, text: val, start, end, line: start_line });
            i = end;
            continue;
        }
        if c == b'"' {
            let (val, end) = read_quoted_ident(src, i).map_err(|e| lex_error(&e.message, start))?;
            line += count_lines(&src[i..end]);
            out.push(Tok { kind: TokKind::QuotedIdent, text: val, start, end, line: start_line });
            i = end;
            continue;
        }
        if c == b'$' {
            // $n parameter
            let mut j = i + 1;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                out.push(Tok { kind: TokKind::Param, text: src[i..j].to_string(), start, end: j, line: start_line });
                i = j;
                continue;
            }
            // $tag$ dollar quote
            let mut k = i + 1;
            while k < n {
                let ck = src[k..].chars().next().unwrap_or(' ');
                if ck == '$' {
                    break;
                }
                if !(is_ident_cont(ck) && ck != '$') || (k == i + 1 && ck.is_ascii_digit()) {
                    break;
                }
                k += ck.len_utf8();
            }
            if k < n && bytes[k] == b'$' {
                let tag = &src[i..=k];
                let body_start = k + 1;
                match src[body_start..].find(tag) {
                    Some(rel) => {
                        let val = src[body_start..body_start + rel].to_string();
                        let end = body_start + rel + tag.len();
                        line += count_lines(&src[i..end]);
                        out.push(Tok { kind: TokKind::Str, text: val, start, end, line: start_line });
                        i = end;
                        continue;
                    }
                    None => return Err(lex_error("unterminated dollar-quoted string", i)),
                }
            }
            // Lone `$`: treat as an operator character.
            out.push(Tok { kind: TokKind::Op, text: "$".into(), start, end: i + 1, line: start_line });
            i += 1;
            continue;
        }
        if is_ident_start(ch) {
            let mut j = i;
            while j < n {
                let cj = src[j..].chars().next().unwrap_or(' ');
                if !is_ident_cont(cj) {
                    break;
                }
                j += cj.len_utf8();
            }
            let word = src[i..j].to_ascii_lowercase();
            let word = pgarbor_types::text::encoding::clip_identifier(6, &word).to_string();
            out.push(Tok { kind: TokKind::Word, text: word, start, end: j, line: start_line });
            i = j;
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && bytes.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let mut j = i;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            // `1..10` is integer `1` followed by `..`
            if j < n && bytes[j] == b'.' && bytes.get(j + 1) != Some(&b'.') {
                j += 1;
                while j < n && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
            if j < n && (bytes[j] == b'e' || bytes[j] == b'E') {
                let mut k = j + 1;
                if k < n && (bytes[k] == b'+' || bytes[k] == b'-') {
                    k += 1;
                }
                if k < n && bytes[k].is_ascii_digit() {
                    while k < n && bytes[k].is_ascii_digit() {
                        k += 1;
                    }
                    j = k;
                }
            }
            // Underscore digit separators / trailing identifier chars are left to the SQL parser.
            while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            out.push(Tok { kind: TokKind::Number, text: src[i..j].to_string(), start, end: j, line: start_line });
            i = j;
            continue;
        }
        // Punctuation and operators.
        let two = src.get(i..i + 2).unwrap_or("");
        let single = |t: &str| t.to_string();
        let (text, len) = match c {
            b';' | b',' | b'(' | b')' | b'[' | b']' => (single(&src[i..i + 1]), 1),
            b'.' if two == ".." => ("..".to_string(), 2),
            b'.' => (".".to_string(), 1),
            b':' if two == ":=" => (":=".to_string(), 2),
            b':' if two == "::" => ("::".to_string(), 2),
            b':' => (":".to_string(), 1),
            _ if OP_CHARS.as_bytes().contains(&c) => {
                let mut j = i;
                while j < n && OP_CHARS.as_bytes().contains(&bytes[j]) {
                    // Stop before the start of a comment.
                    if (bytes[j] == b'-' && bytes.get(j + 1) == Some(&b'-')) || (bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'*')) {
                        if j > i {
                            break;
                        }
                    }
                    j += 1;
                }
                let mut op = &src[i..j];
                // PG: `<<` and `>>` are always split out as label brackets by pl_scanner when they are
                // the whole operator; longer runs keep their meaning.
                // Trailing `+`/`-` of a multi-character operator belong to the next token unless the
                // operator contains one of ~ ! @ # % ^ & | ` ? (scan.l rule).
                while op.len() > 1 && (op.ends_with('+') || op.ends_with('-')) && !op.chars().any(|ch| "~!@#%^&|`?".contains(ch)) {
                    op = &op[..op.len() - 1];
                }
                (op.to_string(), op.len())
            }
            _ => (src[i..i + ch.len_utf8()].to_string(), ch.len_utf8()),
        };
        out.push(Tok { kind: TokKind::Op, text, start, end: i + len, line: start_line });
        i += len;
    }
    Ok(())
}

/// Read a '...' string starting at the quote at `q`; returns (decoded value, end byte).
/// An `E'...'` string: the body is decoded like the SQL lexer does (every escape form, PG `scan.l`).
fn read_escape_quoted(src: &str, q: usize) -> Result<(String, usize)> {
    let bytes = src.as_bytes();
    let mut i = q + 1;
    loop {
        match bytes.get(i) {
            None => return Err(lex_error("unterminated quoted string", q)),
            Some(b'\\') => i += 2,
            Some(b'\'') if bytes.get(i + 1) == Some(&b'\'') => i += 2,
            Some(b'\'') => break,
            Some(_) => i += 1,
        }
    }
    // The database encoding is UTF-8 (PG_UTF8).
    const UTF8: i32 = 6;
    let val = crate::binder::literal::decode_escape_string(&src[q + 1..i], UTF8, None).map_err(|e| lex_error(&e.message, q))?;
    Ok((val, i + 1))
}

fn read_quoted(src: &str, q: usize, escapes: bool) -> Result<(String, usize)> {
    let bytes = src.as_bytes();
    let mut i = q + 1;
    let mut val = String::new();
    loop {
        if i >= bytes.len() {
            return Err(lex_error("unterminated quoted string", q));
        }
        let c = bytes[i];
        if c == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                val.push('\'');
                i += 2;
                continue;
            }
            // Adjacent string continuation across a newline ('a'\n'b') is rare in PL bodies; not merged.
            return Ok((val, i + 1));
        }
        if escapes && c == b'\\' {
            if let Some(&nx) = bytes.get(i + 1) {
                match nx {
                    b'n' => val.push('\n'),
                    b't' => val.push('\t'),
                    b'r' => val.push('\r'),
                    b'b' => val.push('\u{8}'),
                    b'f' => val.push('\u{c}'),
                    _ => {
                        let ch = src[i + 1..].chars().next().unwrap_or('\\');
                        val.push(ch);
                        i += 1 + ch.len_utf8();
                        continue;
                    }
                }
                i += 2;
                continue;
            }
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        val.push(ch);
        i += ch.len_utf8();
    }
}

fn read_quoted_ident(src: &str, q: usize) -> Result<(String, usize)> {
    let bytes = src.as_bytes();
    let mut i = q + 1;
    let mut val = String::new();
    loop {
        if i >= bytes.len() {
            return Err(lex_error("unterminated quoted identifier", q));
        }
        if bytes[i] == b'"' {
            if bytes.get(i + 1) == Some(&b'"') {
                val.push('"');
                i += 2;
                continue;
            }
            return Ok((val, i + 1));
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        val.push(ch);
        i += ch.len_utf8();
    }
}

fn skip_ws_and_comments(src: &str, mut i: usize) -> Result<usize> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    while i < n {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            let mut depth = 0usize;
            loop {
                if i >= n {
                    return Err(lex_error("unterminated /* comment", start));
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else {
            break;
        }
    }
    Ok(i)
}

fn lex_error_with_state(state: SqlState, msg: &str, at: usize) -> PgError {
    let mut e = PgError::new(state, msg.to_string());
    e.internal_position = Some(at as u32);
    e
}

fn read_optional_uescape(src: &str, after_quote: usize, err_at: usize) -> Result<(char, usize)> {
    let kw_pos = skip_ws_and_comments(src, after_quote)?;
    let bytes = src.as_bytes();
    let kw = b"uescape";
    if kw_pos + kw.len() > bytes.len()
        || !bytes[kw_pos..kw_pos + kw.len()].eq_ignore_ascii_case(kw)
        || src[kw_pos + kw.len()..].chars().next().is_some_and(is_ident_cont)
    {
        return Ok(('\\', after_quote));
    }
    let val_pos = skip_ws_and_comments(src, kw_pos + kw.len())?;
    if bytes.get(val_pos) != Some(&b'\'') {
        return Err(lex_error("UESCAPE must be followed by a simple string literal", err_at));
    }
    let (esc_str, end) = read_quoted(src, val_pos, false).map_err(|e| lex_error(&e.message, err_at))?;
    let mut chars = esc_str.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_ascii_hexdigit() && !c.is_whitespace() && !matches!(c, '+' | '\'' | '"') => {
            Ok((c, end))
        }
        _ => Err(lex_error("invalid Unicode escape character", err_at)),
    }
}

fn decode_unicode_escapes(body: &str, escape: char, err_at: usize) -> Result<String> {
    let chars: Vec<char> = body.chars().collect();
    let hex = |start: usize, n: usize| -> Option<u32> {
        let mut val: u32 = 0;
        for k in 0..n {
            val = (val << 4) | chars.get(start + k)?.to_digit(16)?;
        }
        Some(val)
    };
    let mut out = String::with_capacity(body.len());
    let mut pending: Option<u32> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == escape {
            if chars.get(i + 1) == Some(&escape) {
                if pending.is_some() {
                    return Err(lex_error_with_state(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode surrogate pair", err_at));
                }
                out.push(escape);
                i += 2;
                continue;
            }
            let (start, ndig) = if chars.get(i + 1) == Some(&'+') { (i + 2, 6) } else { (i + 1, 4) };
            let Some(cp) = hex(start, ndig) else {
                return Err(lex_error_with_state(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape", err_at));
            };
            i = start + ndig;
            if cp == 0 || cp > 0x10_FFFF {
                return Err(lex_error("invalid Unicode escape value", err_at));
            }
            if let Some(high) = pending.take() {
                if !(0xDC00..=0xDFFF).contains(&cp) {
                    return Err(lex_error_with_state(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode surrogate pair", err_at));
                }
                let combined = 0x10000 + ((high - 0xD800) << 10) + (cp - 0xDC00);
                let Some(ch) = char::from_u32(combined) else {
                    return Err(lex_error("invalid Unicode escape value", err_at));
                };
                out.push(ch);
            } else if (0xD800..=0xDBFF).contains(&cp) {
                pending = Some(cp);
            } else if (0xDC00..=0xDFFF).contains(&cp) {
                return Err(lex_error_with_state(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode surrogate pair", err_at));
            } else if let Some(ch) = char::from_u32(cp) {
                out.push(ch);
            } else {
                return Err(lex_error("invalid Unicode escape value", err_at));
            }
        } else {
            if pending.is_some() {
                return Err(lex_error_with_state(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode surrogate pair", err_at));
            }
            out.push(c);
            i += 1;
        }
    }
    if pending.is_some() {
        return Err(lex_error_with_state(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode surrogate pair", err_at));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_string_body_decodes_every_escape_form() {
        // PG: E'foo\\bar\041baz' is foo\bar!baz, and E'it''s \x41\u00e9\'q' is it's Aé'q.
        let (toks, lexical) = tokenize(r"E'foo\\bar\041baz' E'it''s \x41\u00e9\'q'");
        assert!(lexical.is_none());
        let strs: Vec<&str> = toks.iter().filter(|t| t.kind == TokKind::Str).map(|t| t.text.as_str()).collect();
        assert_eq!(strs, vec!["foo\\bar!baz", "it's Aé'q"]);
    }

    #[test]
    fn ascii_only_case_folding_and_truncation() {
        let long = format!("A{}", "b".repeat(70));
        let (toks, err) = tokenize(&format!("FOO ÄÖÜ İ {long}"));
        assert!(err.is_none());
        let words: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(words[0], "foo");
        assert_eq!(words[1], "ÄÖÜ");
        assert_eq!(words[2], "İ");
        assert_eq!(words[3].len(), 63);
        assert!(words[3].starts_with('a'));
    }

    #[test]
    fn unicode_escape_strings_idents_and_line_tracking() {
        let (toks, err) = tokenize(
            "U&'d\\0061t\\+000061' U&'a!!b' UESCAPE '!' U&'\\D83D\\DE00' U&\"x\\0061\ny\" foo",
        );
        assert!(err.is_none());
        assert_eq!(toks[0].kind, TokKind::Str);
        assert_eq!(toks[0].text, "data");
        assert_eq!(toks[1].kind, TokKind::Str);
        assert_eq!(toks[1].text, "a!b");
        assert_eq!(toks[2].kind, TokKind::Str);
        assert_eq!(toks[2].text, "😀");
        assert_eq!(toks[3].kind, TokKind::QuotedIdent);
        assert_eq!(toks[3].text, "xa\ny");
        assert_eq!(toks[3].line, 1);
        assert_eq!(toks[4].text, "foo");
        assert_eq!(toks[4].line, 2);
        // Invalid cases
        assert!(tokenize(r"U&'\004'").1.is_some());
        assert!(tokenize(r"U&'\D800'").1.is_some());
        assert!(tokenize(r"U&'\0000'").1.is_some());
        assert!(tokenize(r"U&'a' UESCAPE '0'").1.is_some());
    }
}
