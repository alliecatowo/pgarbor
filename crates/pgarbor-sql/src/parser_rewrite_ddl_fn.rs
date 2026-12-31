//! Index drop, function attribute, interval, operator, %TYPE, collation, and recursive-view rewrites.

use super::*;

pub(super) fn is_concurrent_index_drop(tokens: &[TokenWithSpan]) -> bool {
    let mut words = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_)));
    ["DROP", "INDEX", "CONCURRENTLY"].iter().all(|word| {
        matches!(words.next().map(|t| &t.token), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    })
}

/// `DROP INDEX CONCURRENTLY [IF EXISTS] name`: sqlparser 0.63 has no `CONCURRENTLY` here. The keyword is
/// removed (the drop itself is the same operation). PG's `DropCommand` rejects the multi-name and
/// `CASCADE` forms with 0A000, which is raised here from the tokens.
/// gram.y `IndexStmt`: the name is optional only without `IF NOT EXISTS`, so `CREATE [UNIQUE] INDEX
/// [CONCURRENTLY] IF NOT EXISTS ON ...` is a syntax error at `ON`. sqlparser reads `ON` as the index name
/// in that form and reports a later token, so the error is raised here at the `ON` token.
pub(super) fn index_if_not_exists_needs_name(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<&TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|t| bare_word(&t.token));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(());
    }
    let mut k = 1;
    if word(k).as_deref() == Some("UNIQUE") {
        k += 1;
    }
    if word(k).as_deref() != Some("INDEX") {
        return Ok(());
    }
    k += 1;
    if word(k).as_deref() == Some("CONCURRENTLY") {
        k += 1;
    }
    let if_not_exists = word(k).as_deref() == Some("IF")
        && word(k + 1).as_deref() == Some("NOT")
        && word(k + 2).as_deref() == Some("EXISTS");
    if !if_not_exists {
        return Ok(());
    }
    k += 3;
    match sig.get(k) {
        Some(on) if word(k).as_deref() == Some("ON") => {
            Err(syntax_error::token_problem(on, src))
        }
        _ => Ok(()),
    }
}

pub(super) fn strip_drop_index_concurrently(toks: Vec<TokenWithSpan>) -> Result<Vec<TokenWithSpan>> {
    if !is_concurrent_index_drop(&toks) {
        return Ok(toks);
    }
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut depth = 0usize;
    for &i in &sig[3..] {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                return Err(PgError::new(
                    pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                    "DROP INDEX CONCURRENTLY does not support dropping multiple objects",
                ));
            }
            _ => {}
        }
        if depth == 0 && bare_word(&toks[i].token).as_deref() == Some("CASCADE") {
            return Err(PgError::new(
                pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                "DROP INDEX CONCURRENTLY does not support CASCADE",
            ));
        }
    }
    let at = sig[2];
    Ok(toks.into_iter().enumerate().filter(|(i, _)| *i != at).map(|(_, t)| t).collect())
}

/// `CREATE [OR REPLACE] FUNCTION|PROCEDURE name (args) .. COST n | ROWS n | [NOT] LEAKPROOF ..`:
/// rewrites each into `SET "<placeholder>" TO <number>` backed by a typed
/// [`crate::table_layout::SyntaxMarker`] entry. Only the attribute words between the argument list
/// and the body (`BEGIN`/`RETURN`) are looked at; `LEAKPROOF` becomes `1` and `NOT LEAKPROOF` `0`.
pub(super) fn function_cost_attrs(
    toks: Vec<TokenWithSpan>,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return toks;
    }
    let mut k = 1;
    if word(k).as_deref() == Some("OR") && word(k + 1).as_deref() == Some("REPLACE") {
        k += 2;
    }
    if !matches!(word(k).as_deref(), Some("FUNCTION" | "PROCEDURE")) {
        return toks;
    }
    let Some(open) = (k..sig.len()).find(|&m| matches!(toks[sig[m]].token, Token::LParen)) else { return toks };
    let mut depth = 0usize;
    let mut close = None;
    for m in open..sig.len() {
        match toks[sig[m]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(m);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else { return toks };
    let mut replace: Vec<(usize, Vec<Token>)> = Vec::new();
    let mut remove: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut m = close + 1;
    while m < sig.len() {
        let t = &toks[sig[m]].token;
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            match word(m).as_deref() {
                Some("BEGIN" | "RETURN") => break,
                Some(w @ ("COST" | "ROWS")) => {
                    if let Some(Token::Number(n, _)) = sig.get(m + 1).map(|&i| &toks[i].token) {
                        let (placeholder, marker) = if w == "COST" {
                            (crate::table_layout::FN_ATTR_COST_PLACEHOLDER, crate::table_layout::SyntaxMarker::FnAttrCost)
                        } else {
                            (crate::table_layout::FN_ATTR_ROWS_PLACEHOLDER, crate::table_layout::SyntaxMarker::FnAttrRows)
                        };
                        syntax_markers.push(crate::table_layout::SyntaxMarkerEntry { span: toks[sig[m]].span, marker });
                        replace.push((sig[m], marker_set(placeholder, Token::Number(n.clone(), false))));
                        remove.push(sig[m + 1]);
                        m += 1;
                    }
                }
                Some("LEAKPROOF") => {
                    let negated = m > close + 1 && word(m - 1).as_deref() == Some("NOT");
                    if negated {
                        remove.push(sig[m - 1]);
                    }
                    let flag = Token::Number(if negated { "0" } else { "1" }.to_string(), false);
                    syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                        span: toks[sig[m]].span,
                        marker: crate::table_layout::SyntaxMarker::FnAttrLeakproof,
                    });
                    replace.push((sig[m], marker_set(crate::table_layout::FN_ATTR_LEAKPROOF_PLACEHOLDER, flag)));
                }
                _ => {}
            }
        }
        m += 1;
    }
    if replace.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + replace.len() * 3);
    for (i, t) in toks.into_iter().enumerate() {
        if remove.contains(&i) {
            continue;
        }
        match replace.iter().find(|(at, _)| *at == i) {
            Some((_, new)) => out.extend(new.iter().map(|n| TokenWithSpan::new(n.clone(), t.span))),
            None => out.push(t),
        }
    }
    out
}

/// `SET "<marker>" TO <value>` as tokens.
pub(super) fn marker_set(marker: &str, value: Token) -> Vec<Token> {
    let kw = |s: &str, keyword: Keyword| Token::Word(Word { value: s.to_string(), quote_style: None, keyword });
    vec![
        kw("SET", Keyword::SET),
        Token::Word(Word { value: marker.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }),
        kw("TO", Keyword::TO),
        value,
    ]
}

/// `INTERVAL (p) 'str'` (gram.y `ConstInterval '(' Iconst ')' Sconst`, a cast of the constant):
/// sqlparser drops the precision, so the tokens become `CAST('str' AS INTERVAL (p))`.
pub(super) fn interval_precision_literals(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let starts: Vec<usize> = sig
        .windows(5)
        .filter(|w| {
            bare_word(&toks[w[0]].token).as_deref() == Some("INTERVAL")
                && matches!(toks[w[1]].token, Token::LParen)
                && matches!(toks[w[2]].token, Token::Number(..))
                && matches!(toks[w[3]].token, Token::RParen)
                && matches!(
                    toks[w[4]].token,
                    Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::DollarQuotedString(_)
                )
        })
        .map(|w| w[0])
        .collect();
    if starts.is_empty() {
        return toks;
    }
    let kw = |s: &str, keyword: Keyword| Token::Word(Word { value: s.to_string(), quote_style: None, keyword });
    let mut out = Vec::with_capacity(toks.len() + 8 * starts.len());
    let mut i = 0;
    while i < toks.len() {
        if !starts.contains(&i) {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        let Some(at) = sig.iter().position(|&s| s == i) else { return toks };
        let value = sig[at + 4];
        let (head, literal) = (toks[i].span, toks[value].span);
        let space = TokenWithSpan::new(Token::Whitespace(Whitespace::Space), literal);
        out.push(TokenWithSpan::new(kw("CAST", Keyword::CAST), head));
        out.push(TokenWithSpan::new(Token::LParen, head));
        out.push(toks[value].clone());
        out.push(space.clone());
        out.push(TokenWithSpan::new(kw("AS", Keyword::AS), literal));
        out.push(space);
        out.extend_from_slice(&toks[i..value]);
        out.push(TokenWithSpan::new(Token::RParen, literal));
        i = value + 1;
    }
    out
}

/// `CREATE OPERATOR op (.., SORT1 = x, SORT2 = x, LTCMP = x, GTCMP = x, ..)`: the obsolete sort options
/// (gram.y accepts any `def_elem` name; `DefineOperator` ignores these four except that they imply
/// `MERGES`) are not in sqlparser 0.63's option list. They are removed from the tokens so the statement
/// parses and reaches the support check like any other `CREATE OPERATOR`.
pub(super) fn strip_legacy_operator_options(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") || word(1).as_deref() != Some("OPERATOR") {
        return toks;
    }
    if matches!(word(2).as_deref(), Some("CLASS" | "FAMILY")) {
        return toks;
    }
    let Some(open) = (2..sig.len()).find(|&k| matches!(toks[sig[k]].token, Token::LParen)) else { return toks };
    // Elements of the option list: (first, last) sig positions, split at depth-1 commas.
    let mut elements: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut first = open + 1;
    for k in open..sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if k > first {
                        elements.push((first, k - 1));
                    }
                    break;
                }
            }
            Token::Comma if depth == 1 => {
                if k > first {
                    elements.push((first, k - 1));
                }
                first = k + 1;
            }
            _ => {}
        }
    }
    // Also dropped: any other attribute name. `DefineOperator` only warns `operator attribute "x" not
    // recognized` for those (the statement is 0A000 here anyway), while sqlparser rejects them.
    let strippable = |w: Option<&str>| {
        w.is_some_and(|w| {
            !matches!(
                w,
                "FUNCTION" | "PROCEDURE" | "LEFTARG" | "RIGHTARG" | "COMMUTATOR" | "NEGATOR" | "RESTRICT" | "JOIN" | "HASHES" | "MERGES"
            )
        })
    };
    let mut remove: Vec<usize> = Vec::new();
    let kept = elements
        .iter()
        .filter(|(s, _)| !strippable(word(*s).as_deref()))
        .count();
    if kept == elements.len() || kept == 0 {
        return toks;
    }
    for (n, (s, e)) in elements.iter().enumerate() {
        if strippable(word(*s).as_deref()) {
            remove.extend((*s..=*e).map(|k| sig[k]));
            // The comma before the element when a kept element precedes it, else the one after it.
            let kept_before = elements[..n]
                .iter()
                .any(|(bs, _)| !strippable(word(*bs).as_deref()));
            if kept_before {
                remove.push(sig[*s - 1]);
            } else if n + 1 < elements.len() {
                remove.push(sig[*e + 1]);
            }
        }
    }
    toks.into_iter().enumerate().filter(|(i, _)| !remove.contains(i)).map(|(_, t)| t).collect()
}

/// `CREATE FUNCTION|PROCEDURE` parameter and return types written `name.name[.name]%TYPE`:
/// turns each into a quoted placeholder identifier backed by
/// [`crate::table_layout::SyntaxMarker::PctType`]. Unquoted parts are lower-cased like identifiers;
/// quoted parts keep their text.
pub(crate) fn pct_type_refs(
    toks: Vec<TokenWithSpan>,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return toks;
    }
    let mut k = 1;
    if word(k).as_deref() == Some("OR") && word(k + 1).as_deref() == Some("REPLACE") {
        k += 2;
    }
    if !matches!(word(k).as_deref(), Some("FUNCTION" | "PROCEDURE")) {
        return toks;
    }
    // (first raw index, last raw index, replacement token)
    let mut repl: Vec<(usize, usize, TokenWithSpan)> = Vec::new();
    for m in 1..sig.len().saturating_sub(1) {
        if !matches!(toks[sig[m]].token, Token::Mod) || word(m + 1).as_deref() != Some("TYPE") {
            continue;
        }
        // Walk back over `word (. word)*`.
        let mut parts: Vec<String> = Vec::new();
        let mut start = m;
        let mut p = m;
        while let Some(Token::Word(w)) = p.checked_sub(1).and_then(|q| sig.get(q)).map(|&i| &toks[i].token) {
            parts.push(if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() });
            start = p - 1;
            p -= 1;
            if p >= 1 && matches!(toks[sig[p - 1]].token, Token::Period) {
                p -= 1;
            } else {
                break;
            }
        }
        if parts.len() < 2 {
            continue;
        }
        parts.reverse();
        let word = Word {
            value: crate::table_layout::PCT_TYPE_PLACEHOLDER.to_string(),
            quote_style: Some('"'),
            keyword: Keyword::NoKeyword,
        };
        let span = Span::new(toks[sig[start]].span.start, toks[sig[m + 1]].span.end);
        syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
            span,
            marker: crate::table_layout::SyntaxMarker::PctType(parts),
        });
        repl.push((sig[start], sig[m + 1], TokenWithSpan::new(Token::Word(word), span)));
    }
    if repl.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.into_iter().enumerate() {
        if let Some((_, _, new)) = repl.iter().find(|(a, _, _)| *a == i) {
            out.push(new.clone());
        } else if !repl.iter().any(|(a, b, _)| i > *a && i <= *b) {
            out.push(t);
        }
    }
    out
}

#[path = "parser_rewrite_ddl_view.rs"]
mod ddl_view;
pub(super) use self::ddl_view::*;
