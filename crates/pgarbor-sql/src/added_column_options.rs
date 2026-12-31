//! `ALTER TABLE .. ADD COLUMN name type OPTIONS (..)`: sqlparser has no `OPTIONS` there, so the clause
//! travels to the binder as a `CHECK` that calls [`ADDED_COLUMN_OPTIONS_PLACEHOLDER`] with the names and
//! values in turn, backed by [`SyntaxMarker::AddedColumnOptions`] at the placeholder's exact span.

use sqlparser::tokenizer::{Token, TokenWithSpan};

use pgarbor_common::Result;

use crate::SourceMap;
use crate::table_layout::{ADDED_COLUMN_OPTIONS_PLACEHOLDER, SyntaxMarker, SyntaxMarkerEntry};

/// Words that start the column constraints, which the options come before.
const CONSTRAINT_WORDS: [&str; 10] =
    ["DEFAULT", "CHECK", "NOT", "NULL", "CONSTRAINT", "PRIMARY", "UNIQUE", "REFERENCES", "GENERATED", "COLLATE"];

fn word(t: &TokenWithSpan) -> Option<String> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// Rewrite the clause in every `ADD [COLUMN]` action of an `ALTER TABLE`.
pub(crate) fn mark(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let significant: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, w: &str| significant.get(k).is_some_and(|&i| word(&toks[i]).as_deref() == Some(w));
    let token = |k: usize| significant.get(k).map(|&i| &toks[i].token);
    let mut out = Vec::with_capacity(toks.len());
    let mut copied = 0;
    let mut k = 0;
    while k < significant.len() {
        if !is(k, "ADD") {
            k += 1;
            continue;
        }
        let mut name = k + 1;
        if is(name, "COLUMN") {
            name += 1;
        }
        if is(name, "IF") && is(name + 1, "NOT") && is(name + 2, "EXISTS") {
            name += 3;
        }
        let mut depth = 0usize;
        let mut at = name + 1;
        while let Some(t) = token(at) {
            match t {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Comma | Token::SemiColon if depth == 0 => break,
                _ => {}
            }
            if depth == 0 && CONSTRAINT_WORDS.iter().any(|w| is(at, w)) {
                break;
            }
            // Right after the column name it names the type.
            if depth == 0 && at > name + 1 && is(at, "OPTIONS") && token(at + 1) == Some(&Token::LParen) {
                let mut open = 0usize;
                let close = (at + 1..significant.len()).find(|&c| {
                    match token(c) {
                        Some(Token::LParen) => open += 1,
                        Some(Token::RParen) => open = open.saturating_sub(1),
                        _ => {}
                    }
                    open == 0
                });
                let Some(close) = close else { break };
                let (first, last) = (significant[at], significant[close]);
                let options = crate::parser_extra::parse_option_list(toks[first..=last].to_vec(), src)?;
                let span = toks[first].span;
                let push = |out: &mut Vec<TokenWithSpan>, t: Token| out.push(TokenWithSpan::new(t, span));
                out.extend_from_slice(&toks[copied..first]);
                push(&mut out, Token::make_keyword("CHECK"));
                push(&mut out, Token::LParen);
                push(&mut out, Token::make_word(ADDED_COLUMN_OPTIONS_PLACEHOLDER, Some('"')));
                syntax_markers.push(SyntaxMarkerEntry { span, marker: SyntaxMarker::AddedColumnOptions });
                push(&mut out, Token::LParen);
                for (n, option) in options.into_iter().enumerate() {
                    if n > 0 {
                        push(&mut out, Token::Comma);
                    }
                    let quote = option.name.quote_style;
                    push(&mut out, Token::make_word(&option.name.value, quote));
                    push(&mut out, Token::Comma);
                    push(&mut out, Token::SingleQuotedString(option.value));
                }
                push(&mut out, Token::RParen);
                push(&mut out, Token::RParen);
                copied = last + 1;
                at = close;
                break;
            }
            at += 1;
        }
        k = at.max(k + 1);
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}
