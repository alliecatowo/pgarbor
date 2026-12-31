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
use crate::names::fold_ident;
use crate::strict_check::colid;
use crate::syntax_error::token_problem;
use crate::table_layout::{LOCK_PLACEHOLDER, LOCK_QUALIFIED_PLACEHOLDER, SyntaxMarker, SyntaxMarkerEntry, TableLayout};

/// Whether the clause lists this name with a schema.
pub(crate) fn is_qualified(layout: Option<&TableLayout>, name: &Ident) -> bool {
    layout.and_then(|l| l.syntax_marker(name.span)) == Some(&SyntaxMarker::LockQualified)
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
struct Item {
    strength: LockStrength,
    names: Vec<TokenWithSpan>,
    /// One of the names has a schema.
    qualified: bool,
    /// The words of the strength end here.
    spelled: usize,
    /// The names end here.
    listed: usize,
    end: usize,
}

/// The locking item that starts with the `FOR` at `at`.
fn item_at(
    sig: &[&TokenWithSpan],
    words: &[String],
    at: usize,
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Option<Item>> {
    if words.get(at).is_none_or(|w| w != "FOR") {
        return Ok(None);
    }
    let Some((strength, len)) = strength_at(words, at + 1) else { return Ok(None) };
    let spelled = at + 1 + len;
    let mut end = spelled;
    let mut names = Vec::new();
    let mut qualified = false;
    if words.get(end).is_some_and(|w| w == "OF") {
        loop {
            let name = end + 1;
            end = colid(sig, name, src)?;
            if sig.get(end).is_some_and(|t| t.token == Token::Period) {
                end = qualified_rest(sig, name, src)?;
                qualified = true;
                let marker = Word {
                    value: LOCK_QUALIFIED_PLACEHOLDER.to_string(),
                    quote_style: Some('"'),
                    keyword: Keyword::NoKeyword,
                };
                names.push(TokenWithSpan::new(Token::Word(marker), sig[name].span));
                syntax_markers.push(SyntaxMarkerEntry { span: sig[name].span, marker: SyntaxMarker::LockQualified });
            } else {
                names.push(sig[name].clone());
            }
            if !sig.get(end).is_some_and(|t| t.token == Token::Comma) {
                break;
            }
        }
    }
    let listed = end;
    let wait = |i: usize| words.get(end + i).map(String::as_str).unwrap_or_default();
    end += match (wait(0), wait(1)) {
        ("NOWAIT", _) => 1,
        ("SKIP", "LOCKED") => 2,
        _ => 0,
    };
    Ok(Some(Item { strength, names, qualified, spelled, listed, end }))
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
pub(crate) fn rewrite(
    toks: Vec<TokenWithSpan>,
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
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
        while let Some(item) = item_at(&sig, &words, i, src, syntax_markers)? {
            let plain = matches!(item.strength, LockStrength::Update | LockStrength::Share);
            if plain && !item.qualified && item.names.len() <= 1 {
                clause.extend(toks[place(i)..place(item.end)].iter().cloned());
            } else {
                let at = sig[item.spelled - 1].span;
                clause.push(sig[i].clone());
                clause.push(match item.strength {
                    LockStrength::Update | LockStrength::NoKeyUpdate => word("UPDATE", None, Keyword::UPDATE, at),
                    LockStrength::Share | LockStrength::KeyShare => word("SHARE", None, Keyword::SHARE, at),
                });
                clause.push(word("OF", None, Keyword::OF, at));
                clause.push(word(LOCK_PLACEHOLDER, Some('"'), Keyword::NoKeyword, at));
                syntax_markers.push(SyntaxMarkerEntry { span: at, marker: SyntaxMarker::LockStrength(item.strength) });
                for name in item.names {
                    clause.push(TokenWithSpan::new(Token::Period, name.span));
                    clause.push(name);
                }
                clause.extend(toks[place(item.listed)..place(item.end)].iter().cloned());
            }
            i = item.end;
        }
        let read_only = i == start && words[start] == "FOR" && words[start + 1..].starts_with(&["READ".into(), "ONLY".into()]);
        if read_only {
            // gram.y `for_locking_clause`: it says nothing, and stands alone.
            i = start + 3;
        }
        if i == start {
            // `FOR` is no alias without `AS`. `COLLATION FOR (...)` is an expression.
            let before = start.checked_sub(1).map_or("", |b| words[b].as_str());
            let expression = before == "COLLATION" && sig.get(start + 1).is_some_and(|t| t.token == Token::LParen);
            let alias = words[start] == "FOR" && start > 0 && before != "AS" && !expression;
            if alias && follows_select_list(&sig, &words, start)
                && let Some(next) = sig.get(start + 1) {
                    return Err(token_problem(next, src));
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
        // One clause only, on one side of the limit; `FOR READ ONLY` is one.
        let says_read_only = words.get(end..).is_some_and(|w| w.starts_with(&["FOR".into(), "READ".into(), "ONLY".into()]));
        if says_read_only && !read_only && end == i {
            return Err(token_problem(sig[end + 1], src));
        }
        let again = words.get(end).is_some_and(|w| w == "FOR") && (end > i || read_only);
        if again && (says_read_only || strength_at(&words, end + 1).is_some()) {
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
pub(crate) fn decode<'a>(layout: Option<&TableLayout>, lock: &'a LockClause) -> Result<(LockStrength, Vec<&'a Ident>)> {
    let plain = match lock.lock_type {
        LockType::Update => LockStrength::Update,
        LockType::Share => LockStrength::Share,
    };
    let mut names: Vec<&Ident> = Vec::new();
    for part in lock.of.iter().flat_map(|name| &name.0) {
        match part {
            ObjectNamePart::Identifier(id) => names.push(id),
            ObjectNamePart::Function(_) => return Err(PgError::internal("locking clause names a function")),
        }
    }
    let Some(SyntaxMarker::LockStrength(strength)) =
        names.first().and_then(|id| layout.and_then(|l| l.syntax_marker(id.span)))
    else {
        return Ok((plain, names));
    };
    names.remove(0);
    Ok((*strength, names))
}
