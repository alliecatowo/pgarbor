//! ALTER COLUMN expression, identity, storage, options, CLUSTER, INHERIT, and OF TYPE rewrites.

use super::*;
use crate::table_layout::{AlterOpEntry, AlterOpMarker, IdentityAlterItem};

/// Placeholder identifier emitted for `ALTER TABLE` subcommands that `sqlparser` cannot represent
/// directly. The binder recognizes it only when its exact [`Span`] appears in
/// `TableLayout::alter_ops`, so user SQL with the same spelling cannot collide.
pub(super) const ALTER_PLACEHOLDER: &str = "pgarbor_alter_op";

/// `VALIDATE CONSTRAINT "<placeholder>"`, which stands for a subcommand sqlparser lacks.
pub(super) fn marked_subcommand(span: Span) -> Vec<TokenWithSpan> {
    let space = || TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
    vec![
        TokenWithSpan::new(Token::make_keyword("VALIDATE"), span),
        space(),
        TokenWithSpan::new(Token::make_keyword("CONSTRAINT"), span),
        space(),
        alter_marker(ALTER_PLACEHOLDER, span),
    ]
}

/// Does a subcommand of `ALTER TABLE` start at token `i`: after a comma or after the table's name?
pub(super) fn starts_subcommand(toks: &[TokenWithSpan], i: usize) -> bool {
    let word = |k: usize, w: &str| toks.get(k).and_then(|t| bare_word(&t.token)).as_deref() == Some(w);
    let before: Vec<usize> = (0..i).filter(|&k| !matches!(toks[k].token, Token::Whitespace(_))).collect();
    let starts_list = || {
        let mut k = 2;
        if before.get(k).is_some_and(|&t| word(t, "IF")) {
            k += 2;
        }
        if before.get(k).is_some_and(|&t| word(t, "ONLY")) {
            k += 1;
        }
        k += 1;
        while before.get(k).is_some_and(|&t| matches!(toks[t].token, Token::Period)) {
            k += 2;
        }
        if before.get(k).is_some_and(|&t| matches!(toks[t].token, Token::Mul)) {
            k += 1;
        }
        k == before.len()
    };
    before.last().is_some_and(|&t| matches!(toks[t].token, Token::Comma)) || starts_list()
}

/// A possibly qualified name that ends a subcommand, from token `at`: its text and last token.
pub(super) fn subcommand_name(toks: &[TokenWithSpan], at: usize) -> Option<(usize, String)> {
    let mut last = at;
    let mut name = String::new();
    loop {
        let Token::Word(w) = &toks.get(last)?.token else { return None };
        name.push_str(&w.to_string());
        match next_significant(toks, last + 1).filter(|&k| matches!(toks.get(k).map(|t| &t.token), Some(Token::Period))) {
            Some(dot) => {
                name.push('.');
                last = next_significant(toks, dot + 1)?;
            }
            None => break,
        }
    }
    ends_subcommand(toks, last).then_some((last, name))
}

/// Is token `last` the last one of its subcommand?
pub(super) fn ends_subcommand(toks: &[TokenWithSpan], last: usize) -> bool {
    next_significant(toks, last + 1)
        .and_then(|k| toks.get(k))
        .is_none_or(|t| matches!(t.token, Token::Comma | Token::SemiColon | Token::EOF))
}

/// `OF type`, `NOT OF` or `SET WITHOUT OIDS` as a whole subcommand starting at token `i`.
pub(super) fn of_type_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>, AlterOpEntry)> {
    let word = |k: usize, w: &str| toks.get(k).and_then(|t| bare_word(&t.token)).as_deref() == Some(w);
    if !(word(i, "OF") || word(i, "NOT") || word(i, "SET")) || !starts_subcommand(toks, i) {
        return None;
    }
    let next = next_significant(toks, i + 1)?;
    let (last, marker) = if word(i, "OF") {
        let (last, name) = subcommand_name(toks, next)?;
        (last, AlterOpMarker::OfType(Some(name)))
    } else if word(i, "NOT") && word(next, "OF") {
        (next, AlterOpMarker::OfType(None))
    } else if word(i, "SET") && word(next, "WITHOUT") {
        (next_significant(toks, next + 1).filter(|&k| word(k, "OIDS"))?, AlterOpMarker::WithoutOids)
    } else {
        return None;
    };
    let span = toks[i].span;
    ends_subcommand(toks, last).then(|| (last, marked_subcommand(span), AlterOpEntry { span, marker }))
}

pub(super) fn alter_marker(name: &str, span: Span) -> TokenWithSpan {
    TokenWithSpan::new(Token::Word(Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), span)
}

/// `ALTER [COLUMN] c {SET | RESET} (..)` with `ALTER` at token `i` (see [`expression_alter_at`]).
pub(super) fn column_options_at(toks: &[TokenWithSpan], i: usize, src: &SourceMap) -> Result<Option<(usize, Vec<TokenWithSpan>, AlterOpEntry)>> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let head = || -> Option<(usize, usize, usize)> {
        if !word(i, "ALTER") {
            return None;
        }
        let mut column = next_significant(toks, i + 1)?;
        if word(column, "COLUMN") {
            column = next_significant(toks, column + 1)?;
        }
        if !matches!(toks[column].token, Token::Word(_)) {
            return None;
        }
        let verb = next_significant(toks, column + 1)?;
        let open = next_significant(toks, verb + 1)?;
        ((word(verb, "SET") || word(verb, "RESET")) && matches!(toks[open].token, Token::LParen)).then_some((verb, open, column))
    };
    let Some((verb, open, _)) = head() else { return Ok(None) };
    let mut depth = 0usize;
    let close = (open..toks.len()).find(|&k| {
        match toks[k].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth == 0
    });
    let Some(close) = close else { return Ok(None) };
    let reset = word(verb, "RESET");
    let items = crate::parser_extra::column_option_list(toks[open..=close].to_vec(), src)?;
    let span = toks[verb].span;
    let mut out = toks[i..verb].to_vec();
    out.push(TokenWithSpan::new(Token::make_keyword("SET"), span));
    out.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
    out.push(alter_marker(ALTER_PLACEHOLDER, span));
    Ok(Some((close, out, AlterOpEntry { span, marker: AlterOpMarker::ColumnOptions { reset, items } })))
}

/// `CLUSTER ON index` or `SET WITHOUT CLUSTER` starting at token `i`.
pub(super) fn cluster_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>, AlterOpEntry)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let first = next_significant(toks, i + 1)?;
    let (last, marker) = if word(i, "CLUSTER") && word(first, "ON") {
        let index = next_significant(toks, first + 1)?;
        let Token::Word(w) = &toks[index].token else { return None };
        (index, AlterOpMarker::Cluster(Some((w.value.clone(), w.quote_style.is_some()))))
    } else if word(i, "SET") && word(first, "WITHOUT") {
        let cluster = next_significant(toks, first + 1).filter(|&k| word(k, "CLUSTER"))?;
        (cluster, AlterOpMarker::Cluster(None))
    } else {
        return None;
    };
    let span = toks[i].span;
    Some((last, marked_subcommand(span), AlterOpEntry { span, marker }))
}

/// `[NO] INHERIT parent` as a whole subcommand of a list, starting at token `i`.
pub(super) fn inherit_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>, AlterOpEntry)> {
    let word = |k: usize, w: &str| toks.get(k).and_then(|t| bare_word(&t.token)).as_deref() == Some(w);
    let no = word(i, "NO");
    let keyword = if no { next_significant(toks, i + 1)? } else { i };
    if !word(keyword, "INHERIT") {
        return None;
    }
    if !starts_subcommand(toks, i) {
        return None;
    }
    let (last, parent) = subcommand_name(toks, next_significant(toks, keyword + 1)?)?;
    let span = toks[i].span;
    Some((last, marked_subcommand(span), AlterOpEntry { span, marker: AlterOpMarker::Inherit { inherit: !no, parent } }))
}

/// Rewrite the expression subcommands of `ALTER TABLE` into placeholder tokens backed by typed
/// [`AlterOpEntry`] records. Every other statement is unchanged.
pub(super) fn mark_expression_alters(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<(Vec<TokenWithSpan>, Vec<AlterOpEntry>)> {
    let head: Vec<String> = toks.iter().filter_map(|t| bare_word(&t.token)).take(2).collect();
    if !matches!(head.as_slice(), [a, b] if a == "ALTER" && b == "TABLE") {
        return Ok((toks.to_vec(), Vec::new()));
    }
    let toks = &crate::added_column_options::mark(toks, src, syntax_markers)?;
    let mut out = Vec::with_capacity(toks.len());
    let mut entries = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let marked = match column_options_at(toks, i, src)? {
            Some(marked) => Some(marked),
            None => expression_alter_at(toks, i)
                .or_else(|| cluster_alter_at(toks, i))
                .or_else(|| inherit_alter_at(toks, i))
                .or_else(|| of_type_alter_at(toks, i))
                .or_else(|| identity_alter_at(toks, i)),
        };
        match marked {
            Some((last, replacement, entry)) => {
                out.extend(replacement);
                entries.push(entry);
                i = last + 1;
            }
            None => {
                out.push(toks[i].clone());
                i += 1;
            }
        }
    }
    Ok((out, entries))
}

fn signed_number_text(toks: &[TokenWithSpan], first: usize, last: usize) -> String {
    let mut s = String::new();
    if first != last {
        match toks[first].token {
            Token::Minus => s.push('-'),
            Token::Plus => s.push('+'),
            _ => {}
        }
    }
    if let Token::Number(n, _) = &toks[last].token {
        s.push_str(n);
    }
    s
}

/// For `ALTER [COLUMN] c SET EXPRESSION AS`, `ALTER [COLUMN] c DROP EXPRESSION [IF EXISTS]`,
/// `DROP IDENTITY [IF EXISTS]`, `SET STATISTICS n`, `SET STORAGE mode`, or `SET COMPRESSION method`
/// with `ALTER` at token `i`: the last token replaced, the replacement tokens, and the typed entry.
pub(super) fn expression_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>, AlterOpEntry)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    if !word(i, "ALTER") {
        return None;
    }
    let mut j = next_significant(toks, i + 1)?;
    if word(j, "COLUMN") {
        j = next_significant(toks, j + 1)?;
    }
    if !matches!(toks[j].token, Token::Word(_)) {
        return None;
    }
    let verb = next_significant(toks, j + 1)?;
    let object = next_significant(toks, verb + 1)?;
    let span = toks[verb].span;
    // `ALTER [COLUMN] c ` stays; only the subcommand from the verb on is rewritten.
    let prefixed = |marker: AlterOpMarker| -> (Vec<TokenWithSpan>, AlterOpEntry) {
        let mut out: Vec<TokenWithSpan> = toks[i..verb].to_vec();
        out.push(TokenWithSpan::new(Token::make_keyword("SET"), span));
        out.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
        out.push(alter_marker(ALTER_PLACEHOLDER, span));
        (out, AlterOpEntry { span, marker })
    };
    if word(verb, "SET") && word(object, "STATISTICS") {
        // `SET STATISTICS SignedIconst`: an optional sign, then the number.
        let first = next_significant(toks, object + 1)?;
        let last = if matches!(toks[first].token, Token::Minus) { next_significant(toks, first + 1)? } else { first };
        if !matches!(toks[last].token, Token::Number(_, _)) {
            return None;
        }
        let (replacement, entry) = prefixed(AlterOpMarker::SetStatistics(signed_number_text(toks, first, last)));
        return Some((last, replacement, entry));
    }
    if word(verb, "SET") && word(object, "STORAGE") {
        // `SET STORAGE mode`: only the five storage words are rewritten; anything else stays a syntax error.
        let mode = next_significant(toks, object + 1)?;
        let name = match &toks[mode].token {
            Token::Word(w) => w.value.to_ascii_lowercase(),
            _ => return None,
        };
        if !matches!(name.as_str(), "plain" | "external" | "extended" | "main" | "default") {
            return None;
        }
        let (replacement, entry) = prefixed(AlterOpMarker::SetStorage(name));
        return Some((mode, replacement, entry));
    }
    if word(verb, "SET") && word(object, "COMPRESSION") {
        // `SET COMPRESSION ColId | DEFAULT`: the binder checks the name.
        let method = next_significant(toks, object + 1)?;
        let name = match &toks[method].token {
            Token::Word(w) if w.quote_style.is_some() => w.value.clone(),
            Token::Word(w) => w.value.to_ascii_lowercase(),
            _ => return None,
        };
        let (replacement, entry) = prefixed(AlterOpMarker::SetCompression(name));
        return Some((method, replacement, entry));
    }
    if word(verb, "SET") && word(object, "EXPRESSION") {
        let as_kw = next_significant(toks, object + 1)?;
        if !word(as_kw, "AS") {
            return None;
        }
        // The parenthesized expression after `AS` stays, so sqlparser parses `<placeholder>(expr)`.
        let (replacement, entry) = prefixed(AlterOpMarker::SetExpression);
        return Some((as_kw, replacement, entry));
    }
    if word(verb, "DROP") && (word(object, "EXPRESSION") || word(object, "IDENTITY")) {
        let identity = word(object, "IDENTITY");
        let mut last = object;
        let mut missing_ok = false;
        if let Some(if_kw) = next_significant(toks, object + 1).filter(|&k| word(k, "IF"))
            && let Some(exists) = next_significant(toks, if_kw + 1).filter(|&k| word(k, "EXISTS")) {
                last = exists;
                missing_ok = true;
            }
        let marker = if identity {
            AlterOpMarker::DropIdentity { missing_ok }
        } else {
            AlterOpMarker::DropExpression { missing_ok }
        };
        let (replacement, entry) = prefixed(marker);
        return Some((last, replacement, entry));
    }
    None
}

/// The index of the next significant token after `from` when it is the word `w` (else `from`).
pub(super) fn opt_word(toks: &[TokenWithSpan], from: usize, w: &str) -> usize {
    match next_significant(toks, from + 1) {
        Some(n) if bare_word(&toks[n].token).as_deref() == Some(w) => n,
        _ => from,
    }
}

/// The index of the next significant token after `from`, when it is the number `[+|-]n` (its first
/// and last token indexes).
pub(super) fn number_span(toks: &[TokenWithSpan], from: usize) -> Option<(usize, usize)> {
    let first = next_significant(toks, from)?;
    let last = if matches!(toks[first].token, Token::Minus | Token::Plus) { next_significant(toks, first + 1)? } else { first };
    matches!(toks[last].token, Token::Number(_, _)).then_some((first, last))
}

/// One identity item of `ALTER COLUMN c` (PG `alter_identity_column_option`) starting at token `k`.
/// Returns the index of the item's last token and its typed [`IdentityAlterItem`].
pub(super) fn identity_item_at(toks: &[TokenWithSpan], k: usize) -> Option<(usize, IdentityAlterItem)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let set = word(k, "SET");
    if !set && !word(k, "RESTART") {
        return None;
    }
    let head = if set { next_significant(toks, k + 1)? } else { k };
    let (last, item) = if !set {
        let last = opt_word(toks, head, "WITH");
        match number_span(toks, last + 1) {
            Some((first, end)) => (end, IdentityAlterItem::Restart(Some(signed_number_text(toks, first, end)))),
            None if last == head => (head, IdentityAlterItem::Restart(None)),
            None => return None,
        }
    } else {
        match bare_word(&toks[head].token)?.as_str() {
            "GENERATED" => {
                let kind = next_significant(toks, head + 1)?;
                if word(kind, "ALWAYS") {
                    (kind, IdentityAlterItem::Always)
                } else if word(kind, "BY") {
                    let default = next_significant(toks, kind + 1)?;
                    if !word(default, "DEFAULT") {
                        return None;
                    }
                    (default, IdentityAlterItem::ByDefault)
                } else {
                    return None;
                }
            }
            "INCREMENT" | "START" => {
                let inc = word(head, "INCREMENT");
                let last = opt_word(toks, head, if inc { "BY" } else { "WITH" });
                let (first, end) = number_span(toks, last + 1)?;
                let text = signed_number_text(toks, first, end);
                (end, if inc { IdentityAlterItem::Increment(text) } else { IdentityAlterItem::Start(text) })
            }
            "MINVALUE" | "MAXVALUE" | "CACHE" => {
                let kw = bare_word(&toks[head].token)?;
                let (first, end) = number_span(toks, head + 1)?;
                let text = signed_number_text(toks, first, end);
                let item = match kw.as_str() {
                    "MINVALUE" => IdentityAlterItem::MinValue(text),
                    "MAXVALUE" => IdentityAlterItem::MaxValue(text),
                    _ => IdentityAlterItem::Cache(text),
                };
                (end, item)
            }
            "CYCLE" => (head, IdentityAlterItem::Cycle),
            "NO" => {
                let what = next_significant(toks, head + 1)?;
                let item = match bare_word(&toks[what].token)?.as_str() {
                    "CYCLE" => IdentityAlterItem::NoCycle,
                    "MINVALUE" => IdentityAlterItem::NoMinValue,
                    "MAXVALUE" => IdentityAlterItem::NoMaxValue,
                    _ => return None,
                };
                (what, item)
            }
            _ => return None,
        }
    };
    Some((last, item))
}

/// For `ALTER [COLUMN] c SET GENERATED ...`, `ALTER [COLUMN] c SET <sequence option>` and `ALTER
/// [COLUMN] c RESTART` (one or more items, see [`identity_item_at`]) with `ALTER` at token `i`: the
/// index of the last token replaced, the replacement tokens, and the typed [`AlterOpEntry`].
pub(super) fn identity_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>, AlterOpEntry)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    if !word(i, "ALTER") {
        return None;
    }
    let mut j = next_significant(toks, i + 1)?;
    if word(j, "COLUMN") {
        j = next_significant(toks, j + 1)?;
    }
    if !matches!(toks[j].token, Token::Word(_)) {
        return None;
    }
    let mut last = j;
    let mut items = Vec::new();
    while let Some(next) = next_significant(toks, last + 1) {
        match identity_item_at(toks, next) {
            Some((end, item)) => {
                items.push(item);
                last = end;
            }
            None => break,
        }
    }
    if items.is_empty() {
        return None;
    }
    let span = toks[i].span;
    let mut replacement: Vec<TokenWithSpan> = toks[i..=j].to_vec();
    replacement.push(TokenWithSpan::new(Token::make_keyword("SET"), span));
    replacement.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
    replacement.push(alter_marker(ALTER_PLACEHOLDER, span));
    Some((last, replacement, AlterOpEntry { span, marker: AlterOpMarker::IdentityAlter(items) }))
}

/// `FROM f(..) AS (a int, b text)`: PG's `func_alias_clause` allows a column definition list without
/// an alias name, and the range entry is then called after the function. sqlparser needs the name, so
/// the function's own is written in.
pub(super) fn unnamed_column_definition_alias(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word_at = |n: usize| match &toks[sig[n]].token {
        Token::Word(w) => Some(w),
        _ => None,
    };
    let mut names: Vec<(usize, TokenWithSpan)> = Vec::new();
    // Matching `(` of every `)`, by significant-token number.
    let mut open = Vec::new();
    let mut opener = std::collections::HashMap::new();
    // The innermost `(` around each significant token. The members of `ROWS FROM (..)` take a
    // column definition list without an alias name, so none is written directly inside its parens.
    let mut enclosing = Vec::with_capacity(sig.len());
    let rows_from: std::collections::HashSet<usize> =
        (0..toks.len()).filter_map(|i| rows_from_at(&toks, i)).map(|(open, _)| open).collect();
    for n in 0..sig.len() {
        enclosing.push(open.last().copied());
        match toks[sig[n]].token {
            Token::LParen => open.push(n),
            Token::RParen => {
                if let Some(o) = open.pop() {
                    opener.insert(n, o);
                }
            }
            _ => {}
        }
    }
    for n in 1..sig.len().saturating_sub(3) {
        if !word_at(n).is_some_and(|w| w.keyword == Keyword::AS) || toks[sig[n + 1]].token != Token::LParen {
            continue;
        }
        // A column definition starts with a name and a type; a query does not.
        let defines_columns = word_at(n + 2).is_some_and(|w| {
            !matches!(
                w.keyword,
                Keyword::SELECT | Keyword::WITH | Keyword::VALUES | Keyword::TABLE | Keyword::INSERT
                    | Keyword::UPDATE | Keyword::DELETE | Keyword::MERGE
            )
        }) && word_at(n + 3).is_some();
        let Some(&paren) = opener.get(&(n - 1)) else { continue };
        if !defines_columns || paren == 0 || word_at(paren - 1).is_none() {
            continue;
        }
        let mut first = paren - 1;
        while first >= 2 && toks[sig[first - 1]].token == Token::Period {
            first -= 2;
        }
        let in_from = first > 0
            && !enclosing[first].is_some_and(|p| rows_from.contains(&sig[p]))
            && (toks[sig[first - 1]].token == Token::Comma
                || word_at(first - 1).is_some_and(|w| matches!(w.keyword, Keyword::FROM | Keyword::JOIN | Keyword::LATERAL)));
        if in_from {
            names.push((sig[n] + 1, toks[sig[paren - 1]].clone()));
        }
    }
    for (at, name) in names.into_iter().rev() {
        let space = TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), name.span);
        toks.splice(at..at, [space.clone(), name, space]);
    }
    toks
}
