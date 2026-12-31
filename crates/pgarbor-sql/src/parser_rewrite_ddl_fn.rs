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

/// `ALTER TABLE ... ALTER [COLUMN] c [SET DATA] TYPE t COLLATE name [USING e]`: sqlparser has no
/// place for the collation, so it moves into `USING "<placeholder>"(name [, e])` backed by
/// [`crate::table_layout::SyntaxMarker::AlterTypeCollate`], which `binder::ddl_alter_col_type` unwraps.
pub(super) fn alter_column_type_collation(
    toks: Vec<TokenWithSpan>,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let kind = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return toks;
    }
    // The end of the action holding position `k`: a comma or semicolon outside parentheses and
    // brackets, or `stop`.
    let action_end = |mut k: usize, stop: Option<&str>| {
        let mut depth = 0i32;
        while let Some(t) = kind(k) {
            match t {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth -= 1,
                Token::Comma | Token::SemiColon if depth == 0 => break,
                _ if depth == 0 && stop.is_some() && word(k).as_deref() == stop => break,
                _ => {}
            }
            k += 1;
        }
        k
    };
    // Raw token ranges to drop and raw positions to insert tokens before.
    let mut drop: Vec<(usize, usize)> = Vec::new();
    type TokenInsert = (usize, Vec<(Token, Option<Span>)>);
    // A token that keeps a span of its own says where it was written; the others take that of their place.
    let mut insert: Vec<TokenInsert> = Vec::new();
    let mut k = 2;
    while k < sig.len() {
        if word(k).as_deref() != Some("ALTER") {
            k += 1;
            continue;
        }
        let mut t = k + 1;
        if word(t).as_deref() == Some("COLUMN") {
            t += 1;
        }
        t += 1;
        if word(t).as_deref() == Some("SET") && word(t + 1).as_deref() == Some("DATA") {
            t += 2;
        }
        if word(t).as_deref() != Some("TYPE") {
            k += 1;
            continue;
        }
        let head_end = action_end(t + 1, Some("USING"));
        let mut depth = 0i32;
        let collate = (t + 1..head_end).find(|&c| {
            match kind(c) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth -= 1,
                _ => {}
            }
            depth == 0 && word(c).as_deref() == Some("COLLATE")
        });
        let end = action_end(t + 1, None);
        if let Some(c) = collate.filter(|&c| c + 1 < head_end) {
            let name: Vec<(Token, Option<Span>)> =
                (c + 1..head_end).filter_map(|n| sig.get(n).map(|&i| (toks[i].token.clone(), Some(toks[i].span)))).collect();
            drop.push((sig[c], sig[head_end - 1]));
            let space = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
            let marker_span = toks[sig[c]].span;
            syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                span: marker_span,
                marker: crate::table_layout::SyntaxMarker::AlterTypeCollate,
            });
            let marker = Token::Word(Word {
                value: crate::table_layout::ALTER_TYPE_COLLATE_PLACEHOLDER.to_string(),
                quote_style: Some('"'),
                keyword: Keyword::NoKeyword,
            });
            let mut open = vec![(marker, Some(marker_span)), (Token::LParen, None)];
            open.extend(name);
            let has_using = word(head_end).as_deref() == Some("USING") && head_end + 1 < end;
            let at = sig.get(end).copied().unwrap_or_else(|| sig[end - 1] + 1);
            if has_using {
                open.push((Token::Comma, None));
                open.insert(0, (space, None));
                insert.push((sig[head_end] + 1, open));
                insert.push((at, vec![(Token::RParen, None)]));
            } else {
                open.splice(0..0, [(space.clone(), None), (Token::make_keyword("USING"), None), (space, None)]);
                open.push((Token::RParen, None));
                insert.push((at, open));
            }
        }
        k = end.max(k + 1);
    }
    if insert.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 8);
    for i in 0..=toks.len() {
        let span = toks.get(i).or_else(|| toks.last()).map(|t| t.span).unwrap_or_else(Span::empty);
        for (_, new) in insert.iter().filter(|(at, _)| *at == i) {
            out.extend(new.iter().map(|(t, own)| TokenWithSpan::new(t.clone(), own.unwrap_or(span))));
        }
        if let Some(t) = toks.get(i)
            && !drop.iter().any(|(a, b)| i >= *a && i <= *b) {
                out.push(t.clone());
            }
    }
    out
}

/// gram.y `CREATE ... RECURSIVE VIEW qualified_name '(' columnList ')' AS`: a recursive view written
/// without its column list fails with a syntax error at the `AS` that follows the name.
pub(super) fn recursive_view_needs_columns(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let kind = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    if word(0).as_deref() != Some("CREATE") {
        return Ok(());
    }
    let mut r = 1;
    while matches!(word(r).as_deref(), Some("OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "UNLOGGED" | "LOCAL" | "GLOBAL")) {
        r += 1;
    }
    if word(r).as_deref() != Some("RECURSIVE") || word(r + 1).as_deref() != Some("VIEW") {
        return Ok(());
    }
    // qualified_name: word ('.' word)*
    let mut k = r + 2;
    if !matches!(kind(k), Some(Token::Word(_))) {
        return Ok(());
    }
    k += 1;
    while matches!(kind(k), Some(Token::Period)) && matches!(kind(k + 1), Some(Token::Word(_))) {
        k += 2;
    }
    if word(k).as_deref() == Some("AS") {
        return Err(syntax_error::token_problem(&toks[sig[k]], src));
    }
    Ok(())
}

/// `CREATE [OR REPLACE] [TEMP] RECURSIVE VIEW v (cols) [WITH (..)] AS query` is
/// `CREATE VIEW v (cols) AS WITH RECURSIVE v (cols) AS (query) SELECT cols FROM v` (gram.y
/// `makeRecursiveViewSelect`; the CTE and the final `FROM` use the unqualified view name). sqlparser 0.63
/// has no `RECURSIVE VIEW`, so the tokens are rewritten. `toks` ends with EOF (kept last). A chunk that is
/// not a well-formed recursive view comes back unchanged.
pub(super) fn recursive_view(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return None;
    }
    let mut r = 1;
    while matches!(word(r).as_deref(), Some("OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "UNLOGGED" | "LOCAL" | "GLOBAL")) {
        r += 1;
    }
    if word(r).as_deref() != Some("RECURSIVE") || word(r + 1).as_deref() != Some("VIEW") {
        return None;
    }
    // Name: words and periods up to the column list.
    let mut k = r + 2;
    let mut name_last = None;
    while k < sig.len() && matches!(toks[sig[k]].token, Token::Word(_) | Token::Period) {
        if matches!(toks[sig[k]].token, Token::Word(_)) {
            name_last = Some(k);
        }
        k += 1;
    }
    let name_last = name_last?;
    if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        return None;
    }
    let cols_open = k;
    let mut depth = 0usize;
    let mut cols_close = None;
    while k < sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    cols_close = Some(k);
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let cols_close = cols_close?;
    // Optional `WITH (reloptions)`, then AS.
    let mut a = cols_close + 1;
    if word(a).as_deref() == Some("WITH") && matches!(sig.get(a + 1).map(|&i| &toks[i].token), Some(Token::LParen)) {
        let mut d = 0usize;
        a += 1;
        while a < sig.len() {
            match toks[sig[a]].token {
                Token::LParen => d += 1,
                Token::RParen => {
                    d = d.saturating_sub(1);
                    if d == 0 {
                        break;
                    }
                }
                _ => {}
            }
            a += 1;
        }
        a += 1;
    }
    if word(a).as_deref() != Some("AS") || a + 1 >= sig.len() {
        return None;
    }
    let span = toks[sig[a]].span;
    let tk = |t: Token| TokenWithSpan::new(t, span);
    let kw = |s: &str, keyword: Keyword| tk(Token::Word(Word { value: s.to_string(), quote_style: None, keyword }));
    let name = toks[sig[name_last]].clone();
    let cols: Vec<TokenWithSpan> = (cols_open..=cols_close).map(|k| toks[sig[k]].clone()).collect();
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 2 * cols.len() + 12);
    let as_at = sig[a];
    for (i, t) in toks.iter().enumerate() {
        if i == sig[r] {
            continue;
        }
        if matches!(t.token, Token::EOF) {
            // Close the CTE and add the final SELECT.
            out.push(tk(Token::RParen));
            out.push(kw("SELECT", Keyword::SELECT));
            out.extend(cols[1..cols.len() - 1].iter().cloned());
            out.push(kw("FROM", Keyword::FROM));
            out.push(name.clone());
        }
        out.push(t.clone());
        if i == as_at {
            out.push(kw("WITH", Keyword::WITH));
            out.push(kw("RECURSIVE", Keyword::RECURSIVE));
            out.push(name.clone());
            out.extend(cols.iter().cloned());
            out.push(kw("AS", Keyword::AS));
            out.push(tk(Token::LParen));
        }
    }
    Some(out)
}

/// Utility statements whose string constants sqlparser 0.63 reads with `parse_literal_string`, which
/// rejects `$$text$$`. gram.y takes any `Sconst` there, dollar-quoted included, so the token becomes a
/// plain string token with the same value: the text of `COMMENT ON .. IS`, every constant of
/// `CREATE TYPE` / `ALTER TYPE` (enum labels, as node-pg-migrate writes them) and of `SET`.
/// Statements with function bodies are left alone.
pub(super) fn utility_dollar_text(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token)).unwrap_or_default();
    let (comment, every) = match (word(0).as_str(), word(1).as_str()) {
        ("COMMENT", _) => (true, false),
        ("SET", _) | ("CREATE" | "ALTER", "TYPE") => (false, true),
        _ => return toks,
    };
    let is_follows: Vec<bool> = (0..sig.len()).map(|k| k > 0 && word(k - 1) == "IS").collect();
    let mut toks = toks;
    for (k, &i) in sig.iter().enumerate() {
        if !(every || comment && is_follows[k]) {
            continue;
        }
        let value = match &toks[i].token {
            Token::DollarQuotedString(d) => d.value.clone(),
            _ => continue,
        };
        toks[i].token = Token::SingleQuotedString(value);
    }
    toks
}

/// Uppercased value of an unquoted word token, `None` for every other token.
/// sqlparser 0.63 keeps the `PUBLIC` grantee kind for the grantees after it, so `TO PUBLIC, r` fails to
/// parse. A `PUBLIC` followed by a comma in a grantee list is read as the name `"public"`, which
/// means the same to PostgreSQL.
pub(super) fn public_before_grantees(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let (mut start, mut acl, mut grantees) = (true, false, false);
    for (k, &i) in sig.iter().enumerate() {
        let word = bare_word(&toks[i].token);
        if start {
            acl = matches!(word.as_deref(), Some("GRANT" | "REVOKE" | "ALTER"));
            grantees = false;
        }
        start = matches!(toks[i].token, Token::SemiColon);
        if matches!(word.as_deref(), Some("TO" | "FROM")) {
            grantees = acl;
        } else if grantees
            && word.as_deref() == Some("PUBLIC")
            && matches!(sig.get(k + 1).map(|&n| &toks[n].token), Some(Token::Comma))
            && let Token::Word(w) = &mut toks[i].token {
                w.value = "public".to_string();
                w.quote_style = Some('"');
                w.keyword = sqlparser::keywords::Keyword::NoKeyword;
            }
    }
    toks
}
