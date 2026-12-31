//! Constraint ordering, ON CONFLICT targets/expressions/WHERE, and qualified function names.

use super::*;
use crate::table_layout::{
    SyntaxMarker, SyntaxMarkerEntry, CONFLICT_EXPR_PLACEHOLDER, CONFLICT_NO_TARGET_PLACEHOLDER,
    CONFLICT_TARGET_PLACEHOLDER, CONFLICT_WHERE_PLACEHOLDER,
};

/// gram.y `ConstraintAttributeSpec` takes `NOT VALID` among the other attributes in any order, but sqlparser
/// reads `NOT VALID` only after a whole table constraint. In an ALTER TABLE action, a `NOT VALID` that is
/// followed by another attribute (`NOT VALID NOT ENFORCED`) moves to the end of its action, where sqlparser
/// reads it.
pub(super) fn not_valid_last(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return toks;
    }
    let attribute_after = |k: usize| {
        matches!(word(k).as_deref(), Some("NOT" | "ENFORCED" | "DEFERRABLE" | "INITIALLY" | "DEFERRED" | "IMMEDIATE"))
    };
    // The first action follows `ALTER TABLE [IF EXISTS] [ONLY] name [*]`, where name may be `ONLY (name)`.
    let mut action = {
        let is = |j: usize, t: fn(&Token) -> bool| sig.get(j).is_some_and(|&i| t(&toks[i].token));
        let mut j = 2;
        if word(j).as_deref() == Some("IF") && word(j + 1).as_deref() == Some("EXISTS") {
            j += 2;
        }
        let only = word(j).as_deref() == Some("ONLY");
        if only {
            j += 1;
        }
        if only && is(j, |t| matches!(t, Token::LParen)) {
            let mut depth = 0i32;
            while j < sig.len() {
                match toks[sig[j]].token {
                    Token::LParen => depth += 1,
                    Token::RParen => depth -= 1,
                    _ => {}
                }
                j += 1;
                if depth == 0 {
                    break;
                }
            }
        } else {
            j += 1;
            while is(j, |t| matches!(t, Token::Period)) {
                j += 2;
            }
        }
        if is(j, |t| matches!(t, Token::Mul)) {
            j += 1;
        }
        j
    };
    // Each (start, end) pair in significant tokens: `NOT VALID` at start, the action's end token at end.
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut k = 0;
    // Constraint attributes stand outside every parenthesis; `NOT valid` inside one is an expression.
    let mut level = 0i32;
    while k + 2 < sig.len() {
        match toks[sig[k]].token {
            Token::LParen => level += 1,
            Token::RParen => level -= 1,
            Token::Comma if level == 0 => action = k + 1,
            _ => {}
        }
        // Only ADD CONSTRAINT and ALTER CONSTRAINT actions take constraint attributes. In `ALTER COLUMN c TYPE t
        // USING NOT c NOT IN (...)` the `NOT c` is an expression, and it stays where it is.
        let constraint_action = (word(action).as_deref() == Some("ADD") && word(action + 1).as_deref() != Some("COLUMN"))
            || (word(action).as_deref() == Some("ALTER") && word(action + 1).as_deref() == Some("CONSTRAINT"));
        let not_valid = word(k).as_deref() == Some("NOT") && word(k + 1).as_deref() == Some("VALID");
        if level == 0 && not_valid && constraint_action && attribute_after(k + 2) {
            let mut depth = 0i32;
            let mut end = k + 2;
            while end < sig.len() {
                match &toks[sig[end]].token {
                    Token::LParen => depth += 1,
                    Token::RParen if depth == 0 => break,
                    Token::RParen => depth -= 1,
                    Token::Comma | Token::SemiColon if depth == 0 => break,
                    _ => {}
                }
                end += 1;
            }
            moves.push((k, k + 1, end));
            k = end;
        } else {
            k += 1;
        }
    }
    if moves.is_empty() {
        return toks;
    }
    // Insert each moved pair before the token that ends its action (`sig.len()` = end of the statement).
    let mut skip = vec![false; sig.len()];
    let mut insert_before: Vec<Vec<(usize, usize)>> = vec![Vec::new(); sig.len() + 1];
    for (start, valid, end) in moves {
        skip[start] = true;
        skip[valid] = true;
        insert_before[end].push((start, valid));
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let space = |span| TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
    for (p, &i) in sig.iter().enumerate() {
        for &(start, valid) in &insert_before[p] {
            out.push(space(toks[i].span));
            out.push(toks[sig[start]].clone());
            out.push(space(toks[i].span));
            out.push(toks[sig[valid]].clone());
        }
        if !skip[p] {
            out.push(toks[i].clone());
        }
    }
    for &(start, valid) in &insert_before[sig.len()] {
        out.push(space(toks[sig[sig.len() - 1]].span));
        out.push(toks[sig[start]].clone());
        out.push(space(toks[sig[sig.len() - 1]].span));
        out.push(toks[sig[valid]].clone());
    }
    out
}

/// Insert a [`SyntaxMarker::ConflictNoTarget`] placeholder inference list into every `ON CONFLICT DO UPDATE`
/// of an INSERT that has none, keyed by the `ON` keyword's exact `Span`.
pub(super) fn mark_conflict_without_target(
    toks: &[TokenWithSpan],
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let is_insert = has_insert(toks);
    if !is_insert {
        return toks.to_vec();
    }
    // (conflict token index, ON token span) for each bare `ON CONFLICT DO UPDATE`.
    let mut sites: Vec<(usize, Span)> = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(do_kw) = next_significant(toks, conflict + 1) else { continue };
        if bare_word(&toks[do_kw].token).as_deref() != Some("DO") {
            continue;
        }
        let Some(update) = next_significant(toks, do_kw + 1) else { continue };
        if bare_word(&toks[update].token).as_deref() == Some("UPDATE") {
            sites.push((conflict, toks[on].span));
        }
    }
    if sites.is_empty() {
        return toks.to_vec();
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 3 * sites.len());
    let mut at = 0usize;
    for (conflict, on_span) in sites {
        out.extend_from_slice(&toks[at..=conflict]);
        out.push(TokenWithSpan::new(Token::LParen, on_span));
        syntax_markers.push(SyntaxMarkerEntry { span: on_span, marker: SyntaxMarker::ConflictNoTarget });
        out.push(TokenWithSpan::new(Token::make_word(CONFLICT_NO_TARGET_PLACEHOLDER, Some('"')), on_span));
        out.push(TokenWithSpan::new(Token::RParen, on_span));
        at = conflict + 1;
    }
    out.extend_from_slice(&toks[at..]);
    out
}

/// Marks the opening `(` span of a nonempty inference list. sqlparser has no span for ConflictTarget.
pub(super) fn mark_conflict_target_positions(
    toks: &[TokenWithSpan],
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let mut sites = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(open) = next_significant(toks, conflict + 1) else { continue };
        if matches!(toks[open].token, Token::LParen)
            && next_significant(toks, open + 1).is_some_and(|first| !matches!(toks[first].token, Token::RParen | Token::EOF))
        {
            sites.push(open);
        }
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * sites.len());
    let mut at = 0;
    for open in sites {
        let span = toks[open].span;
        out.extend_from_slice(&toks[at..=open]);
        syntax_markers.push(SyntaxMarkerEntry { span, marker: SyntaxMarker::ConflictTarget });
        out.push(TokenWithSpan::new(Token::make_word(CONFLICT_TARGET_PLACEHOLDER, Some('"')), span));
        out.push(TokenWithSpan::new(Token::Comma, span));
        at = open + 1;
    }
    out.extend_from_slice(&toks[at..]);
    out
}

/// Rewrite the expression elements of the `ON CONFLICT (elem, ..)` inference lists of an INSERT into
/// exact-`Span` [`SyntaxMarker::ConflictExpr`] placeholders. A plain identifier element is left alone,
/// and so is an element sqlparser does not read as one expression (its syntax error is reported as
/// before). Other statements are unchanged.
pub(super) fn mark_conflict_expressions(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let is_insert = has_insert(toks);
    if !is_insert {
        return Ok(toks.to_vec());
    }
    // (first, last) significant token index of each expression element, with its marker token.
    let mut found: Vec<(usize, usize, TokenWithSpan)> = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(open) = next_significant(toks, conflict + 1) else { continue };
        if matches!(toks[open].token, Token::LParen) {
            scan_conflict_elements(toks, open, src, syntax_markers, &mut found)?;
        }
    }
    if found.is_empty() {
        return Ok(toks.to_vec());
    }
    found.sort_unstable_by_key(|f| f.0);
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut at = 0usize;
    for (first, last, marker) in found {
        out.extend_from_slice(&toks[at..first]);
        out.push(marker);
        at = last + 1;
    }
    out.extend_from_slice(&toks[at..]);
    Ok(out)
}

/// The name in `schema.substring(...)` is that of an ordinary function (gram.y `func_name`): only without a schema
/// do these words open a call with a syntax of its own.
pub(super) fn qualified_function_names(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    for i in 1..out.len() {
        let called = next_significant(toks, i + 1).is_some_and(|open| matches!(toks[open].token, Token::LParen));
        if !matches!(toks[i - 1].token, Token::Period) || !called {
            continue;
        }
        if let Token::Word(w) = &mut out[i].token
            && matches!(
                w.keyword,
                Keyword::SUBSTRING | Keyword::SUBSTR | Keyword::POSITION | Keyword::OVERLAY | Keyword::TRIM | Keyword::EXTRACT | Keyword::CEIL | Keyword::FLOOR
            ) {
                w.keyword = Keyword::NoKeyword;
            }
    }
    out
}

/// `substring(string SIMILAR pattern ESCAPE escape)` (gram.y `substr_list`) is the three-argument call
/// `substring(string, pattern, escape)`: inside a `substring(..)` call, a depth-1 `SIMILAR` (not
/// `SIMILAR TO`) and the `ESCAPE` after it become `FROM` and `FOR`, the same call to PostgreSQL, which
/// sqlparser 0.63 can read.
pub(super) fn substring_similar_args(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = toks.to_vec();
    let mut i = 0usize;
    while i < toks.len() {
        if bare_word(&toks[i].token).as_deref() != Some("SUBSTRING") {
            i += 1;
            continue;
        }
        let Some(open) = next_significant(toks, i + 1) else { break };
        if !matches!(toks[open].token, Token::LParen) {
            i += 1;
            continue;
        }
        let mut depth = 0usize;
        let mut after_similar = false;
        let mut k = open;
        while k < toks.len() {
            match &toks[k].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                Token::Word(_) if depth == 1 => {
                    let w = bare_word(&toks[k].token);
                    if w.as_deref() == Some("SIMILAR") {
                        let next_is_to = next_significant(toks, k + 1)
                            .is_some_and(|n| bare_word(&toks[n].token).as_deref() == Some("TO"));
                        if !next_is_to {
                            out[k].token = Token::make_keyword("FROM");
                            after_similar = true;
                        }
                    } else if after_similar && w.as_deref() == Some("ESCAPE") {
                        out[k].token = Token::make_keyword("FOR");
                        after_similar = false;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        i = open + 1;
    }
    out
}

/// Move the `WHERE index_predicate` that follows an `ON CONFLICT (..)` inference list into the list as an
/// exact-`Span` [`SyntaxMarker::ConflictWhere`] placeholder. Other statements, and clauses without a
/// predicate, are unchanged.
pub(super) fn mark_conflict_where(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let is_insert = has_insert(toks);
    if !is_insert {
        return Ok(toks.to_vec());
    }
    // (close paren index, last predicate token index, marker token)
    let mut found: Vec<(usize, usize, TokenWithSpan)> = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(open) = next_significant(toks, conflict + 1) else { continue };
        if !matches!(toks[open].token, Token::LParen) {
            continue;
        }
        let mut depth = 0usize;
        let mut close = None;
        let mut i = open;
        while i < toks.len() {
            match toks[i].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let Some(close) = close else { continue };
        let Some(wh) = next_significant(toks, close + 1) else { continue };
        if bare_word(&toks[wh].token).as_deref() != Some("WHERE") {
            continue;
        }
        let Some(first) = next_significant(toks, wh + 1) else { continue };
        // The predicate ends before the depth-0 `DO` that starts the action.
        let mut depth = 0usize;
        let mut last = None;
        let mut end = None;
        let mut k = first;
        while k < toks.len() {
            match &toks[k].token {
                Token::Whitespace(_) => {}
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Word(_) if depth == 0 && bare_word(&toks[k].token).as_deref() == Some("DO") => {
                    end = Some(k);
                    break;
                }
                _ => {}
            }
            if !matches!(toks[k].token, Token::Whitespace(_)) {
                last = Some(k);
            }
            k += 1;
        }
        let (Some(last), Some(_)) = (last, end) else { continue };
        if last < first {
            continue;
        }
        let (start, _) = token_bytes(src, &toks[first].span)?;
        let (_, stop) = token_bytes(src, &toks[last].span)?;
        let span = Span::new(toks[first].span.start, toks[last].span.end);
        syntax_markers.push(SyntaxMarkerEntry {
            span,
            marker: SyntaxMarker::ConflictWhere(src.slice(start, stop).to_string()),
        });
        found.push((close, last, TokenWithSpan::new(Token::make_word(CONFLICT_WHERE_PLACEHOLDER, Some('"')), span)));
    }
    if found.is_empty() {
        return Ok(toks.to_vec());
    }
    found.sort_unstable_by_key(|f| f.0);
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut at = 0usize;
    for (close, last, marker) in found {
        out.extend_from_slice(&toks[at..close]);
        let span = marker.span;
        out.push(TokenWithSpan::new(Token::Comma, span));
        out.push(marker);
        out.push(TokenWithSpan::new(Token::RParen, span));
        at = last + 1;
    }
    out.extend_from_slice(&toks[at..]);
    Ok(out)
}

/// Visit the elements of the inference list whose `(` is token `open` (module of
/// [`mark_conflict_expressions`]). Elements are separated by depth-0 commas and end at the matching `)`.
pub(super) fn scan_conflict_elements(
    toks: &[TokenWithSpan],
    open: usize,
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
    found: &mut Vec<(usize, usize, TokenWithSpan)>,
) -> Result<()> {
    let mut elem: Option<(usize, usize)> = None;
    let mut depth = 0usize;
    let mut i = open + 1;
    while i < toks.len() {
        let t = &toks[i].token;
        if matches!(t, Token::Whitespace(_)) {
            i += 1;
            continue;
        }
        if depth == 0 && matches!(t, Token::RParen | Token::Comma) {
            if let Some((first, last)) = elem.take() {
                conflict_element(toks, first, last, src, syntax_markers, found)?;
            }
            if matches!(t, Token::RParen) {
                break;
            }
            i += 1;
            continue;
        }
        match t {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        elem = Some(elem.map_or((i, i), |(first, _)| (first, i)));
        i += 1;
    }
    Ok(())
}

/// gram.y `index_elem`: an element is a column, a function call or a parenthesized expression. Anything
/// else is a syntax error at the first token that does not fit.
pub(super) fn check_conflict_element_form(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect).with_tokens_with_locations(toks.to_vec());
    let Ok(prefix) = parser.parse_prefix() else { return Ok(()) };
    let wrong = match &prefix {
        Expr::BinaryOp { .. } | Expr::UnaryOp { .. } | Expr::Value(_) | Expr::Case { .. } | Expr::Exists { .. } => {
            Some(0)
        }
        // A function call may end in clauses of its own; what follows it is an option word.
        _ => {
            let next = parser.peek_token();
            let infix = match &next.token {
                Token::EOF => false,
                Token::Word(w) => matches!(w.value.to_ascii_uppercase().as_str(), "AND" | "OR" | "NOT" | "IS" | "IN" | "LIKE" | "BETWEEN" | "AT"),
                _ => true,
            };
            infix.then(|| toks.iter().position(|t| t.span == next.span)).flatten()
        }
    };
    let Some(at) = wrong else { return Ok(()) };
    let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
    Err(match src.char_pos(toks[at].span.start) {
        Some(pos) => err.with_position(pos),
        None => err,
    })
}

/// One inference element spanning tokens `first..=last`: a plain identifier is kept; anything else must
/// parse as one expression and is recorded as a [`SyntaxMarker::ConflictExpr`] placeholder.
pub(super) fn conflict_element(
    toks: &[TokenWithSpan],
    first: usize,
    last: usize,
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
    found: &mut Vec<(usize, usize, TokenWithSpan)>,
) -> Result<()> {
    if first == last && matches!(toks[first].token, Token::Word(_)) {
        return Ok(());
    }
    let dialect = PostgreSqlDialect {};
    let mut elem_toks: Vec<TokenWithSpan> = toks[first..=last].to_vec();
    elem_toks.push(TokenWithSpan::new(Token::EOF, Span::new(toks[last].span.end, toks[last].span.end)));
    let elem_toks_len = elem_toks.len() - 1;
    check_conflict_element_form(&elem_toks, src)?;
    let mut parser = nesting::parser(&dialect, elem_toks)?;
    if parser.parse_expr().is_err() {
        return Ok(());
    }
    // gram.y `index_elem_options` after the expression (which took any COLLATE): an operator class and an
    // ordering, which analysis checks.
    let expr_end = first + parser.index().min(elem_toks_len);
    let mut opclass = String::new();
    // gram.y reads `NULLS` as the ordering only before `FIRST` or `LAST`; elsewhere it is a plain name.
    let nulls_order = |parser: &sqlparser::parser::Parser| {
        matches!(&parser.peek_nth_token(0).token, Token::Word(w) if w.keyword == Keyword::NULLS)
            && matches!(&parser.peek_nth_token(1).token, Token::Word(w) if matches!(w.keyword, Keyword::FIRST | Keyword::LAST))
    };
    if matches!(&parser.peek_token().token, Token::Word(w) if !matches!(w.value.to_ascii_uppercase().as_str(), "ASC" | "DESC"))
        && !nulls_order(&parser)
        && let Ok(name) = parser.parse_object_name(false) {
            opclass = name.to_string();
            crate::parser_opclass::consume_conflict_opclass_params(&mut parser, src)?;
        }
    let mut order = "";
    if parser.parse_one_of_keywords(&[Keyword::ASC, Keyword::DESC]).is_some() {
        order = "ASC/DESC";
    }
    if nulls_order(&parser) {
        parser.next_token();
        parser.next_token();
        if order.is_empty() {
            order = "NULLS FIRST/LAST";
        }
    }
    let next = parser.peek_token();
    if !matches!(next.token, Token::EOF) {
        return Err(syntax_error::token_problem(&next, src));
    }
    let (start, _) = token_bytes(src, &toks[first].span)?;
    let (_, end) = token_bytes(src, &toks[last].span)?;
    let expr = if opclass.is_empty() && order.is_empty() {
        src.slice(start, end).to_string()
    } else {
        let expr_last = toks[..expr_end].iter().rposition(|t| !matches!(t.token, Token::Whitespace(_))).unwrap_or(first);
        let (_, expr_stop) = token_bytes(src, &toks[expr_last].span)?;
        src.slice(start, expr_stop).to_string()
    };
    let span = Span::new(toks[first].span.start, toks[last].span.end);
    syntax_markers.push(SyntaxMarkerEntry { span, marker: SyntaxMarker::ConflictExpr { expr, opclass, order } });
    found.push((first, last, TokenWithSpan::new(Token::make_word(CONFLICT_EXPR_PLACEHOLDER, Some('"')), span)));
    Ok(())
}

/// The first significant token of the statement that the indirected-target rewrite looks at. `EXPLAIN`
/// options (`(..)`, `ANALYZE`, `VERBOSE`) come before the explained statement, so that statement is the head.
pub(super) fn statement_head(toks: &[TokenWithSpan]) -> Option<usize> {
    let head = next_significant(toks, 0)?;
    if bare_word(&toks[head].token).as_deref() != Some("EXPLAIN") {
        return Some(head);
    }
    let mut at = next_significant(toks, head + 1)?;
    if matches!(toks[at].token, Token::LParen) {
        let mut depth = 0usize;
        loop {
            match toks[at].token {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            at = next_significant(toks, at + 1)?;
        }
        return next_significant(toks, at + 1);
    }
    while matches!(bare_word(&toks[at].token).as_deref(), Some("ANALYZE" | "ANALYSE" | "VERBOSE")) {
        at = next_significant(toks, at + 1)?;
    }
    Some(at)
}

/// Record the indirected targets of the UPDATE, INSERT or MERGE whose keyword is token `head`; `toks` ends
/// where that statement does.
pub(super) fn scan_statement_targets(toks: &[TokenWithSpan], head: usize, found: &mut Vec<IndirectedTarget>) {
    match bare_word(&toks[head].token).as_deref() {
        Some("UPDATE") => {
            if let Some(set) = find_depth0_word(toks, head + 1, "SET") {
                scan_target_list(toks, set + 1, &["WHERE", "FROM", "RETURNING"], false, found);
            }
        }
        Some("INSERT") => {
            if let Some(open) = insert_column_list_open(toks, head) {
                scan_target_list(toks, open, &[], true, found);
            }
            if let Some(do_at) = find_depth0_word(toks, head + 1, "DO")
                && let Some(upd) = next_significant(toks, do_at + 1)
                    && bare_word(&toks[upd].token).as_deref() == Some("UPDATE")
                        && let Some(set) = find_depth0_word(toks, upd + 1, "SET") {
                            scan_target_list(toks, set + 1, &["WHERE", "RETURNING"], false, found);
                        }
        }
        Some("MERGE") => {
            let mut at = head + 1;
            while let Some(upd) = find_depth0_word(toks, at, "UPDATE") {
                if let Some(set) = next_significant(toks, upd + 1).filter(|&set| bare_word(&toks[set].token).as_deref() == Some("SET")) {
                    scan_target_list(toks, set + 1, &["RETURNING"], false, found);
                }
                at = upd + 1;
            }
            let mut at = head + 1;
            while let Some(ins) = find_depth0_word(toks, at, "INSERT") {
                if let Some(open) = next_significant(toks, ins + 1).filter(|&k| toks[k].token == Token::LParen) {
                    scan_target_list(toks, open + 1, &[], true, found);
                }
                at = ins + 1;
            }
        }
        _ => {}
    }
}
