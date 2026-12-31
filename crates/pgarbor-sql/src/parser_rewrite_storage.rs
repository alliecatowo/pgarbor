//! Storage parameter, GiST siglen, grouping-set, OID, fetch, and window-frame rewrites.

use super::*;
use crate::table_layout::{SyntaxMarker, SyntaxMarkerEntry, FETCH_TIES_PLACEHOLDER, GROUP_DISTINCT_PLACEHOLDER};

/// The storage parameters of `WITH (..)` in CREATE TABLE, INDEX and VIEW, and of ALTER TABLE's `SET (..)` and
/// `RESET (..)` actions (not of a parenthesis after those words in a query or an expression), in the form sqlparser 0.63
/// takes: the three tokens of `toast.name` become one quoted name, and `name` alone, which means true, gets a value
/// where one is set.
pub(super) fn storage_parameters(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let create = match word(0).as_deref() {
        Some("CREATE") => true,
        Some("ALTER") => false,
        _ => return toks,
    };
    let is_kind = |k: usize| match word(k).as_deref() {
        Some("TABLE") => true,
        Some("INDEX" | "VIEW") => create,
        _ => false,
    };
    if !(1..sig.len().min(6)).any(is_kind) {
        return toks;
    }
    let first_action = crate::foreign_table::first_alter_action(&toks, &sig);
    // The items of the lists, as ranges of `sig`, and whether a parameter without a value is set to true.
    let mut items: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    let mut list: Option<(usize, bool)> = None;
    let mut start = 0;
    let mut depth = 0usize;
    for k in 0..sig.len() {
        match &toks[sig[k]].token {
            Token::LParen => {
                let before = k.checked_sub(1).and_then(word);
                let opens_list = depth == 0
                    && match before.as_deref() {
                        Some("WITH") => create,
                        Some("SET" | "RESET") => {
                            !create && (k - 1 == first_action || matches!(toks[sig[k - 2]].token, Token::Comma))
                        }
                        _ => false,
                    };
                depth += 1;
                if opens_list {
                    list = Some((depth, before.as_deref() != Some("RESET")));
                    start = k + 1;
                }
            }
            // The query of CREATE TABLE AS has no storage parameters.
            Token::Word(_) if create && depth == 0 && word(k).as_deref() == Some("AS") => break,
            token @ (Token::RParen | Token::Comma) => {
                let closes = matches!(token, Token::RParen);
                if let Some((_, sets)) = list.filter(|(d, _)| *d == depth) {
                    items.push((start..k, sets));
                    start = k + 1;
                    if closes {
                        list = None;
                    }
                }
                depth = depth.saturating_sub(usize::from(closes));
            }
            _ => {}
        }
    }
    let mut out = toks;
    for (item, sets) in items.into_iter().rev() {
        let at = |n: usize| (item.start + n < item.end).then(|| sig[item.start + n]);
        let name = |n: usize| match at(n).map(|i| &out[i].token) {
            Some(Token::Word(w)) => Some(if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() }),
            _ => None,
        };
        let dotted = at(1).is_some_and(|i| matches!(out[i].token, Token::Period));
        let (last, merged) = match (name(0), name(2)) {
            (Some(namespace), Some(base)) if dotted => (2, Some(format!("{namespace}.{base}"))),
            (Some(_), _) if !dotted => (0, None),
            _ => continue,
        };
        let (Some(first), Some(end)) = (at(0), at(last)) else { continue };
        let span = Span::new(out[first].span.start, out[end].span.end);
        if sets && item.len() == last + 1 {
            let value = [Token::Eq, Token::make_keyword("TRUE")];
            let at = end + 1;
            out.splice(at..at, value.map(|token| TokenWithSpan::new(token, span)));
        }
        if let Some(merged) = merged {
            out.splice(first..=end, [TokenWithSpan::new(Token::make_word(&merged, Some('"')), span)]);
        }
    }
    out
}

/// The operator class options of one index key of a `CREATE INDEX` (see `gist_siglen_params`): `key` is
/// the key's position in the index column list, `options` the `(name, value)` pairs as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexOpclassOpts {
    pub key: usize,
    pub options: Vec<(String, String)>,
}

/// `CREATE INDEX .. USING gist (col [opclass] (siglen = n))`: gram.y `index_elem` has no operator-class
/// parameter list in sqlparser 0.63, and `DEFAULT` is not an operator class name (syntax error at it).
/// For the GiST `tsvector_ops` class the parameter list is validated here like PG's reloption parser
/// (`parse_one_reloption`: 22023) and removed from the tokens; it is returned per key so the binder records
/// it (`pg_get_indexdef` prints it). The index builds no signature, so the length changes no result.
pub(super) fn gist_siglen_params(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, Vec<IndexOpclassOpts>)> {
    let mut opts = Vec::new();
    let toks = gist_siglen_strip(toks, src, &mut opts)?;
    Ok((toks, opts))
}

pub(super) fn gist_siglen_strip(toks: Vec<TokenWithSpan>, src: &SourceMap, opts: &mut Vec<IndexOpclassOpts>) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(toks);
    }
    let Some(on) = (1..sig.len().min(12)).find(|&k| word(k).as_deref() == Some("ON")) else { return Ok(toks) };
    if !(1..on).any(|k| word(k).as_deref() == Some("INDEX")) {
        return Ok(toks);
    }
    let Some(lp) = (on + 1..sig.len()).find(|&k| matches!(toks[sig[k]].token, Token::LParen)) else {
        return Ok(toks);
    };
    let using = (on + 1..lp).find(|&m| word(m).as_deref() == Some("USING")).and_then(|m| word(m + 1));
    let gist = using.as_deref() == Some("GIST");
    let mut remove = vec![false; toks.len()];
    let mut depth = 0usize;
    let mut k = lp;
    // Position of the index key being scanned: the commas before it at depth 1.
    let mut key_no = 0usize;
    while k < sig.len() {
        match &toks[sig[k]].token {
            Token::LParen => {
                // The name before the parenthesis may be schema-qualified: `(s.f(col))` is a function call,
                // so look at what precedes the whole name.
                let mut first = k.saturating_sub(1);
                while first >= 2 && matches!(toks[sig[first - 1]].token, Token::Period) {
                    first -= 2;
                }
                if depth == 1
                    && matches!(toks[sig[k - 1]].token, Token::Word(_))
                    && !matches!(toks[sig[first.saturating_sub(1)]].token, Token::LParen | Token::Comma)
                {
                    let mut d = 0usize;
                    let mut end = None;
                    for m in k..sig.len() {
                        match toks[sig[m]].token {
                            Token::LParen => d += 1,
                            Token::RParen => {
                                d = d.saturating_sub(1);
                                if d == 0 {
                                    end = Some(m);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    let Some(end) = end else { return Ok(toks) };
                    let opclass_word = word(k - 1);
                    let tsvector_gist = gist && opclass_word.as_deref() == Some("TSVECTOR_OPS");
                    let ext_gist = gist && opclass_word.as_deref().is_some_and(crate::parser_opclass::is_gist_ext_opclass);
                    // Only the GiST tsvector_ops class (and the 6 GiST extension classes) accept
                    // options among GiST classes; btree, hash and GIN classes have none, and
                    // neither does the GiST tsquery_ops class.
                    let no_opt_am = match using.as_deref() {
                        None | Some("BTREE") | Some("HASH") | Some("GIN") => true,
                        Some("GIST") => !(tsvector_gist || ext_gist),
                        _ => false,
                    };
                    if no_opt_am && end > k + 1 {
                        // index_opclass_options: the access method's opclass has no options support procedure.
                        if let Token::Word(w) = &toks[sig[k - 1]].token {
                            return Err(PgError::new(
                                pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                                format!(
                                    "operator class {} has no options",
                                    if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() }
                                ),
                            ));
                        }
                    }
                    if using.as_deref() == Some("BRIN") && end > k + 1 {
                        let options = crate::parser_opclass::opclass_option_list(&toks, &sig[k + 1..end], src)?;
                        opts.push(IndexOpclassOpts { key: key_no, options });
                        for r in remove[sig[k]..=sig[end]].iter_mut() {
                            *r = true;
                        }
                    }
                    if ext_gist && end > k + 1 {
                        let name = opclass_word.as_deref().unwrap_or_default();
                        let options = crate::parser_opclass::validate_gist_ext_options(name, &toks, &sig[k + 1..end], src)?;
                        opts.push(IndexOpclassOpts { key: key_no, options });
                        for r in remove[sig[k]..=sig[end]].iter_mut() {
                            *r = true;
                        }
                    }
                    if tsvector_gist {
                        let options = crate::parser_opclass::validate_tsvector_gist_options(&toks, &sig[k + 1..end], src)?;
                        opts.push(IndexOpclassOpts { key: key_no, options });
                        for r in remove[sig[k]..=sig[end]].iter_mut() {
                            *r = true;
                        }
                    }
                    k = end + 1;
                    continue;
                }
                depth += 1;
            }
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            Token::Comma if depth == 1 => key_no += 1,
            Token::Word(_) if depth == 1 && word(k).as_deref() == Some("DEFAULT") => {
                return Err(syntax_error::token_problem(&toks[sig[k]], src));
            }
            _ => {}
        }
        k += 1;
    }
    if !remove.iter().any(|r| *r) {
        return Ok(toks);
    }
    Ok(toks.into_iter().enumerate().filter(|(i, _)| !remove[*i]).map(|(_, t)| t).collect())
}

/// Index of the `)` matching the `(` at `open` in `s`.
pub(super) fn gs_matching_paren(s: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (m, t) in s.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(m);
                }
            }
            _ => {}
        }
    }
    None
}

/// Ranges `[a, b)` of `s[from..to]` split at the commas of nesting depth zero.
pub(super) fn gs_split_commas(s: &[TokenWithSpan], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    for (m, tok) in s.iter().enumerate().take(to).skip(from) {
        match tok.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                ranges.push((start, m));
                start = m + 1;
            }
            _ => {}
        }
    }
    ranges.push((start, to));
    ranges
}

/// Expand the elements of the `GROUPING SETS (...)` body `s[from..to]` into `out`: a nested
/// `GROUPING SETS (..)` contributes its own elements (gram.y `group_by_item`). Returns false when the body
/// is not of that shape (the caller keeps the tokens).
pub(super) fn gs_expand(s: &[TokenWithSpan], from: usize, to: usize, out: &mut Vec<Vec<TokenWithSpan>>, changed: &mut bool) -> bool {
    let word = |k: usize| s.get(k).and_then(|t| bare_word(&t.token));
    for (a, b) in gs_split_commas(s, from, to) {
        if a >= b {
            return false;
        }
        let closes_at_end = |open: usize| gs_matching_paren(s, open) == Some(b - 1);
        let is_gs = word(a).as_deref() == Some("GROUPING")
            && word(a + 1).as_deref() == Some("SETS")
            && matches!(s.get(a + 2).map(|t| &t.token), Some(Token::LParen))
            && closes_at_end(a + 2);
        if is_gs {
            if a + 3 >= b - 1 || !gs_expand(s, a + 3, b - 1, out, changed) {
                return false;
            }
            *changed = true;
        } else {
            out.push(s[a..b].to_vec());
        }
    }
    true
}

/// `FROM ((((a JOIN b ..) JOIN c ..) JOIN d ..) JOIN e ..)`: parentheses around the left side of a join say what the
/// grammar does without them, and PG builds the same tree. sqlparser 0.63 reads every one of them as a sub-query first and
/// goes through all inside it again, so a deep nest takes time that grows with its square. They are left out here when
/// there are many. A pair is such a side when a join follows it and it holds a join itself and is not a query, whose
/// parentheses are its own (gram.y `select_with_parens`).
pub(super) fn unwrap_left_joins(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    /// Nests up to this deep cost nothing to read again.
    const FEW: usize = 16;
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, token: &Token| sig.get(k).is_some_and(|&i| toks[i].token == *token);
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut dropped = std::collections::HashSet::new();
    let mut k = 0;
    while k < sig.len() {
        let first = k + 1;
        let deep = (is(k, &Token::Comma) || is(first, &Token::LParen) && word(k).as_deref() == Some("FROM"))
            && (first..=first + FEW).all(|j| is(j, &Token::LParen));
        if !deep {
            k += 1;
            continue;
        }
        // The pairs still open, with whether a join and a SELECT have been seen directly inside, up to the end
        // of the first one.
        let mut open: Vec<(usize, bool, bool)> = Vec::new();
        let leading = (first..sig.len()).find(|&j| !is(j, &Token::LParen)).unwrap_or(sig.len());
        k = first;
        while k < sig.len() {
            if is(k, &Token::LParen) {
                open.push((k, false, false));
            } else if is(k, &Token::RParen) {
                let Some((start, joined, query)) = open.pop() else { break };
                let join = matches!(word(k + 1).as_deref(), Some("JOIN" | "CROSS" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "NATURAL"));
                if start < leading && joined && !query && join {
                    dropped.extend([sig[start], sig[k]]);
                }
                if open.is_empty() {
                    break;
                }
            } else if let Some((_, joined, query)) = open.last_mut() {
                *joined |= word(k).as_deref() == Some("JOIN");
                *query |= word(k).as_deref() == Some("SELECT");
            }
            k += 1;
        }
    }
    if dropped.is_empty() {
        return toks;
    }
    toks.into_iter().enumerate().filter(|(i, _)| !dropped.contains(i)).map(|(_, t)| t).collect()
}

/// `GROUP BY GROUPING SETS (a, GROUPING SETS (b, CUBE (c)), ROLLUP (d, e))`: sqlparser 0.63 reads only
/// plain expressions and tuples as grouping-set elements. The elements of a nested `GROUPING SETS` are put
/// into the list around it, as PostgreSQL does; a nested `CUBE` or `ROLLUP` parses as a function call, which
/// the binder reads (`binder::group`). Statements without a nested list are returned unchanged.
pub(super) fn flatten_nested_grouping_sets(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let has_gs = toks.windows(1).any(|w| bare_word(&w[0].token).as_deref() == Some("SETS"));
    if !has_gs {
        return toks;
    }
    let s: Vec<TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).cloned().collect();
    let word = |k: usize| s.get(k).and_then(|t| bare_word(&t.token));
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(s.len());
    let mut changed = false;
    let mut k = 0;
    while k < s.len() {
        if word(k).as_deref() == Some("GROUPING")
            && word(k + 1).as_deref() == Some("SETS")
            && matches!(s.get(k + 2).map(|t| &t.token), Some(Token::LParen))
            && let Some(close) = gs_matching_paren(&s, k + 2) {
                let mut elems: Vec<Vec<TokenWithSpan>> = Vec::new();
                let mut ch = false;
                if close > k + 3 && gs_expand(&s, k + 3, close, &mut elems, &mut ch) && ch {
                    out.extend(s[k..k + 3].iter().cloned());
                    for (i, e) in elems.into_iter().enumerate() {
                        if i > 0 {
                            out.push(TokenWithSpan::new(Token::Comma, Span::empty()));
                        }
                        out.extend(e);
                    }
                    out.push(s[close].clone());
                    k = close + 1;
                    changed = true;
                    continue;
                }
            }
        out.push(s[k].clone());
        k += 1;
    }
    if changed {
        out
    } else {
        toks
    }
}

/// Window frame `EXCLUDE CURRENT ROW | GROUP | TIES | NO OTHERS` (gram.y `opt_window_exclusion_clause`).
/// sqlparser 0.63 `WindowFrame` has no exclusion field, so the clause is removed from the tokens here
/// (only directly after a frame bound, i.e. after `PRECEDING`, `FOLLOWING` or `CURRENT ROW`) and the
/// binder re-reads it from the query text (`binder::window::frame_exclusion`).
/// `COPY ... (HEADER on, FREEZE on)`: gram.y `copy_generic_opt_arg` takes `opt_boolean_or_string`,
/// which includes the reserved word `ON`; sqlparser 0.63 does not, so a bare `ON` option value is
/// replaced by the equivalent `true` (copy.c `defGetBoolean` treats both alike).
/// gram.y `OptWith` (`WITH OIDS` / `WITHOUT OIDS`, CREATE TABLE only): the legacy spellings of the storage
/// options `WITH (oids = true)` / `WITH (oids = false)`. sqlparser has neither, so the clause is rewritten
/// to the option form; the binder rejects `oids = true` (0A000) and accepts `oids = false`.
pub(super) fn create_table_oids(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(toks);
    }
    let mut table_kw = 1;
    while matches!(word(table_kw).as_deref(), Some("TEMP" | "TEMPORARY" | "LOCAL" | "GLOBAL" | "UNLOGGED")) {
        table_kw += 1;
    }
    if word(table_kw).as_deref() != Some("TABLE") {
        return Ok(toks);
    }
    // (sig index of WITHOUT, value of oids)
    let mut found: Vec<(usize, bool)> = Vec::new();
    let mut depth = 0usize;
    for k in 0..sig.len() {
        match &toks[sig[k]].token {
            _ if depth == 0 && word(k).as_deref() == Some("AS") => break,
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && word(k + 1).as_deref() == Some("OIDS") => match word(k).as_deref() {
                // gram.y `OptWith` has no `WITH OIDS`: the OIDS after WITH is a syntax error there.
                Some("WITH") => {
                    let at = sig[k + 1];
                    let err = PgError::new(
                        pgarbor_common::SqlState::SYNTAX_ERROR,
                        format!("syntax error at or near \"{}\"", toks[at].token),
                    );
                    return Err(match src.char_pos(toks[at].span.start) {
                        Some(pos) => err.with_position(pos),
                        None => err,
                    });
                }
                Some("WITHOUT") => found.push((k, false)),
                _ => {}
            },
            _ => {}
        }
    }
    // A value-less `WITH (oids)` means `oids = true`, which sqlparser cannot spell.
    let bare: Vec<usize> = (2..sig.len())
        .filter(|&k| {
            word(k).as_deref() == Some("OIDS")
                && word(k - 2).as_deref() == Some("WITH")
                && toks[sig[k - 1]].token == Token::LParen
                && sig.get(k + 1).is_some_and(|&i| matches!(toks[i].token, Token::RParen | Token::Comma))
        })
        .map(|k| sig[k])
        .collect();
    if !bare.is_empty() {
        let mut out = Vec::with_capacity(toks.len() + 2 * bare.len());
        for (i, t) in toks.into_iter().enumerate() {
            let span = t.span;
            out.push(t);
            if bare.contains(&i) {
                out.push(TokenWithSpan::new(Token::Eq, span));
                out.push(TokenWithSpan::new(
                    Token::Word(Word { value: "true".to_string(), quote_style: None, keyword: Keyword::TRUE }),
                    span,
                ));
            }
        }
        return Ok(out);
    }
    if found.is_empty() {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 4 * found.len());
    let mut next = 0usize;
    let mut i = 0usize;
    while i < toks.len() {
        if let Some(&(k, value)) = found.get(next).filter(|(k, _)| sig[*k] == i) {
            let span = toks[i].span;
            let word_tok = |s: &str, keyword: Keyword| TokenWithSpan::new(Token::Word(Word { value: s.to_string(), quote_style: None, keyword }), span);
            out.push(word_tok("WITH", Keyword::WITH));
            out.push(TokenWithSpan::new(Token::LParen, span));
            out.push(word_tok("oids", Keyword::NoKeyword));
            out.push(TokenWithSpan::new(Token::Eq, span));
            out.push(if value { word_tok("true", Keyword::TRUE) } else { word_tok("false", Keyword::FALSE) });
            out.push(TokenWithSpan::new(Token::RParen, span));
            // Skip the OIDS word that follows (the next significant token).
            let oids_at = sig[k + 1];
            i += 1;
            while i <= oids_at {
                i += 1;
            }
            next += 1;
            continue;
        }
        out.push(toks[i].clone());
        i += 1;
    }
    Ok(out)
}

/// gram.y `group_clause`: `GROUP BY set_quantifier group_by_list`; `ALL` is dropped and `DISTINCT`
/// becomes a leading exact-`Span` marker item.
pub(super) fn mark_group_quantifier(toks: Vec<TokenWithSpan>, syntax_markers: &mut Vec<SyntaxMarkerEntry>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut found: Vec<(usize, bool)> = Vec::new();
    for k in 2..sig.len() {
        let distinct = match word(k).as_deref() {
            Some("DISTINCT") => true,
            Some("ALL") => false,
            _ => continue,
        };
        // Without an item after it the clause is left for the parser to reject.
        let has_item = sig.get(k + 1).is_some_and(|&i| !matches!(toks[i].token, Token::SemiColon | Token::RParen))
            && !matches!(word(k + 1).as_deref(), Some("HAVING" | "ORDER" | "WINDOW" | "LIMIT" | "OFFSET" | "FETCH" | "FOR" | "UNION" | "INTERSECT" | "EXCEPT"));
        if has_item && word(k - 1).as_deref() == Some("BY") && word(k - 2).as_deref() == Some("GROUP") {
            found.push((sig[k], distinct));
        }
    }
    if found.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + found.len());
    for (i, t) in toks.into_iter().enumerate() {
        match found.iter().find(|(at, _)| *at == i) {
            Some((_, true)) => {
                syntax_markers.push(SyntaxMarkerEntry { span: t.span, marker: SyntaxMarker::GroupDistinct });
                out.push(TokenWithSpan::new(Token::make_word(GROUP_DISTINCT_PLACEHOLDER, Some('"')), t.span));
                out.push(TokenWithSpan::new(Token::Comma, t.span));
            }
            Some((_, false)) => {}
            None => out.push(t),
        }
    }
    out
}

/// gram.y `select_fetch_first_value` becomes `LIMIT (..)` (wrapped in an exact-`Span` marker call for
/// `WITH TIES`), because sqlparser reads only a literal.
pub(super) fn rewrite_fetch_expression(toks: Vec<TokenWithSpan>, syntax_markers: &mut Vec<SyntaxMarkerEntry>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    // (FETCH, FIRST, open paren, close paren, last token of the clause, with ties)
    let mut found: Vec<(usize, usize, usize, usize, usize, bool)> = Vec::new();
    for k in 0..sig.len() {
        if word(k).as_deref() != Some("FETCH")
            || !matches!(word(k + 1).as_deref(), Some("FIRST" | "NEXT"))
            || !sig.get(k + 2).is_some_and(|&i| matches!(toks[i].token, Token::LParen))
        {
            continue;
        }
        let mut depth = 0usize;
        let close = (k + 2..sig.len()).find(|&j| {
            match toks[sig[j]].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        });
        let Some(close) = close.filter(|&c| matches!(word(c + 1).as_deref(), Some("ROW" | "ROWS"))) else { continue };
        let (end, ties) = match (word(close + 2).as_deref(), word(close + 3).as_deref()) {
            (Some("ONLY"), _) => (close + 2, false),
            (Some("WITH"), Some("TIES")) => (close + 3, true),
            _ => continue,
        };
        found.push((sig[k], sig[k + 1], sig[k + 2], sig[close], sig[end], ties));
    }
    if found.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * found.len());
    for (i, t) in toks.into_iter().enumerate() {
        let span = t.span;
        let word_token = |s: &str, keyword| {
            TokenWithSpan::new(Token::Word(Word { value: s.to_string(), quote_style: None, keyword }), span)
        };
        match found.iter().find(|f| f.0 <= i && i <= f.4) {
            None => out.push(t),
            Some(&(fetch, _, open, close, _, ties)) => {
                if i == fetch {
                    out.push(word_token("LIMIT", Keyword::LIMIT));
                } else if i >= open && i <= close {
                    if i == open && ties {
                        syntax_markers.push(SyntaxMarkerEntry { span, marker: SyntaxMarker::FetchWithTies });
                        out.push(TokenWithSpan::new(Token::make_word(FETCH_TIES_PLACEHOLDER, Some('"')), span));
                    }
                    out.push(t);
                } else if matches!(t.token, Token::Whitespace(_)) {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// sqlparser reads a string literal that begins a frame bound as an INTERVAL and every UNBOUNDED as a keyword; gram.y reads any
/// `a_expr` there. The literal is put in parentheses, and UNBOUNDED before anything but PRECEDING or FOLLOWING is a name.
pub(super) fn prepare_frame_offsets(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut wrap: Vec<usize> = Vec::new();
    // `UNBOUNDED` is only special right before PRECEDING or FOLLOWING; elsewhere it is a name.
    let mut names: Vec<usize> = Vec::new();
    for k in 0..sig.len() {
        if !matches!(word(k).as_deref(), Some("ROWS" | "RANGE" | "GROUPS")) {
            continue;
        }
        let mut depth = 0usize;
        let mut found = Vec::new();
        let mut frame = false;
        for j in k + 1..sig.len() {
            match &toks[sig[j]].token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => break,
                Token::RParen => depth -= 1,
                Token::SemiColon => break,
                Token::SingleQuotedString(_)
                    if depth == 0 && matches!(word(j - 1).as_deref(), Some("ROWS" | "RANGE" | "GROUPS" | "BETWEEN" | "AND")) =>
                {
                    found.push(sig[j]);
                }
                Token::Word(_)
                    if word(j).as_deref() == Some("UNBOUNDED") && !matches!(word(j + 1).as_deref(), Some("PRECEDING" | "FOLLOWING")) =>
                {
                    names.push(sig[j]);
                }
                _ => frame |= depth == 0 && matches!(word(j).as_deref(), Some("PRECEDING" | "FOLLOWING")),
            }
        }
        if frame {
            wrap.extend(found);
        }
    }
    if wrap.is_empty() && names.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * wrap.len());
    for (i, mut t) in toks.into_iter().enumerate() {
        if let (Token::Word(w), true) = (&mut t.token, names.contains(&i)) {
            w.keyword = Keyword::NoKeyword;
        }
        let span = t.span;
        let wrapped = wrap.contains(&i);
        if wrapped {
            out.push(TokenWithSpan::new(Token::LParen, span));
        }
        out.push(t);
        if wrapped {
            out.push(TokenWithSpan::new(Token::RParen, span));
        }
    }
    out
}

pub(super) fn strip_frame_exclusion(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut remove = vec![false; toks.len()];
    let mut any = false;
    for k in 1..sig.len() {
        if word(k).as_deref() != Some("EXCLUDE") {
            continue;
        }
        if !matches!(word(k - 1).as_deref(), Some("PRECEDING" | "FOLLOWING" | "ROW")) {
            continue;
        }
        let len = match (word(k + 1).as_deref(), word(k + 2).as_deref()) {
            (Some("CURRENT"), Some("ROW")) | (Some("NO"), Some("OTHERS")) => 3,
            (Some("GROUP" | "TIES"), _) => 2,
            _ => continue,
        };
        for r in remove[sig[k]..=sig[k + len - 1]].iter_mut() {
            *r = true;
        }
        any = true;
    }
    if !any {
        return toks;
    }
    toks.into_iter().enumerate().filter(|(i, _)| !remove[*i]).map(|(_, t)| t).collect()
}
