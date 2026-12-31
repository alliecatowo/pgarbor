//! `RETURNING WITH (OLD AS o, NEW AS n) items` (PostgreSQL 18 gram.y `returning_with_clause`), which
//! sqlparser 0.63 does not read. The option list becomes leading items of the RETURNING list, one
//! `"<RETURNING_ALIAS_PLACEHOLDER>".OLD.o` per option backed by a typed
//! [`crate::table_layout::SyntaxMarker::ReturningAlias`] entry keyed by its source span.
use pgarbor_common::Result;
use sqlparser::ast::{Expr, Ident, SelectItem};
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::diag;
use crate::source::SourceMap;
use crate::strict_check::colid;
use crate::table_layout::{SyntaxMarker, SyntaxMarkerEntry, TableLayout, RETURNING_ALIAS_PLACEHOLDER};

fn is_word(t: Option<&TokenWithSpan>, word: &str) -> bool {
    matches!(t.map(|t| &t.token), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
}

/// Rewrite every `RETURNING WITH (...)` option list (module docs).
pub fn mark_returning_options(
    toks: Vec<TokenWithSpan>,
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let sig_toks: Vec<&TokenWithSpan> = sig.iter().map(|&i| &toks[i]).collect();
    // (first token replaced, last token replaced, replacement)
    let mut edits: Vec<(usize, usize, Vec<TokenWithSpan>)> = Vec::new();
    for k in 0..sig_toks.len() {
        let open = matches!(sig_toks.get(k + 2).map(|t| &t.token), Some(Token::LParen));
        if !(is_word(sig_toks.get(k).copied(), "RETURNING") && is_word(sig_toks.get(k + 1).copied(), "WITH") && open) {
            continue;
        }
        let unexpected = |at: usize| match sig_toks.get(at) {
            Some(t) if !matches!(t.token, Token::EOF) => {
                let text = match (src.byte_offset(t.span.start), src.byte_offset(t.span.end)) {
                    (Some(s), Some(e)) => src.slice(s, e),
                    _ => "",
                };
                diag::syntax_error_near(text, src.char_pos(t.span.start))
            }
            _ => diag::syntax_error_eof(src.end_pos()),
        };
        let mut out: Vec<TokenWithSpan> = Vec::new();
        let mut at = k + 3;
        loop {
            let which = sig_toks.get(at).copied();
            let (Some(option), true) = (which, is_word(which, "OLD") || is_word(which, "NEW")) else {
                return Err(unexpected(at));
            };
            if !is_word(sig_toks.get(at + 1).copied(), "AS") {
                return Err(unexpected(at + 1));
            }
            let end = colid(&sig_toks, at + 2, src)?;
            let marker = Word {
                value: RETURNING_ALIAS_PLACEHOLDER.to_string(),
                quote_style: Some('"'),
                keyword: sqlparser::keywords::Keyword::NoKeyword,
            };
            syntax_markers.push(SyntaxMarkerEntry { span: option.span, marker: SyntaxMarker::ReturningAlias });
            out.push(TokenWithSpan::new(Token::Word(marker), option.span));
            out.push(TokenWithSpan::new(Token::Period, option.span));
            out.push(option.clone());
            out.push(TokenWithSpan::new(Token::Period, option.span));
            out.extend(sig_toks.get(at + 2).map(|t| (*t).clone()));
            out.push(TokenWithSpan::new(Token::Comma, option.span));
            at = end + 1;
            match sig_toks.get(end).map(|t| &t.token) {
                Some(Token::Comma) => {}
                Some(Token::RParen) => break,
                _ => return Err(unexpected(end)),
            }
        }
        edits.push((sig[k + 1], sig[at - 1], out));
    }
    if edits.is_empty() {
        return Ok(toks);
    }
    let mut out = Vec::with_capacity(toks.len() + 8 * edits.len());
    let mut from = 0;
    for (first, last, replacement) in edits {
        out.extend_from_slice(&toks[from..first]);
        out.extend(replacement);
        from = last + 1;
    }
    out.extend_from_slice(&toks[from..]);
    Ok(out)
}

/// One `OLD AS alias` / `NEW AS alias` option.
pub struct ReturningOption<'a> {
    /// The keyword as written (its span is the option's position).
    pub keyword: &'a Ident,
    pub alias: &'a Ident,
}

impl ReturningOption<'_> {
    pub fn is_old(&self) -> bool {
        self.keyword.value.eq_ignore_ascii_case("OLD")
    }
}

/// Split a RETURNING list into its WITH options and the items proper.
pub fn split_options<'a>(items: &'a [SelectItem], layout: Option<&TableLayout>) -> (Vec<ReturningOption<'a>>, &'a [SelectItem]) {
    let options: Vec<ReturningOption<'a>> = items
        .iter()
        .map_while(|item| match item {
            SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => match parts.as_slice() {
                [marker, keyword, alias]
                    if layout.is_some_and(|l| l.syntax_marker(marker.span) == Some(&SyntaxMarker::ReturningAlias)) =>
                {
                    Some(ReturningOption { keyword, alias })
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    let rest = &items[options.len()..];
    (options, rest)
}
