//! Cast and COLLATE expression token rewrites (split from `parser_rewrite_expr.rs`).

use super::*;

/// Rewrites PostgreSQL's typed literal `type_name 'text'` (gram.y `ConstTypename Sconst`, where the type is any
/// identifier) into `CAST('text' AS type_name)`. sqlparser reads `type 'text'` only for its built-in type
/// keywords; for any other word it takes the word as a column name, so `inet '10.0.0.1' = x` fails at `=`.
/// Only plain words qualify (quoted, not a keyword, or `name`), so a clause keyword such as `SELECT 'a'` or
/// `AND 'b'` never becomes a type. Used only when the chunk fails to parse as written ([`parse_ast_chunk`]).
/// `None` when the tokens hold no such pair.
pub(super) fn typed_literal_as_cast(toks: &[TokenWithSpan], applies: impl Fn(&str) -> bool) -> Option<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 4);
    let mut changed = false;
    let mut i = 0;
    while i < toks.len() {
        if let Token::Word(w) = &toks[i].token {
            let plain = (w.quote_style.is_some() || matches!(w.keyword, Keyword::NoKeyword | Keyword::NAME))
                && applies(&w.value);
            if let (true, Some(j)) = (plain, next_significant(toks, i + 1))
                && matches!(toks[j].token, Token::SingleQuotedString(_)) {
                    out.push(TokenWithSpan::new(Token::make_keyword("CAST"), toks[i].span));
                    out.push(TokenWithSpan::new(Token::LParen, toks[i].span));
                    out.push(toks[j].clone());
                    out.push(TokenWithSpan::new(Token::make_keyword("AS"), toks[j].span));
                    out.push(toks[i].clone());
                    out.push(TokenWithSpan::new(Token::RParen, toks[j].span));
                    changed = true;
                    i = j + 1;
                    continue;
                }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    changed.then_some(out)
}

/// Sig index just past the type that follows the `::` at sig index `colons` (gram.y `Typename`: a possibly
/// qualified name, the multi-word spellings, an optional `(modifiers)` and `[]` suffixes). `None` when no type
/// name follows.
pub(super) fn cast_type_end(toks: &[TokenWithSpan], sig: &[usize], colons: usize) -> Option<usize> {
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut k = colons + 1;
    if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Word(_))) {
        return None;
    }
    k += 1;
    while matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Period))
        && matches!(sig.get(k + 1).map(|&i| &toks[i].token), Some(Token::Word(_)))
    {
        k += 2;
    }
    let before = word(k - 1);
    match (before.as_deref(), word(k).as_deref()) {
        (Some("DOUBLE"), Some("PRECISION")) | (Some("CHARACTER" | "CHAR" | "BIT"), Some("VARYING")) => k += 1,
        _ => {}
    }
    let time_zone = |k: usize| {
        matches!(word(k).as_deref(), Some("WITH" | "WITHOUT"))
            && word(k + 1).as_deref() == Some("TIME")
            && word(k + 2).as_deref() == Some("ZONE")
    };
    if time_zone(k) {
        k += 3;
    }
    if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        let mut depth = 0usize;
        loop {
            match sig.get(k).map(|&i| &toks[i].token) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth = depth.checked_sub(1)?,
                Some(_) => {}
                None => return None,
            }
            k += 1;
            if depth == 0 {
                break;
            }
        }
        if time_zone(k) {
            k += 3;
        }
    }
    while matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LBracket)) {
        k += 1;
        if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Number(..))) {
            k += 1;
        }
        if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::RBracket)) {
            return None;
        }
        k += 1;
    }
    Some(k)
}

/// Sig index of the first token of the cast operand that ends at sig index `end`: a literal, a name, a call, a
/// parenthesized group or an `ARRAY[..]` constructor, extended leftwards over `.` paths, subscripts and further
/// `::type` casts. `None` for anything else.
pub(super) fn cast_operand_start(toks: &[TokenWithSpan], sig: &[usize], end: usize) -> Option<usize> {
    // Not a function name when it precedes a parenthesized group: clause and operator words.
    const NOT_CALL: &[&str] = &[
        "AND", "OR", "NOT", "IN", "ON", "WHERE", "SELECT", "WHEN", "THEN", "ELSE", "BY", "FROM", "AS", "IS", "LIKE", "ILIKE",
        "BETWEEN", "ANY", "ALL", "SOME", "EXISTS", "JOIN", "USING", "HAVING", "LIMIT", "OFFSET", "SET", "RETURNING",
        "VALUES", "DISTINCT", "UNION", "EXCEPT", "INTERSECT", "ESCAPE", "SIMILAR", "OVER", "WITH", "DO", "INTO", "CASE", "DEFAULT",
    ];
    let tok = |k: usize| &toks[sig[k]].token;
    // Start of the open bracket matching the closing one at `close`.
    let open_of = |close: usize| -> Option<usize> {
        let mut depth = 0usize;
        let mut k = close;
        loop {
            match tok(k) {
                Token::RParen | Token::RBracket | Token::RBrace => depth += 1,
                Token::LParen | Token::LBracket | Token::LBrace => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                _ => {}
            }
            k = k.checked_sub(1)?;
        }
    };
    let atom_start = |e: usize| -> Option<usize> {
        match tok(e) {
            Token::Word(_)
            | Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::DollarQuotedString(_)
            | Token::Placeholder(_) => Some(e),
            Token::RParen => {
                let open = open_of(e)?;
                match open.checked_sub(1).map(&tok) {
                    Some(Token::Word(w)) if !NOT_CALL.contains(&w.value.to_ascii_uppercase().as_str()) || w.quote_style.is_some() => {
                        Some(open - 1)
                    }
                    _ => Some(open),
                }
            }
            Token::RBracket => {
                let open = open_of(e)?;
                match open.checked_sub(1).map(&tok) {
                    Some(Token::Word(_) | Token::RParen | Token::RBracket) => Some(open - 1),
                    _ => Some(open),
                }
            }
            _ => None,
        }
    };
    let mut s = atom_start(end)?;
    // A call or subscript start returned the name token or the open bracket; walk further left over the
    // operand chain: `a.b`, `a[1]`, `x::t`.
    while let Some(p) = s.checked_sub(1) {
        match tok(p) {
            Token::Period if p >= 1 => s = atom_start(p - 1)?,
            Token::DoubleColon if p >= 1 => s = atom_start(p - 1)?,
            _ => break,
        }
    }
    Some(s)
}

/// `expr::type COLLATE name` (PG `a_expr COLLATE any_name`, where `expr::type` is the operand): sqlparser reads
/// `COLLATE` only straight after a primary, so after `::type` the keyword is a syntax error. The cast and its
/// operand are wrapped in parentheses, which does not change the grammar's reading. The inserted tokens are
/// zero-width. Used only when the chunk fails to parse as written ([`parse_ast_chunk`]); `None` when no
/// `::type COLLATE` pair is present.
pub(super) fn cast_collate_as_nested(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut opens = vec![0usize; toks.len()];
    let mut closes = vec![0usize; toks.len()];
    let mut changed = false;
    for c in 1..sig.len() {
        if !matches!(toks[sig[c]].token, Token::DoubleColon) {
            continue;
        }
        let Some(end) = cast_type_end(toks, &sig, c) else { continue };
        if sig.get(end).and_then(|&i| bare_word(&toks[i].token)).as_deref() != Some("COLLATE") {
            continue;
        }
        let Some(start) = cast_operand_start(toks, &sig, c - 1) else { continue };
        opens[sig[start]] += 1;
        closes[sig[end - 1]] += 1;
        changed = true;
    }
    if !changed {
        return None;
    }
    let mut out = Vec::with_capacity(toks.len() + 4);
    for (i, t) in toks.iter().enumerate() {
        for _ in 0..opens[i] {
            out.push(TokenWithSpan::new(Token::LParen, Span::new(t.span.start, t.span.start)));
        }
        out.push(t.clone());
        for _ in 0..closes[i] {
            out.push(TokenWithSpan::new(Token::RParen, Span::new(t.span.end, t.span.end)));
        }
    }
    Some(out)
}
