//! Storage parameter, GiST siglen, grouping-set, OID, fetch, and window-frame rewrites.

use super::*;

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
                        None | Some("BTREE" | "HASH" | "GIN") => true,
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

#[path = "parser_rewrite_storage_clauses.rs"]
mod clauses;
pub(super) use self::clauses::*;
