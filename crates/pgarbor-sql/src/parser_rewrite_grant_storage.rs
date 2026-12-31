//! SET/NOTIFY rewrites and table/index storage clauses (split from `parser_rewrite_grant_routine.rs`).

use super::*;

/// `SET LOCAL|SESSION SESSION AUTHORIZATION ..` (gram.y `SET set_scope SESSION AUTHORIZATION`): sqlparser
/// reads `AUTHORIZATION` right after the scope keyword, so the second `SESSION` is dropped.
pub(super) fn set_scoped_session_authorization(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).take(4).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() == Some("SET")
        && matches!(word(1).as_deref(), Some("LOCAL" | "SESSION"))
        && word(2).as_deref() == Some("SESSION")
        && word(3).as_deref() == Some("AUTHORIZATION")
    {
        let drop_at = sig[2];
        return toks.iter().enumerate().filter(|(i, _)| *i != drop_at).map(|(_, t)| t.clone()).collect();
    }
    toks.to_vec()
}

/// `SET [LOCAL|SESSION] SCHEMA 'x'` and `SET [LOCAL|SESSION] XML OPTION DOCUMENT|CONTENT` (gram.y
/// `set_rest_more`): sqlparser knows neither, so they become `SET search_path TO 'x'` and
/// `SET xmloption TO DOCUMENT|CONTENT`.
pub(super) fn set_schema_and_xml_option(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).take(6).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("SET") {
        return toks.to_vec();
    }
    let k = if matches!(word(1).as_deref(), Some("LOCAL" | "SESSION")) { 2 } else { 1 };
    let name_at = |kw: &str| word(k).as_deref() == Some(kw);
    if name_at("SCHEMA") && matches!(sig.get(k + 1).map(|&i| &toks[i].token), Some(Token::SingleQuotedString(_))) {
        let at = sig[k];
        let mut out = Vec::with_capacity(toks.len() + 1);
        for (i, t) in toks.iter().enumerate() {
            if i == at {
                out.push(TokenWithSpan::new(Token::make_word("search_path", None), t.span));
                out.push(TokenWithSpan::new(Token::make_keyword("TO"), Span::new(t.span.end, t.span.end)));
            } else {
                out.push(t.clone());
            }
        }
        return out;
    }
    if name_at("XML")
        && word(k + 1).as_deref() == Some("OPTION")
        && matches!(word(k + 2).as_deref(), Some("DOCUMENT" | "CONTENT"))
    {
        let (xml, option) = (sig[k], sig[k + 1]);
        return toks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i == xml {
                    TokenWithSpan::new(Token::make_word("xmloption", None), t.span)
                } else if i == option {
                    TokenWithSpan::new(Token::make_keyword("TO"), t.span)
                } else {
                    t.clone()
                }
            })
            .collect();
    }
    toks.to_vec()
}

/// `NOTIFY channel, $$payload$$`: PG's payload is any `Sconst`, but sqlparser 0.63 `parse_notify` reads the
/// payload with `parse_literal_string`, which rejects dollar-quoted strings. The payload token (right after
/// the comma that follows the channel) becomes a plain single-quoted string with the same contents.
pub(super) fn notify_dollar_payload(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut out = toks.to_vec();
    if sig.len() >= 4
        && bare_word(&toks[sig[0]].token).as_deref() == Some("NOTIFY")
        && matches!(toks[sig[2]].token, Token::Comma)
    {
        let at = sig[3];
        if let Token::DollarQuotedString(d) = &toks[at].token {
            out[at] = TokenWithSpan::new(Token::SingleQuotedString(d.value.clone()), toks[at].span);
        }
    }
    out
}

/// Value of a word token used as an identifier (unquoted words fold to lower case).
pub(super) fn ident_text(t: &Token) -> Option<String> {
    match t {
        Token::Word(w) => Some(if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() }),
        _ => None,
    }
}

/// The `USING access_method` and `TABLESPACE name` clauses of `CREATE TABLE [AS]` and `CREATE MATERIALIZED
/// VIEW` (gram.y `OptAccessMethod`, `OptTableSpace`). sqlparser reads neither on these statements, so they are
/// removed, and the names travel as leading parts backed by typed
/// [`crate::table_layout::SyntaxMarker`] entries keyed by their own keyword spans.
pub(super) fn table_storage_clauses(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let words: Vec<String> = sig.iter().take(8).map(|&i| bare_word(&toks[i].token).unwrap_or_default()).collect();
    let mut k = 1;
    if words.first().map(String::as_str) != Some("CREATE") {
        return Ok(toks.to_vec());
    }
    while matches!(words.get(k).map(String::as_str), Some("OR" | "REPLACE" | "GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
        k += 1;
    }
    let is_table = words.get(k).map(String::as_str) == Some("TABLE");
    let is_matview = words.get(k).map(String::as_str) == Some("MATERIALIZED") && words.get(k + 1).map(String::as_str) == Some("VIEW");
    if !is_table && !is_matview {
        return Ok(toks.to_vec());
    }
    let mut depth = 0usize;
    let mut remove: Vec<usize> = Vec::new();
    let mut user_am: Option<(String, Span)> = None;
    let mut tablespace: Option<(String, Span)> = None;
    // gram.y order: `USING am`, then the options (`WITH (...)`, `ON COMMIT`), then `TABLESPACE name`, last.
    let (mut am_seen, mut options_seen, mut tablespace_seen) = (false, false, false);
    // The relation name is not a clause: `public.tablespace` names a table called tablespace, so the scan
    // starts after the name, which is one identifier or several joined by dots.
    let is_name = |n: usize| sig.get(n).is_some_and(|&j| ident_text(&toks[j].token).is_some());
    let mut n = if is_table { k + 1 } else { k + 2 };
    if words.get(n).map(String::as_str) == Some("IF") {
        n += 3;
    }
    if is_name(n) {
        n += 1;
        while sig.get(n).is_some_and(|&j| matches!(toks[j].token, Token::Period)) && is_name(n + 1) {
            n += 2;
        }
    }
    while n < sig.len() {
        let i = sig[n];
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 => match bare_word(t).as_deref() {
                Some("AS") => break,
                Some("WITH" | "ON") => {
                    if tablespace_seen {
                        return Err(unexpected_token(toks, i, src));
                    }
                    options_seen = true;
                }
                Some(kw @ ("USING" | "TABLESPACE")) => {
                    let misplaced = if kw == "USING" { am_seen || options_seen || tablespace_seen } else { tablespace_seen };
                    if misplaced {
                        return Err(unexpected_token(toks, i, src));
                    }
                    if let Some(name) = sig.get(n + 1).and_then(|&j| ident_text(&toks[j].token)) {
                        if kw == "USING" {
                            match name.as_str() {
                                "btree" | "hash" | "gist" | "gin" | "spgist" | "brin" => {
                                    return Err(PgError::new(
                                        pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                                        format!("access method \"{name}\" is not of type TABLE"),
                                    ));
                                }
                                // The catalog resolves the name, `heap` too: it overrides
                                // `default_table_access_method` and the method of a parent.
                                _ => user_am = Some((name.clone(), toks[i].span)),
                            }
                        } else {
                            tablespace = Some((name, toks[i].span));
                        }
                        if kw == "USING" {
                            am_seen = true;
                        } else {
                            tablespace_seen = true;
                        }
                        remove.push(i);
                        remove.push(sig[n + 1]);
                        n += 1;
                    } else if let (true, Some(&at)) = (n > k + 1, sig.get(n + 1)) {
                        return Err(unexpected_token(toks, at, src));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        n += 1;
    }
    if remove.is_empty() {
        return Ok(toks.to_vec());
    }
    let mut out: Vec<TokenWithSpan> =
        toks.iter().enumerate().filter(|(i, _)| !remove.contains(i)).map(|(_, t)| t.clone()).collect();
    // `MATERIALIZED VIEW` is one word longer than `TABLE`.
    let name_at = if is_matview { k + 2 } else { k + 1 };
    let after = if words.get(name_at).map(String::as_str) == Some("IF") { name_at + 3 } else { name_at };
    if let Some(&at) = sig.get(after) {
        if let Some((name, kw_span)) = user_am {
            syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                span: kw_span,
                marker: crate::table_layout::SyntaxMarker::TableAm(name),
            });
            insert_name_part_at(&mut out, at, crate::table_layout::TABLE_AM_PLACEHOLDER, kw_span);
        }
        if let Some((name, kw_span)) = tablespace {
            syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                span: kw_span,
                marker: crate::table_layout::SyntaxMarker::Tablespace(name),
            });
            insert_name_part_at(&mut out, at, crate::table_layout::TABLESPACE_PLACEHOLDER, kw_span);
        }
    }
    Ok(out)
}

/// Puts `part` with `span` in front of the name that starts at token `at`.
pub(super) fn insert_name_part_at(toks: &mut Vec<TokenWithSpan>, at: usize, part: &str, span: Span) {
    if toks.get(at).is_none() {
        return;
    }
    let part = Token::make_word(part, Some('"'));
    toks.splice(at..at, [TokenWithSpan::new(part, span), TokenWithSpan::new(Token::Period, span)]);
}

/// The `TABLESPACE name` of `CREATE INDEX`, which sqlparser does not read: removed, and carried as a
/// qualifier part backed by [`crate::table_layout::SyntaxMarker::Tablespace`].
pub(super) fn index_tablespace_clause(
    toks: Vec<TokenWithSpan>,
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let index_at = if word(1).as_deref() == Some("UNIQUE") { 2 } else { 1 };
    if word(0).as_deref() != Some("CREATE") || word(index_at).as_deref() != Some("INDEX") {
        return Ok(toks);
    }
    let Some(on) = (index_at + 1..sig.len()).find(|&k| word(k).as_deref() == Some("ON")) else { return Ok(toks) };
    let table = if word(on + 1).as_deref() == Some("ONLY") { on + 2 } else { on + 1 };
    let mut k = table;
    let mut seen_keys = false;
    while k < sig.len() {
        if matches!(toks[sig[k]].token, Token::LParen) {
            seen_keys = true;
            let next = after_group(&toks, &sig, k);
            if next == k {
                break;
            }
            k = next;
            continue;
        }
        match word(k).as_deref() {
            Some("WHERE") if seen_keys => break,
            Some("TABLESPACE") if seen_keys => {
                let Some(name) = sig.get(k + 1).and_then(|&i| ident_text(&toks[i].token)) else {
                    return Err(unexpected_token(&toks, sig.get(k + 1).copied().unwrap_or(toks.len() - 1), src));
                };
                // The grammar puts TABLESPACE after INCLUDE and WITH and before WHERE: anything else after it is
                // a syntax error at that token, as PostgreSQL reports it.
                if let Some(&after) = sig.get(k + 2) {
                    let ends = matches!(toks[after].token, Token::SemiColon) || word(k + 2).as_deref() == Some("WHERE");
                    if !ends {
                        return Err(unexpected_token(&toks, after, src));
                    }
                }
                let kw_span = toks[sig[k]].span;
                let mut out = toks.clone();
                out.drain(sig[k]..=sig[k + 1]);
                syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                    span: kw_span,
                    marker: crate::table_layout::SyntaxMarker::Tablespace(name),
                });
                insert_name_part_at(&mut out, sig[table], crate::table_layout::TABLESPACE_PLACEHOLDER, kw_span);
                return Ok(out);
            }
            _ => {}
        }
        k += 1;
    }
    Ok(toks)
}
