//! Placeholder/COPY checks, Unicode escapes, subscripts, and prefix-qualified operators.

use super::*;

/// Reject parameter placeholders (`$1`, ...) in positions where PostgreSQL's `SET`, `RESET`,
/// `SHOW`, and `ALTER DATABASE|ROLE|USER ... SET` grammars forbid them, preserving exact PG 18.7
/// `42601 syntax error at or near "$n"` and the token's position.
pub(super) fn reject_set_placeholder(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF))
        .collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let is_placeholder = |k: usize| matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Placeholder(_)));
    let err = |k: usize| syntax_error::token_problem(&toks[sig[k]], src);

    match word(0).as_deref() {
        Some("RESET" | "SHOW") => {
            if is_placeholder(1) {
                return Err(err(1));
            }
        }
        Some("SET") => {
            let mut k = 1;
            if matches!(word(k).as_deref(), Some("LOCAL" | "SESSION")) {
                k += 1;
            }
            if word(k).as_deref() == Some("TIME") && word(k + 1).as_deref() == Some("ZONE") {
                let mut v = k + 2;
                if matches!(sig.get(v).map(|&i| &toks[i].token), Some(Token::Plus | Token::Minus)) {
                    v += 1;
                }
                if is_placeholder(v) {
                    return Err(err(v));
                }
            }
            if word(k).as_deref() == Some("SESSION") && word(k + 1).as_deref() == Some("AUTHORIZATION")
                && is_placeholder(k + 2)
            {
                return Err(err(k + 2));
            }
            if word(k).as_deref() == Some("ROLE") && is_placeholder(k + 1) {
                return Err(err(k + 1));
            }
            if matches!(word(k).as_deref(), Some("NAMES" | "SCHEMA")) && is_placeholder(k + 1) {
                return Err(err(k + 1));
            }
            if word(k).as_deref() == Some("XML") && word(k + 1).as_deref() == Some("OPTION")
                && is_placeholder(k + 2)
            {
                return Err(err(k + 2));
            }
            if word(k).as_deref() == Some("CONSTRAINTS") {
                for j in (k + 1)..sig.len() {
                    if is_placeholder(j)
                        && (matches!(word(j - 1).as_deref(), Some("ALL"))
                            || matches!(sig.get(j - 1).map(|&i| &toks[i].token), Some(Token::Comma | Token::Word(_))))
                    {
                        return Err(err(j));
                    }
                }
            }
            // Check generic `SET var { = | TO } val [, val ...]`, plus `TRANSACTION ISOLATION LEVEL $n`.
            let mut in_value_list = false;
            for j in k..sig.len() {
                let prev = sig[j - 1];
                let prev_word = bare_word(&toks[prev].token);
                let is_assign = matches!(toks[prev].token, Token::Eq)
                    || prev_word.as_deref() == Some("TO");
                if is_assign {
                    in_value_list = true;
                    if is_placeholder(j) {
                        return Err(err(j));
                    }
                } else if (in_value_list && matches!(toks[prev].token, Token::Comma) || prev_word.as_deref() == Some("LEVEL"))
                    && is_placeholder(j)
                {
                    return Err(err(j));
                } else if matches!(toks[prev].token, Token::SemiColon) {
                    in_value_list = false;
                }
            }
        }
        Some("ALTER") if matches!(word(1).as_deref(), Some("DATABASE" | "ROLE" | "USER")) => {
            if let Some(set_k) = (2..sig.len()).find(|&j| word(j).as_deref() == Some("SET")) {
                let mut in_value_list = false;
                for j in (set_k + 1)..sig.len() {
                    let prev = sig[j - 1];
                    let is_assign = matches!(toks[prev].token, Token::Eq)
                        || bare_word(&toks[prev].token).as_deref() == Some("TO");
                    if is_assign {
                        in_value_list = true;
                        if is_placeholder(j) {
                            return Err(err(j));
                        }
                    } else if in_value_list && matches!(toks[prev].token, Token::Comma) && is_placeholder(j) {
                        return Err(err(j));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// PostgreSQL 18.7 rejects unquoted `FORMAT json` (any case) in `COPY` generic option lists with
/// `42601 syntax error at or near "FORMAT"` (preserving the exact casing of the `FORMAT` token) at
/// that token's position. Quoted forms (`FORMAT "json"`, `FORMAT 'json'`, `"format" json`,
/// `FORMAT (json)`) still fall through to `binder::copy` (`22023 COPY format ... not recognized`).
pub(super) fn reject_copy_format_json(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF))
        .collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("COPY") {
        return Ok(());
    }
    let mut k = 1;
    if word(k).as_deref() == Some("BINARY") {
        k += 1;
    }
    // Skip query source `(...)` or `qualified_name [(cols)]`.
    if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        let mut depth = 0usize;
        while let Some(&idx) = sig.get(k) {
            match toks[idx].token {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        k += 1;
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
    } else {
        if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Word(_))) {
            return Ok(());
        }
        k += 1;
        while matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Period)) {
            k += 2;
        }
        if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
            let mut depth = 0usize;
            while let Some(&idx) = sig.get(k) {
                match toks[idx].token {
                    Token::LParen => depth += 1,
                    Token::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            k += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
        }
    }
    if !matches!(word(k).as_deref(), Some("FROM" | "TO")) {
        return Ok(());
    }
    k += 1;
    if word(k).as_deref() == Some("PROGRAM") {
        k += 1;
    }
    // Skip target (`STDIN` / `STDOUT` / string literal).
    if k >= sig.len() {
        return Ok(());
    }
    k += 1;
    if word(k).as_deref() == Some("WITH") {
        k += 1;
    }
    if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        return Ok(());
    }
    // Walk top-level options inside `(...)`.
    k += 1;
    let mut depth = 1usize;
    let mut at_option_start = true;
    while k < sig.len() && depth > 0 {
        let tok = &toks[sig[k]];
        match tok.token {
            Token::LParen => {
                depth += 1;
                at_option_start = false;
            }
            Token::RParen => {
                depth -= 1;
                at_option_start = false;
            }
            Token::Comma if depth == 1 => {
                at_option_start = true;
            }
            _ if depth == 1 && at_option_start => {
                if word(k).as_deref() == Some("FORMAT") && word(k + 1).as_deref() == Some("JSON") {
                    return Err(syntax_error::token_problem(tok, src));
                }
                at_option_start = false;
            }
            _ => {
                at_option_start = false;
            }
        }
        k += 1;
    }
    Ok(())
}

/// Tokens PostgreSQL's scanner rejects or splits differently wherever they stand: a zero-length delimited
/// identifier, and `$` that starts neither a parameter (`$1`) nor a dollar quote.
pub(super) fn lexical_problem(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    for t in toks {
        match &t.token {
            Token::Word(w) if w.quote_style == Some('"') && w.value.is_empty() => {
                return Err(syntax_error::token_problem(t, src));
            }
            Token::Placeholder(p) if p.strip_prefix('$').is_some_and(|n| !n.starts_with(|c: char| c.is_ascii_digit())) => {
                return Err(diag::syntax_error_near("$", src.char_pos(t.span.start)));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `DEALLOCATE PREPARE` alone names the prepared statement "prepare" (gram.y `DEALLOCATE name`); sqlparser
/// always reads the word as the optional keyword.
pub(super) fn deallocate_prepare_name(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).take(3).collect();
    if let [first, name, end] = sig[..] {
        let word = |i: usize| bare_word(&toks[i].token);
        if word(first).as_deref() == Some("DEALLOCATE")
            && word(name).as_deref() == Some("PREPARE")
            && matches!(toks[end].token, Token::EOF)
        {
            let word = Word { value: "prepare".into(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
            toks[name].token = Token::Word(word);
        }
    }
    toks
}

/// `U&"..."` and `U&'...'` (scan.l `xui`, `xus`): a delimited identifier or string with Unicode escapes
/// (`\XXXX`, `\+XXXXXX`, the escape character doubled for itself), optionally followed by `UESCAPE 'c'` to
/// change the escape character. sqlparser tokenizes only the string form, so the identifier arrives as `U`,
/// `&`, and a quoted word. The run becomes one quoted word, or one plain string, holding the decoded text.
pub(super) fn unicode_escapes(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let is_u = matches!(&toks[i].token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("u"));
        let adjacent = |a: usize, b: usize| toks[a].span.end == toks[b].span.start;
        let is_string = matches!(toks[i].token, Token::UnicodeStringLiteral(_));
        let is_identifier = is_u
            && i + 2 < toks.len()
            && matches!(toks[i + 1].token, Token::Ampersand)
            && matches!(&toks[i + 2].token, Token::Word(w) if w.quote_style == Some('"'))
            && adjacent(i, i + 1)
            && adjacent(i + 1, i + 2);
        if !is_string && !is_identifier {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        let body_at = if is_string { i } else { i + 2 };
        let mut last = body_at;
        let mut escape = '\\';
        let uescape = next_significant(&toks, last + 1)
            .filter(|&k| bare_word(&toks[k].token).as_deref() == Some("UESCAPE"))
            .and_then(|k| next_significant(&toks, k + 1));
        if let Some(q) = uescape {
            let Token::SingleQuotedString(text) = &toks[q].token else {
                let (from, to) = token_bytes(src, &toks[q].span)?;
                let msg = "UESCAPE must be followed by a simple string literal";
                return Err(diag::unterminated(msg, src.slice(from, to), src.char_pos(toks[q].span.start)));
            };
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_ascii_hexdigit() && !c.is_whitespace() && !matches!(c, '+' | '\'' | '"') => {
                    escape = c;
                    last = q;
                }
                _ => {
                    let (from, to) = token_bytes(src, &toks[q].span)?;
                    let msg = "invalid Unicode escape character";
                    return Err(diag::unterminated(msg, src.slice(from, to), src.char_pos(toks[q].span.start)));
                }
            }
        }
        let (start, end) = token_bytes(src, &toks[body_at].span)?;
        let raw = src.slice(start, end);
        let quote = if is_string { '\'' } else { '"' };
        let open = raw.find(quote).map_or(0, |at| at + 1);
        let continued = is_string.then(|| crate::binder::literal::quoted_segments(raw, open.saturating_sub(1), false)).flatten();
        // PostgreSQL decodes the token text, in which a doubled quote is already one character, and
        // reports offsets in that text.
        let body = continued.map_or_else(|| raw.get(open..raw.len().saturating_sub(1)).unwrap_or_default().to_string(), |parts| parts.concat());
        let body = body.replace([quote, quote].iter().collect::<String>().as_str(), &quote.to_string());
        let text = decode_unicode_escapes(&body, escape, src.encoding())
            .map_err(|(error, at)| diag::with_position(error, Some(src.pos_of_byte(start + open + at))))?;
        let token = if is_string {
            Token::SingleQuotedString(text)
        } else {
            Token::Word(Word { value: text, quote_style: Some('"'), keyword: Keyword::NoKeyword })
        };
        out.push(TokenWithSpan::new(token, Span::new(toks[i].span.start, toks[last].span.end)));
        i = last + 1;
    }
    Ok(out)
}

pub(super) const INVALID_UNICODE_ESCAPE: &str = "invalid Unicode escape";

/// Decode the escapes of the text of a `U&` literal (surrogate pairs combine into one character). An error
/// carries the byte offset PostgreSQL reports: the escape itself, or the place where the second half of a
/// surrogate pair is missing.
pub(super) fn decode_unicode_escapes(body: &str, escape: char, encoding: i32) -> std::result::Result<String, (PgError, usize)> {
    const PAIR: &str = "invalid Unicode surrogate pair";
    const VALUE: &str = "invalid Unicode escape value";
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    let hex = |from: usize, n: usize| -> Option<u32> {
        chars.get(from..from + n)?.iter().try_fold(0u32, |v, (_, c)| Some(v * 16 + c.to_digit(16)?))
    };
    let mut out = String::with_capacity(body.len());
    let mut high: Option<u32> = None;
    let mut i = 0;
    while i < chars.len() {
        let (at, c) = chars[i];
        let doubled = c == escape && chars.get(i + 1).is_some_and(|&(_, next)| next == c);
        if c != escape || doubled {
            if high.is_some() {
                return Err((diag::syntax(PAIR, None), at));
            }
            out.push(c);
            i += if doubled { 2 } else { 1 };
            continue;
        }
        let long = chars.get(i + 1).is_some_and(|&(_, next)| next == '+');
        let (from, n) = if long { (i + 2, 6) } else { (i + 1, 4) };
        let code = hex(from, n).ok_or_else(|| {
            let hint = "Unicode escapes must be \\XXXX or \\+XXXXXX.";
            (diag::syntax(INVALID_UNICODE_ESCAPE, None).with_hint(hint), at)
        })?;
        if code == 0 || code > 0x10FFFF {
            return Err((diag::syntax(VALUE, None), at));
        }
        i = from + n;
        let code = match (high.take(), code) {
            (Some(h), 0xDC00..=0xDFFF) => 0x10000 + ((h - 0xD800) << 10) + (code - 0xDC00),
            (Some(_), _) | (None, 0xDC00..=0xDFFF) => return Err((diag::syntax(PAIR, None), at)),
            (None, 0xD800..=0xDBFF) => {
                high = Some(code);
                continue;
            }
            (None, _) => code,
        };
        let c = char::from_u32(code).ok_or_else(|| (diag::syntax(VALUE, None), at))?;
        out.push(unicode_to_server(encoding, c).map_err(|e| (e, at))?);
    }
    match high {
        Some(_) => Err((diag::syntax(PAIR, None), body.len())),
        None => Ok(out),
    }
}

/// `name := value` (gram.y `param_name COLON_EQUALS a_expr`, the pre-9.5 named-argument notation) means
/// `name => value`; sqlparser rejects `:=` in PostgreSQL call arguments.
pub(super) fn legacy_named_arguments(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    for t in toks {
        if matches!(t.token, Token::Assignment) && matches!(last_significant(&out), Some(Token::Word(_))) {
            out.push(TokenWithSpan::new(Token::RArrow, t.span));
        } else {
            out.push(t);
        }
    }
    out
}

/// PostgreSQL's subscript `[ a_expr ]` takes any expression, but sqlparser reads a subscript with a
/// precedence floor at the PostgreSQL "other operator" level, so such an operator ends the subscript
/// early: `x[3 OPERATOR(pg_catalog.-) 1]` and `x[1 | 0]` were syntax errors. A bracket that follows an
/// operand, holds such an operator at its top level and no top-level comma or colon is wrapped in
/// parentheses, which parses to the same expression.
pub(super) fn parenthesize_operator_subscripts(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if matches!(toks[i].token, Token::LBracket) && follows_operand(&out)
            && let Some((close, has_operator)) = scan_subscript(&toks, i)
                && has_operator {
                    out.push(toks[i].clone());
                    out.push(TokenWithSpan::wrap(Token::LParen));
                    out.extend(toks[i + 1..close].iter().cloned());
                    out.push(TokenWithSpan::wrap(Token::RParen));
                    out.push(toks[close].clone());
                    i = close + 1;
                    continue;
                }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// The index of the `]` that closes the bracket at `toks[open]`, and whether the bracket holds an
/// operator of PostgreSQL's other-operator level at its top level. None for a top-level comma or
/// colon (an array constructor or a slice), or when the brackets do not close.
pub(super) fn scan_subscript(toks: &[TokenWithSpan], open: usize) -> Option<(usize, bool)> {
    let mut depth = 0usize;
    let mut has_operator = false;
    for (j, t) in toks.iter().enumerate().skip(open + 1) {
        match &t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen => depth = depth.checked_sub(1)?,
            Token::RBracket if depth == 0 => return Some((j, has_operator)),
            Token::RBracket => depth -= 1,
            Token::Comma | Token::Colon if depth == 0 => return None,
            _ if depth == 0 && is_other_level_operator(&t.token) => has_operator = true,
            _ => {}
        }
    }
    None
}

/// Tokens that sqlparser gives PostgreSQL's other-operator precedence (`OPERATOR(..)` is a word).
pub(super) fn is_other_level_operator(token: &Token) -> bool {
    matches!(
        token,
        Token::CustomBinaryOperator(_)
            | Token::StringConcat
            | Token::Sharp
            | Token::ShiftLeft
            | Token::ShiftRight
            | Token::Pipe
            | Token::Ampersand
            | Token::Caret
            | Token::Overlap
            | Token::Question
            | Token::ExclamationMark
    ) || bare_word(token).as_deref() == Some("OPERATOR")
}

/// Stands one plain prefix token (`-`, spanning the whole spelling) in for a prefix `OPERATOR([schema.]op)`:
/// sqlparser only reads `OPERATOR(..)` as a binary operator. The binder recovers the schema and operator
/// name from the source text (`binder::expr::qualified_prefix_operator`) and resolves it by name.
pub(super) fn prefix_qualified_operators(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if bare_word(&toks[i].token).as_deref() == Some("OPERATOR") && !follows_operand(&out)
            && let Some(span) = prefix_operator_extent(&toks, i, src) {
                out.push(TokenWithSpan::new(Token::Minus, span.0));
                i = span.1 + 1;
                continue;
            }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// For `OPERATOR` at `toks[at]` followed by `( [schema .] op )` and then the start of an operand: the span of
/// the whole spelling and the index of its closing parenthesis.
pub(super) fn prefix_operator_extent(toks: &[TokenWithSpan], at: usize, src: &SourceMap) -> Option<(Span, usize)> {
    let open = next_significant(toks, at + 1)?;
    if !matches!(toks[open].token, Token::LParen) {
        return None;
    }
    let close = (open + 1..toks.len()).find(|&k| matches!(toks[k].token, Token::RParen))?;
    let after = next_significant(toks, close + 1)?;
    if matches!(toks[after].token, Token::RParen | Token::RBracket | Token::Comma | Token::SemiColon | Token::EOF) {
        return None;
    }
    let (_, body_start) = token_bytes(src, &toks[open].span).ok()?;
    let (body_end, _) = token_bytes(src, &toks[close].span).ok()?;
    let body = src.slice(body_start, body_end).trim();
    let (schema, op) = match body.rfind('.') {
        Some(dot) => (body[..dot].trim(), body[dot + 1..].trim()),
        None => ("", body),
    };
    let op_ok = !op.is_empty() && op.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c));
    let schema_ok = schema.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '"' | ' '));
    if !op_ok || !schema_ok {
        return None;
    }
    Some((Span::new(toks[at].span.start, toks[close].span.end), close))
}


/// Prefix operators sqlparser parses itself (kept as its own tokens).
pub(super) const NATIVE_PREFIX_OPERATORS: [&str; 12] = ["-", "+", "~", "|/", "||/", "@", "!!", "#", "@-@", "?-", "?|", "!"];

/// Clause words that cannot end an operand, so an operator after one of them is not a binary operator.
pub(super) const OPERAND_BREAKING_WORDS: [&str; 20] = [
    "SELECT", "WHERE", "AND", "OR", "NOT", "ON", "WHEN", "THEN", "ELSE", "CASE", "BY", "HAVING", "SET", "RETURNING",
    "AS", "IN", "IS", "VALUES", "FROM", "JOIN",
];

/// The last token already emitted that is not whitespace.
pub(super) fn last_significant(out: &[TokenWithSpan]) -> Option<&Token> {
    out.iter().rev().map(|t| &t.token).find(|t| !matches!(t, Token::Whitespace(_)))
}

/// Does the last significant token already emitted end an operand, so that a following operator is binary?
pub(super) fn follows_operand(out: &[TokenWithSpan]) -> bool {
    // `t.*` (a qualified star, PG `columnref` with `.*` indirection) is an operand: its `*` follows
    // a period and is not a multiplication, so an operator after it is binary.
    let mut tail = out.iter().rev().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_)));
    if matches!((tail.next(), tail.next()), (Some(Token::Mul), Some(Token::Period))) {
        return true;
    }
    match last_significant(out) {
        Some(
            Token::RParen
            | Token::RBracket
            | Token::Number(..)
            | Token::Placeholder(_)
            | Token::SingleQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::HexStringLiteral(_),
        ) => true,
        Some(Token::Word(w)) => {
            w.quote_style.is_some() || !OPERAND_BREAKING_WORDS.contains(&w.value.to_ascii_uppercase().as_str())
        }
        _ => false,
    }
}
