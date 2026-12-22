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
use crate::strict_check::colid;

const MARKER: &str = "\0pgarbor lock ";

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
        let mut names: Vec<&TokenWithSpan> = Vec::new();
        if words.get(end).is_some_and(|w| w == "OF") {
            loop {
                let name = end + 1;
                end = colid(&sig, name, src)?;
                if matches!(sig[end].token, Token::Period) {
                    let msg = format!("{} must specify unqualified relation names", clause_name(strength));
                    return Err(diag::syntax(msg, src.char_pos(sig[name].span.start)));
                }
                names.push(sig[name]);
                if !matches!(sig[end].token, Token::Comma) {
                    break;
                }
            }
        }
        let plain = matches!(strength, LockStrength::Update | LockStrength::Share);
        if !plain || names.len() > 1 {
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
                out.push(name.clone());
            }
            copied = index[end];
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
