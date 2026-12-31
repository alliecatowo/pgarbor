//! Alter-column collation, recursive view, utility dollar-quote, and ACL grantee rewrites,
//! split from `parser_rewrite_ddl_fn.rs`.

use super::*;

/// `ALTER TABLE ... ALTER [COLUMN] c [SET DATA] TYPE t COLLATE name [USING e]`: sqlparser has no
/// place for the collation, so it moves into `USING "<placeholder>"(name [, e])` backed by
/// [`crate::table_layout::SyntaxMarker::AlterTypeCollate`], which `binder::ddl_alter_col_type` unwraps.
pub(in crate::parser) fn alter_column_type_collation(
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
pub(in crate::parser) fn recursive_view_needs_columns(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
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
pub(in crate::parser) fn recursive_view(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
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
pub(in crate::parser) fn utility_dollar_text(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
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
pub(in crate::parser) fn public_before_grantees(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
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
