//! `CREATE FOREIGN TABLE` (gram.y `CreateForeignTableStmt`), and the FOREIGN keyword of ALTER and DROP.
//!
//! The statement is CREATE TABLE with a `SERVER name [OPTIONS (...)]` tail and an optional OPTIONS list after
//! each column type. [`extract`] takes those out, so that the rest goes the way of CREATE TABLE, and returns
//! them as a [`ForeignClause`] that travels in `TableLayout`.
use pgarbor_common::{PgError, Result};
use sqlparser::ast::Ident;
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::ext_stmt::OptionElem;
use crate::parser_extra::{fail_at_token, parse_option_list, parse_server_clause};
use crate::source::SourceMap;

/// What CREATE FOREIGN TABLE has beyond CREATE TABLE.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignClause {
    pub server: Ident,
    pub options: Vec<OptionElem>,
    /// Column name and its options.
    pub columns: Vec<(Ident, Vec<OptionElem>)>,
    /// The first constraint foreign tables cannot have, with its cursor position. The binder reports it.
    pub unsupported: Option<(&'static str, Option<u32>)>,
}

fn word(toks: &[TokenWithSpan], sig: &[usize], k: usize) -> Option<String> {
    match &toks[*sig.get(k)?].token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

fn significant(toks: &[TokenWithSpan]) -> Vec<usize> {
    (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect()
}

/// The index in `sig` just after the possibly qualified name that starts at `sig[k]`.
pub(crate) fn after_name(toks: &[TokenWithSpan], sig: &[usize], mut k: usize) -> usize {
    while sig.get(k + 1).is_some_and(|&i| matches!(toks[i].token, Token::Period)) {
        k += 2;
    }
    k + 1
}

/// `ALTER [FOREIGN] TABLE [IF EXISTS] [ONLY] name [*]`: the index in `sig` where the first action starts.
pub(crate) fn first_alter_action(toks: &[TokenWithSpan], sig: &[usize]) -> usize {
    let at = |k: usize| word(toks, sig, k);
    let mut k = if at(1).as_deref() == Some("FOREIGN") { 3 } else { 2 };
    if at(k).as_deref() == Some("IF") && at(k + 1).as_deref() == Some("EXISTS") {
        k += 2;
    }
    if at(k).as_deref() == Some("ONLY") {
        k += 1;
    }
    let token = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    if matches!(token(k), Some(Token::LParen)) {
        // ONLY ( name )
        return after_name(toks, sig, k + 1) + 1;
    }
    let end = after_name(toks, sig, k);
    if matches!(token(end), Some(Token::Mul)) { end + 1 } else { end }
}

/// `<verb> FOREIGN TABLE ...`: the tokens without FOREIGN. `None` for other statements.
pub fn without_foreign(toks: &[TokenWithSpan], verb: &str) -> Option<Vec<TokenWithSpan>> {
    let sig = significant(toks);
    let is = |k: usize, w: &str| word(toks, &sig, k).as_deref() == Some(w);
    if !is(0, verb) || !is(1, "FOREIGN") || !is(2, "TABLE") {
        return None;
    }
    let drop = sig[1];
    Some(toks.iter().enumerate().filter(|(i, _)| *i != drop).map(|(_, t)| t.clone()).collect())
}

/// Rewrite CREATE FOREIGN TABLE to CREATE TABLE (module docs).
pub fn extract(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, Option<ForeignClause>)> {
    let Some(toks) = without_foreign(&toks, "CREATE") else { return Ok((toks, None)) };
    let sig = significant(&toks);
    let at = |k: usize| word(&toks, &sig, k);
    let mut depth = 0usize;
    let mut server = None;
    // The parenthesized column list: the first group, unless it belongs to INHERITS or a partition bound.
    let mut list = None;
    let mut parent = false;
    // The table's name and that of a partitioned parent may read like clause keywords: they are passed over.
    let if_not_exists = at(2).as_deref() == Some("IF") && at(3).as_deref() == Some("NOT") && at(4).as_deref() == Some("EXISTS");
    let mut body = after_name(&toks, &sig, if if_not_exists { 5 } else { 2 });
    if at(body).as_deref() == Some("PARTITION") && at(body + 1).as_deref() == Some("OF") {
        parent = true;
        body = after_name(&toks, &sig, body + 2);
    }
    for k in body..sig.len() {
        let tok = &toks[sig[k]];
        match &tok.token {
            Token::LParen => {
                if depth == 0 && list.is_none() {
                    let before = at(k - 1).filter(|_| k > body);
                    list = Some((k, matches!(before.as_deref(), Some("INHERITS" | "IN" | "WITH" | "FROM"))));
                }
                depth += 1;
            }
            Token::RParen => depth = depth.saturating_sub(1),
            Token::EOF => return Err(fail_at_token(tok, src)),
            Token::Word(_) if depth == 0 => match at(k).as_deref() {
                Some("SERVER") if k > body => {
                    server = Some(k);
                    break;
                }
                // Clauses of CREATE TABLE that the grammar does not have here.
                Some("PARTITION" | "USING" | "TABLESPACE" | "ON" | "AS" | "WITHOUT") if list.is_some() || parent => {
                    return Err(fail_at_token(tok, src));
                }
                Some("WITH") if at(k - 1).as_deref() != Some("VALUES") => return Err(fail_at_token(tok, src)),
                _ => {}
            },
            _ => {}
        }
    }
    let Some(server_at) = server else {
        let last = toks.last().ok_or_else(|| PgError::internal("CREATE FOREIGN TABLE without tokens"))?;
        return Err(fail_at_token(last, src));
    };
    let (server, options) = parse_server_clause(toks[sig[server_at]..].to_vec(), src)?;
    let mut clause = ForeignClause { server, options, columns: Vec::new(), unsupported: None };
    let mut removed = vec![false; toks.len()];
    if let Some((open, false)) = list {
        scan_elements(&toks, &sig, open, &mut clause, &mut removed, src)?;
    }
    let mut out: Vec<TokenWithSpan> =
        toks[..sig[server_at]].iter().enumerate().filter(|(i, _)| !removed[*i]).map(|(_, t)| t.clone()).collect();
    out.extend(toks.last().filter(|t| matches!(t.token, Token::EOF)).cloned());
    Ok((out, Some(clause)))
}

/// Take the OPTIONS lists out of the column list that opens at `open`, and find its first unsupported constraint.
fn scan_elements(
    toks: &[TokenWithSpan],
    sig: &[usize],
    open: usize,
    clause: &mut ForeignClause,
    removed: &mut [bool],
    src: &SourceMap,
) -> Result<()> {
    let at = |k: usize| word(toks, sig, k);
    let mut depth = 1usize;
    let mut start = open + 1;
    // OPTIONS comes right after the type: later in the element it is an ordinary name.
    let mut in_type = true;
    let mut k = open + 1;
    while k < sig.len() && depth > 0 {
        match &toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Comma if depth == 1 => {
                start = k + 1;
                in_type = true;
            }
            Token::Word(_) if depth == 1 => {
                let table_constraint = k == start || (k == start + 2 && at(start).as_deref() == Some("CONSTRAINT"));
                let next = at(k + 1);
                let kind = match (at(k).as_deref(), next.as_deref()) {
                    (Some("PRIMARY"), Some("KEY")) => Some("primary key"),
                    (Some("UNIQUE"), _) => Some("unique"),
                    (Some("REFERENCES"), _) => Some("foreign key"),
                    (Some("FOREIGN"), Some("KEY")) if table_constraint => Some("foreign key"),
                    (Some("EXCLUDE"), next) if table_constraint => {
                        let opens = matches!(sig.get(k + 1).map(|&i| &toks[i].token), Some(Token::LParen));
                        (opens || next == Some("USING")).then_some("exclusion")
                    }
                    _ => None,
                };
                if let (Some(kind), None) = (kind, &clause.unsupported) {
                    let named = k >= start + 2 && at(k - 2).as_deref() == Some("CONSTRAINT");
                    let first = if named { k - 2 } else { k };
                    clause.unsupported = Some((kind, src.pos_of_span(toks[sig[first]].span)));
                }
                let opens = matches!(sig.get(k + 1).map(|&i| &toks[i].token), Some(Token::LParen));
                if in_type && k > start && opens && at(k).as_deref() == Some("OPTIONS") {
                    let mut close = k + 2;
                    let mut nested = 1usize;
                    while close < sig.len() && nested > 0 {
                        match &toks[sig[close]].token {
                            Token::LParen => nested += 1,
                            Token::RParen => nested -= 1,
                            _ => {}
                        }
                        close += 1;
                    }
                    let options = parse_option_list(toks[sig[k]..sig[close - 1] + 1].to_vec(), src)?;
                    if let Token::Word(w) = &toks[sig[start]].token {
                        clause.columns.push((Ident { value: w.value.clone(), quote_style: w.quote_style, span: toks[sig[start]].span }, options));
                    }
                    removed[sig[k]..=sig[close - 1]].fill(true);
                    k = close;
                    in_type = false;
                    continue;
                }
                if matches!(
                    at(k).as_deref(),
                    Some("COLLATE" | "CONSTRAINT" | "NOT" | "NULL" | "DEFAULT" | "CHECK" | "GENERATED" | "UNIQUE" | "PRIMARY" | "REFERENCES")
                ) {
                    in_type = false;
                }
            }
            _ => {}
        }
        k += 1;
    }
    Ok(())
}
