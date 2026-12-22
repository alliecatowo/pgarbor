//! Row-locking clauses `sqlparser` 0.63 cannot represent: `FOR NO KEY UPDATE`, `FOR KEY SHARE`, and an `OF`
//! list of several relations (gram.y `for_locking_item`, `locked_rels_list`).
//!
//! [`rewrite`] turns such a clause into the `FOR UPDATE|SHARE OF name` form sqlparser reads, where `name`
//! is a marker word (carrying the strength) followed by one name part per listed relation, each with its
//! own source position. [`decode`] reads either form back from the AST.
//!
//! It also settles where the clause stands. sqlparser takes the `FOR` right after a select list for an
//! alias, so `LIMIT ALL`, which says nothing, goes in between; and it does not read `FETCH FIRST` after the
//! clause, so a limit written there moves before it (gram.y `select_no_parens` allows both orders).
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{Ident, LockClause, LockType, ObjectNamePart};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::diag;
use crate::ir::LockStrength;
use crate::source::SourceMap;
use crate::strict_check::colid;
use crate::syntax_error::token_problem;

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

/// One `FOR ...` item: its strength, the tokens of the relations it lists, and the index after it.
struct Item<'t> {
    strength: LockStrength,
    names: Vec<&'t TokenWithSpan>,
    /// The words of the strength end here.
    spelled: usize,
    end: usize,
}

/// The locking item that starts with the `FOR` at `at`.
fn item_at<'t>(sig: &[&'t TokenWithSpan], words: &[String], at: usize, src: &SourceMap) -> Result<Option<Item<'t>>> {
    if words.get(at).is_none_or(|w| w != "FOR") {
        return Ok(None);
    }
    let Some((strength, len)) = strength_at(words, at + 1) else { return Ok(None) };
    let spelled = at + 1 + len;
    let mut end = spelled;
    let mut names = Vec::new();
    if words.get(end).is_some_and(|w| w == "OF") {
        loop {
            let name = end + 1;
            end = colid(sig, name, src)?;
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
    let wait = |i: usize| words.get(end + i).map(String::as_str).unwrap_or_default();
    end += match (wait(0), wait(1)) {
        ("NOWAIT", _) => 1,
        ("SKIP", "LOCKED") => 2,
        _ => 0,
    };
    Ok(Some(Item { strength, names, spelled, end }))
}

/// Words that start a clause after the select list, or another query.
const AFTER_SELECT_LIST: &[&str] = &[
    "FROM", "WHERE", "GROUP", "HAVING", "WINDOW", "ORDER", "LIMIT", "OFFSET", "FETCH", "UNION", "INTERSECT", "EXCEPT",
    "INTO", "FOR",
];

/// Whether the select list of a query reaches up to token `at`.
fn follows_select_list(sig: &[&TokenWithSpan], words: &[String], at: usize) -> bool {
    let mut depth = 0usize;
    for i in (0..at).rev() {
        match sig[i].token {
            Token::RParen | Token::RBracket => depth += 1,
            Token::LParen | Token::LBracket if depth == 0 => return false,
            Token::LParen | Token::LBracket => depth -= 1,
            Token::SemiColon => return false,
            _ if depth > 0 => {}
            _ => {
                let before = i.checked_sub(1);
                let word_before = before.map_or("", |b| words[b].as_str());
                let label = word_before == "AS" || before.is_some_and(|b| matches!(sig[b].token, Token::Period));
                match words[i].as_str() {
                    _ if label => {}
                    "SELECT" => return i + 1 < at,
                    // `a IS DISTINCT FROM b`, `WITHIN GROUP (...)`.
                    "FROM" if word_before == "DISTINCT" => {}
                    "GROUP" if word_before == "WITHIN" => {}
                    w if AFTER_SELECT_LIST.contains(&w) => return false,
                    _ => {}
                }
            }
        }
    }
    false
}

/// The end of the `LIMIT` / `OFFSET` / `FETCH FIRST` clauses that start at `at`; `at` if there are none.
fn limit_end(sig: &[&TokenWithSpan], words: &[String], at: usize) -> usize {
    if words.get(at).is_none_or(|w| !matches!(w.as_str(), "LIMIT" | "OFFSET" | "FETCH")) {
        return at;
    }
    let mut depth = 0usize;
    for i in at..sig.len() {
        match sig[i].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket if depth == 0 => return i,
            Token::RParen | Token::RBracket => depth -= 1,
            Token::SemiColon | Token::EOF => return i,
            _ if depth > 0 => {}
            _ => match words[i].as_str() {
                "WITH" if words.get(i + 1).is_some_and(|w| w == "TIES") => {}
                "FOR" | "WITH" | "ON" | "RETURNING" | "ORDER" | "UNION" | "INTERSECT" | "EXCEPT" => return i,
                _ => {}
            },
        }
    }
    sig.len()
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
    let place = |i: usize| index.get(i).copied().unwrap_or(toks.len());
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0;
    let mut i = 0;
    while i < sig.len() {
        let start = i;
        let span = sig[start].span;
        let word = |value: &str, quote_style: Option<char>, keyword: Keyword, span| {
            TokenWithSpan::new(Token::Word(Word { value: value.to_string(), quote_style, keyword }), span)
        };
        let mut clause: Vec<TokenWithSpan> = Vec::new();
        while let Some(item) = item_at(&sig, &words, i, src)? {
            let plain = matches!(item.strength, LockStrength::Update | LockStrength::Share);
            if plain && item.names.len() <= 1 {
                clause.extend(toks[place(i)..place(item.end)].iter().cloned());
            } else {
                let at = sig[item.spelled - 1].span;
                clause.push(sig[i].clone());
                clause.push(match item.strength {
                    LockStrength::Update | LockStrength::NoKeyUpdate => word("UPDATE", None, Keyword::UPDATE, at),
                    LockStrength::Share | LockStrength::KeyShare => word("SHARE", None, Keyword::SHARE, at),
                });
                clause.push(word("OF", None, Keyword::OF, at));
                clause.push(word(&format!("{MARKER}{}", clause_name(item.strength)), Some('"'), Keyword::NoKeyword, at));
                let mut listed = item.spelled;
                for name in &item.names {
                    clause.push(TokenWithSpan::new(Token::Period, name.span));
                    clause.push((*name).clone());
                    listed += 2;
                }
                clause.extend(toks[place(listed)..place(item.end)].iter().cloned());
            }
            i = item.end;
        }
        let read_only = i == start && words[start] == "FOR" && words[start + 1..].starts_with(&["READ".into(), "ONLY".into()]);
        if read_only {
            // gram.y `for_locking_clause`: it says nothing, and stands alone.
            i = start + 3;
        }
        if i == start {
            // `FOR` is no alias without `AS`.
            if words[start] == "FOR" && start > 0 && words[start - 1] != "AS" && follows_select_list(&sig, &words, start) {
                if let Some(next) = sig.get(start + 1) {
                    return Err(token_problem(next, src));
                }
            }
            i += 1;
            continue;
        }
        out.extend(toks[copied..place(start)].iter().cloned());
        let end = limit_end(&sig, &words, i);
        if end > i {
            out.extend(toks[place(i)..place(end)].iter().cloned());
        } else if follows_select_list(&sig, &words, start) {
            out.push(word("LIMIT", None, Keyword::LIMIT, span));
            out.push(word("ALL", None, Keyword::ALL, span));
        }
        // One clause only, on one side of the limit.
        let again = words.get(end).is_some_and(|w| w == "FOR") && (end > i || read_only);
        if again && strength_at(&words, end + 1).is_some() {
            return Err(token_problem(sig[end], src));
        }
        out.append(&mut clause);
        copied = place(end);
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
