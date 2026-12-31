//! `func_expr_common_subexpr` as a FROM item (gram.y `func_table` takes any `func_expr_windowless`).
//!
//! sqlparser reads a FROM item as `name(args)`, so `CAST(x AS t)`, `SUBSTRING(x FROM n)` and the like
//! are wrapped as `"<FROM_EXPR_PLACEHOLDER>"(CAST(x AS t))` backed by a typed
//! [`crate::table_layout::SyntaxMarker::FromExpr`] entry keyed by its source span.
//! The same walk over FROM lists quotes a `SET` written as an item's alias.
use sqlparser::tokenizer::{Span, Token, TokenWithSpan, Word};

use crate::table_layout::{SyntaxMarker, SyntaxMarkerEntry, FROM_EXPR_PLACEHOLDER};

const FORMS: &[&str] = &[
    "CAST", "COALESCE", "EXTRACT", "GREATEST", "JSON", "JSON_ARRAY", "JSON_EXISTS", "JSON_OBJECT", "JSON_QUERY",
    "JSON_SCALAR", "JSON_SERIALIZE", "JSON_VALUE", "LEAST", "NORMALIZE", "NULLIF", "OVERLAY", "POSITION", "SUBSTRING",
    "TREAT", "TRIM", "XMLCONCAT", "XMLELEMENT", "XMLEXISTS", "XMLFOREST", "XMLPARSE", "XMLPI", "XMLROOT",
    "XMLSERIALIZE",
];

/// One level of parentheses or brackets.
#[derive(Clone, Copy, Default)]
struct Level {
    /// Arguments of a call in which `FROM` is part of the syntax, not a clause.
    from_is_argument: bool,
    in_from_list: bool,
    /// Opened by a FROM item (a sub-query or join) or after its name (function arguments).
    closes_item: bool,
}

fn bare(t: &TokenWithSpan) -> Option<String> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

fn close_of(sig: &[usize], toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for &i in &sig[open..] {
        match toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn synth(token: Token, span: Span) -> TokenWithSpan {
    TokenWithSpan { token, span }
}

/// Wrap every such FROM item; the tokens are otherwise unchanged.
pub(crate) fn mark(toks: &[TokenWithSpan], syntax_markers: &mut Vec<SyntaxMarkerEntry>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word_at = |k: usize| sig.get(k).and_then(|&i| bare(&toks[i]));
    // Token indexes before which a wrapper opens, and after which one closes.
    let mut opens: Vec<usize> = Vec::new();
    let mut closes: Vec<usize> = Vec::new();
    let mut levels = vec![Level::default()];
    let mut at_item = false;
    let mut merging = false;
    // The previous token ends a FROM item, so a following `SET` is its alias (gram.y `alias_clause`
    // takes the unreserved keyword; `UPDATE t SET` has no FROM list before it).
    let mut after_item = false;
    let mut set_aliases: Vec<usize> = Vec::new();
    for (k, &i) in sig.iter().enumerate() {
        let was_at_item = std::mem::take(&mut at_item);
        let was_after_item = std::mem::take(&mut after_item);
        let Some(level) = levels.last_mut() else { break };
        let previous = k.checked_sub(1).and_then(word_at);
        match &toks[i].token {
            Token::LParen => {
                let from_is_argument = matches!(previous.as_deref(), Some("EXTRACT" | "OVERLAY" | "SUBSTRING" | "TRIM"));
                levels.push(Level { from_is_argument, in_from_list: was_at_item, closes_item: was_at_item || was_after_item });
                at_item = was_at_item;
            }
            // The commas of `ARRAY[..]` and of subscripts separate no FROM items.
            Token::LBracket => levels.push(Level::default()),
            Token::RBracket => {
                if levels.len() > 1 {
                    levels.pop();
                }
            }
            Token::RParen => {
                if levels.len() > 1 {
                    after_item = levels.pop().is_some_and(|l| l.closes_item);
                }
            }
            Token::Comma => at_item = level.in_from_list,
            Token::SemiColon => {
                level.in_from_list = false;
                merging = false;
            }
            // A qualified item name.
            Token::Period => at_item = was_after_item,
            Token::Word(w) if w.quote_style.is_none() => {
                let word = w.value.to_ascii_uppercase();
                let next_is_paren = sig.get(k + 1).is_some_and(|&j| matches!(toks[j].token, Token::LParen));
                let collation_for = word == "COLLATION" && word_at(k + 1).as_deref() == Some("FOR");
                let open = if collation_for { k + 2 } else { k + 1 };
                // `s.substring(..)` calls the function of that schema, not the special syntax.
                let qualified = k.checked_sub(1).and_then(|p| sig.get(p)).is_some_and(|&j| matches!(toks[j].token, Token::Period));
                if was_at_item && !qualified && ((next_is_paren && FORMS.contains(&word.as_str())) || collation_for) {
                    if let Some(end) = sig.get(open).and_then(|_| close_of(&sig, toks, open)) {
                        opens.push(i);
                        closes.push(end);
                    }
                    continue;
                }
                if word == "SET" && was_after_item && level.in_from_list {
                    set_aliases.push(i);
                    continue;
                }
                match word.as_str() {
                    // `IS DISTINCT FROM x`, and the partition bound `FOR VALUES FROM (..)`.
                    "FROM" if !level.from_is_argument && !matches!(previous.as_deref(), Some("DISTINCT" | "VALUES")) => {
                        level.in_from_list = true;
                        at_item = true;
                    }
                    "MERGE" => merging = true,
                    // Elsewhere `USING` takes an expression (`ALTER COLUMN .. TYPE`, `CREATE POLICY`).
                    "JOIN" | "USING" if word == "JOIN" || level.in_from_list || merging => {
                        level.in_from_list = true;
                        at_item = true;
                    }
                    "LATERAL" => at_item = was_at_item,
                    // The second word of `COLLATION FOR (..)` as an item.
                    "FOR" if previous.as_deref() == Some("COLLATION") => {}
                    "SELECT" | "VALUES" | "WHERE" | "GROUP" | "HAVING" | "ORDER" | "WINDOW" | "LIMIT" | "OFFSET"
                    | "UNION" | "INTERSECT" | "EXCEPT" | "RETURNING" | "SET" | "FOR" => level.in_from_list = false,
                    _ => after_item = was_at_item,
                }
            }
            Token::Word(_) => after_item = was_at_item,
            _ => {}
        }
    }
    if opens.is_empty() && set_aliases.is_empty() {
        return toks.to_vec();
    }
    let mut out = Vec::with_capacity(toks.len() + 3 * opens.len());
    for (i, t) in toks.iter().enumerate() {
        if opens.contains(&i) {
            // Use a zero-width synthetic span so the wrapper marker never collides with inner
            // keyword markers (`Xml`, `SqlJson`, `JsonCtorUnique`, `JsonOutputFormat`) on `t.span`.
            let wrap_span = Span::new(t.span.start, t.span.start);
            syntax_markers.push(SyntaxMarkerEntry { span: wrap_span, marker: SyntaxMarker::FromExpr });
            let marker = Word {
                value: FROM_EXPR_PLACEHOLDER.to_string(),
                quote_style: Some('"'),
                keyword: sqlparser::keywords::Keyword::NoKeyword,
            };
            out.push(synth(Token::Word(marker), wrap_span));
            out.push(synth(Token::LParen, wrap_span));
        }
        match &t.token {
            Token::Word(w) if set_aliases.contains(&i) => {
                let alias = Word {
                    value: w.value.to_ascii_lowercase(),
                    quote_style: Some('"'),
                    keyword: sqlparser::keywords::Keyword::NoKeyword,
                };
                out.push(synth(Token::Word(alias), t.span));
            }
            _ => out.push(t.clone()),
        }
        for _ in closes.iter().filter(|&&end| end == i) {
            out.push(synth(Token::RParen, t.span));
        }
    }
    out
}
