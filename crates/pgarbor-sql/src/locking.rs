//! Row-locking clauses `sqlparser` 0.63 cannot represent: `FOR NO KEY UPDATE`, `FOR KEY SHARE`, and an `OF`
//! list of several relations (gram.y `for_locking_item`, `locked_rels_list`).
//!
//! [`rewrite`] turns such a clause into the `FOR UPDATE|SHARE OF name` form sqlparser reads, where `name`
//! is a marker word (carrying the strength) followed by one name part per listed relation, each with its
//! own source position. [`decode`] reads either form back from the AST.
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{Ident, LockClause, LockType, ObjectNamePart};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::diag;
use crate::ir::LockStrength;
use crate::source::SourceMap;
use crate::names::fold_ident;
use crate::strict_check::colid;
use crate::syntax_error::token_problem;

const MARKER: &str = "\0pgarbor lock ";
/// Stands for a listed name with a schema. PostgreSQL refuses it only after the checks of the query.
const QUALIFIED: &str = "\0pgarbor qualified";

/// Whether the clause lists this name with a schema.
pub(crate) fn is_qualified(name: &Ident) -> bool {
    name.value == QUALIFIED
}

/// The rest of a `qualified_name` from the period at `sig[i]` on. Returns the index after it; more than three
/// parts are an error of the grammar.
fn qualified_rest(sig: &[&TokenWithSpan], first: usize, src: &SourceMap) -> Result<usize> {
    let mut parts = Vec::new();
    let mut i = first;
    loop {
        match sig.get(i).map(|t| &t.token) {
            Some(Token::Word(w)) => parts.push(fold_ident(&Ident { value: w.value.clone(), quote_style: w.quote_style, span: sig[i].span })),
            Some(Token::Mul) => return Err(token_or_end(sig, i + 1, src)),
            _ => return Err(token_or_end(sig, i, src)),
        }
        i += 1;
        if !sig.get(i).is_some_and(|t| t.token == Token::Period) {
            break;
        }
        i += 1;
    }
    if parts.len() > 3 {
        let message = format!("improper qualified name (too many dotted names): {}", parts.join("."));
        return Err(diag::syntax(message, src.char_pos(sig[first].span.start)));
    }
    Ok(i)
}

fn token_or_end(sig: &[&TokenWithSpan], i: usize, src: &SourceMap) -> PgError {
    sig.get(i).map_or_else(|| diag::syntax_error_eof(src.end_pos()), |t| token_problem(t, src))
}

/// `FOR UPDATE` etc., as PostgreSQL writes the clause in messages.
pub(crate) fn clause_name(strength: LockStrength) -> &'static str {
    match strength {
        LockStrength::Update => "FOR UPDATE",
        LockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
        LockStrength::Share => "FOR SHARE",
        LockStrength::KeyShare => "FOR KEY SHARE",
    }
}

/// The lock strength spelled by `words[at..]` (after `FOR`) and the number of words it takes.
fn strength_at(words: &[String], at: usize) -> Option<(LockStrength, usize)> {
    let word = |i: usize| words.get(at + i).map(String::as_str).unwrap_or_default();
    match (word(0), word(1), word(2)) {
        ("UPDATE", ..) => Some((LockStrength::Update, 1)),
        ("SHARE", ..) => Some((LockStrength::Share, 1)),
        ("NO", "KEY", "UPDATE") => Some((LockStrength::NoKeyUpdate, 3)),
        ("KEY", "SHARE", _) => Some((LockStrength::KeyShare, 2)),
        _ => None,
    }
}

/// Rewrite the clauses sqlparser cannot read (module docs); everything else is unchanged.
pub(crate) fn rewrite(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let index: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let sig: Vec<&TokenWithSpan> = index.iter().map(|&i| &toks[i]).collect();
    let words: Vec<String> = sig
        .iter()
        .map(|t| match &t.token {
            Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
            _ => String::new(),
        })
        .collect();
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0;
    let mut i = 0;
    while i < sig.len() {
        let found = if words[i] == "FOR" { strength_at(&words, i + 1) } else { None };
        let Some((strength, len)) = found else {
            i += 1;
            continue;
        };
        let mut end = i + 1 + len;
        let mut names: Vec<TokenWithSpan> = Vec::new();
        let mut qualified = false;
        if words.get(end).is_some_and(|w| w == "OF") {
            loop {
                let name = end + 1;
                end = colid(&sig, name, src)?;
                if sig.get(end).is_some_and(|t| t.token == Token::Period) {
                    end = qualified_rest(&sig, name, src)?;
                    qualified = true;
                    let marker = Word { value: QUALIFIED.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
                    names.push(TokenWithSpan::new(Token::Word(marker), sig[name].span));
                } else {
                    names.push(sig[name].clone());
                }
                if !sig.get(end).is_some_and(|t| t.token == Token::Comma) {
                    break;
                }
            }
        }
        let plain = matches!(strength, LockStrength::Update | LockStrength::Share);
        if !plain || qualified || names.len() > 1 {
            let span = sig[i + len].span;
            let word = |value: &str, quote_style: Option<char>, keyword: Keyword| {
                TokenWithSpan::new(Token::Word(Word { value: value.to_string(), quote_style, keyword }), span)
            };
            out.extend(toks[copied..=index[i]].iter().cloned());
            out.push(match strength {
                LockStrength::Update | LockStrength::NoKeyUpdate => word("UPDATE", None, Keyword::UPDATE),
                LockStrength::Share | LockStrength::KeyShare => word("SHARE", None, Keyword::SHARE),
            });
            out.push(word("OF", None, Keyword::OF));
            out.push(word(&format!("{MARKER}{}", clause_name(strength)), Some('"'), Keyword::NoKeyword));
            for name in names {
                out.push(TokenWithSpan::new(Token::Period, name.span));
                out.push(name);
            }
            copied = index.get(end).copied().unwrap_or(toks.len());
        }
        i = end;
    }
    out.extend(toks[copied..].iter().cloned());
    Ok(out)
}

/// Strength and `OF` names of a parsed clause.
pub(crate) fn decode(lock: &LockClause) -> Result<(LockStrength, Vec<&Ident>)> {
    let plain = match lock.lock_type {
        LockType::Update => LockStrength::Update,
        LockType::Share => LockStrength::Share,
    };
    let mut names: Vec<&Ident> = Vec::new();
    for part in lock.of.iter().flat_map(|name| &name.0) {
        match part {
            ObjectNamePart::Identifier(id) => names.push(id),
            _ => return Err(PgError::internal("locking clause names a function")),
        }
    }
    let Some(marked) = names.first().and_then(|id| id.value.strip_prefix(MARKER)) else {
        return Ok((plain, names));
    };
    let strength = [LockStrength::Update, LockStrength::NoKeyUpdate, LockStrength::Share, LockStrength::KeyShare]
        .into_iter()
        .find(|s| clause_name(*s) == marked)
        .ok_or_else(|| PgError::internal("unknown locking clause marker"))?;
    names.remove(0);
    Ok((strength, names))
}
