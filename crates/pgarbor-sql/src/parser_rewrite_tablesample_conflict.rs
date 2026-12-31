//! EXTERNAL SECURITY, ROWS FROM, TABLESAMPLE, and ON CONFLICT markers/detection.

use super::*;

/// `EXTERNAL SECURITY DEFINER|INVOKER` (gram.y `opt_external`, SQL-standard noise word in function
/// attributes) means `SECURITY DEFINER|INVOKER`; sqlparser only knows the latter, so `EXTERNAL` is dropped
/// when it directly precedes `SECURITY`.
pub(super) fn drop_external_security(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        if bare_word(&t.token).as_deref() == Some("EXTERNAL")
            && next_significant(toks, i + 1).is_some_and(|j| bare_word(&toks[j].token).as_deref() == Some("SECURITY"))
        {
            continue;
        }
        out.push(t.clone());
    }
    out
}

/// If `toks[i..]` starts a `ROWS FROM ( func(..) ..` table function, the indexes of its `(` and its
/// matching `)`. A leading `(SELECT`/`(VALUES`/`(t1 JOIN ..` is a column named `rows` followed by FROM.
pub(super) fn rows_from_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, usize)> {
    if bare_word(&toks[i].token).as_deref() != Some("ROWS") {
        return None;
    }
    let from = next_significant(toks, i + 1).filter(|&j| bare_word(&toks[j].token).as_deref() == Some("FROM"))?;
    let open = next_significant(toks, from + 1).filter(|&j| matches!(toks[j].token, Token::LParen))?;
    let mut k = next_significant(toks, open + 1)?;
    if !matches!(toks[k].token, Token::Word(_)) {
        return None;
    }
    // `name (` or `schema . name (`: a function call.
    loop {
        k = next_significant(toks, k + 1)?;
        match toks[k].token {
            Token::LParen => break,
            Token::Period => {
                let w = next_significant(toks, k + 1)?;
                if !matches!(toks[w].token, Token::Word(_)) {
                    return None;
                }
                k = w;
            }
            _ => return None,
        }
    }
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((open, j));
                }
            }
            _ => {}
        }
    }
    None
}

/// Rewrite `ROWS FROM (f(..) [AS (coldefs)], ..)` into `"<ROWS_FROM_MARKER>"(f(..), ..)`; a member with a
/// column definition list becomes `"<ROWS_FROM_COLDEF_MARKER>"(f(..), col => CAST(NULL AS type), ..)`.
pub(super) fn mark_rows_from(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len() + 8);
    let mut i = 0;
    while i < toks.len() {
        let cur = i;
        let Some((open, close)) = rows_from_at(toks, cur) else {
            out.push(toks[cur].clone());
            i += 1;
            continue;
        };
        out.push(marker_word(ROWS_FROM_MARKER, toks[i].span));
        out.push(toks[open].clone());
        let mut j = open + 1;
        while j <= close {
            // One member: up to the next top-level comma or the closing parenthesis.
            let mut depth = 0usize;
            let mut k = j;
            let mut as_at: Option<usize> = None;
            while k < close {
                match toks[k].token {
                    Token::LParen | Token::LBracket => depth += 1,
                    Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                    Token::Comma if depth == 0 => break,
                    _ => {}
                }
                if depth == 0 && as_at.is_none() && bare_word(&toks[k].token).as_deref() == Some("AS") {
                    as_at = Some(k);
                }
                k += 1;
            }
            match as_at.and_then(|a| rows_from_coldef(toks, j, a, k)) {
                Some(rewritten) => out.extend(rewritten),
                None => out.extend(toks[j..k].iter().cloned()),
            }
            if k < close {
                out.push(toks[k].clone());
            }
            j = k + 1;
        }
        out.push(toks[close].clone());
        i = close + 1;
    }
    out
}

/// The wrapper call for the `ROWS FROM` member `toks[start..end]` whose `AS` is at `as_at`; `None` when the
/// tokens after `AS` are not a parenthesized `name type, ..` list (the member is then left as written and
/// sqlparser reports the syntax error).
pub(super) fn rows_from_coldef(toks: &[TokenWithSpan], start: usize, as_at: usize, end: usize) -> Option<Vec<TokenWithSpan>> {
    let open = next_significant(toks, as_at + 1).filter(|&p| p < end && matches!(toks[p].token, Token::LParen))?;
    let mut close = None;
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().take(end).skip(open) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    close = Some(j);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let span = toks[as_at].span;
    let mut out = vec![marker_word(ROWS_FROM_COLDEF_MARKER, span), synth(Token::LParen, span)];
    out.extend(toks[start..as_at].iter().cloned());
    let mut j = open + 1;
    while j < close {
        let mut depth = 0usize;
        let mut k = j;
        while k < close {
            match toks[k].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Comma if depth == 0 => break,
                _ => {}
            }
            k += 1;
        }
        let name = next_significant(toks, j).filter(|&n| n < k && matches!(toks[n].token, Token::Word(_)))?;
        let ty = next_significant(toks, name + 1).filter(|&t| t < k)?;
        out.push(synth(Token::Comma, toks[name].span));
        out.push(toks[name].clone());
        out.push(synth(Token::RArrow, toks[name].span));
        out.push(synth(Token::make_keyword("CAST"), toks[name].span));
        out.push(synth(Token::LParen, toks[name].span));
        out.push(synth(Token::make_keyword("NULL"), toks[name].span));
        out.push(synth(Token::make_keyword("AS"), toks[name].span));
        out.extend(toks[ty..k].iter().cloned());
        out.push(synth(Token::RParen, toks[name].span));
        j = k + 1;
    }
    out.push(synth(Token::RParen, toks[close].span));
    Some(out)
}

/// A synthetic token carrying `span`.
pub(super) fn synth(token: Token, span: Span) -> TokenWithSpan {
    TokenWithSpan::new(token, span)
}

/// `a_expr AT LOCAL` (gram.y, PG 18): the session time zone. sqlparser has no such form, so it is rewritten to
/// `AT TIME ZONE current_setting('TimeZone')`, which converts to the same zone.
/// `DROP GROUP role` is the legacy spelling of `DROP ROLE role` (PG `DropRoleStmt` takes both keywords).
/// sqlparser knows only `ROLE`, so the word is rewritten in place; the span keeps error positions.
pub(super) fn drop_group_as_role(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    if let Some(first) = next_significant(&toks, 0).filter(|&d| bare_word(&toks[d].token).as_deref() == Some("DROP"))
        && let Some(g) = next_significant(&toks, first + 1).filter(|&g| bare_word(&toks[g].token).as_deref() == Some("GROUP")) {
            let span = toks[g].span;
            toks[g] = TokenWithSpan::new(Token::make_word("ROLE", None), span);
        }
    toks
}

pub(super) fn at_local(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if bare_word(&toks[i].token).as_deref() == Some("AT")
            && let Some(n) = next_significant(&toks, i + 1).filter(|&n| bare_word(&toks[n].token).as_deref() == Some("LOCAL")) {
                let span = toks[n].span;
                out.push(toks[i].clone());
                out.push(TokenWithSpan::new(Token::make_word("TIME", None), span));
                out.push(TokenWithSpan::new(Token::make_word("ZONE", None), span));
                out.push(TokenWithSpan::new(Token::make_word("current_setting", None), span));
                out.push(TokenWithSpan::new(Token::LParen, span));
                out.push(TokenWithSpan::new(Token::SingleQuotedString("TimeZone".to_string()), span));
                out.push(TokenWithSpan::new(Token::RParen, span));
                i = n + 1;
                continue;
            }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// Marker qualifiers for the table hints that carry a `TABLESAMPLE` clause to the binder. They contain a
/// NUL, so user SQL cannot spell them.
pub const TABLESAMPLE_MARKER: &str = "\0pgarbor tablesample";
pub const REPEATABLE_MARKER: &str = "\0pgarbor repeatable";

/// sqlparser knows only fixed method names, one argument and a literal seed, so `relation [alias]
/// TABLESAMPLE method(args) [REPEATABLE (seed)]` becomes the table hint
/// `WITH ("<TABLESAMPLE_MARKER>".method(args) [, "<REPEATABLE_MARKER>"(seed)])`, which sits in the same
/// place. A clause after a subquery or function call is PostgreSQL's syntax error.
pub(super) fn mark_tablesample(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let error_at = |token: &TokenWithSpan, near: &str| {
            let mut e = diag::syntax_error_near(near, None);
            e.position = src.char_pos(token.span.start);
            e
        };
        if let Some(close) = empty_tablesample_at(&toks, i) {
            return Err(error_at(&toks[close], ")"));
        }
        let cur = i;
        let Some((open, close)) = tablesample_at(&toks, cur) else {
            out.push(toks[cur].clone());
            i += 1;
            continue;
        };
        if !follows_relation(&out) {
            return Err(error_at(&toks[i], bare_word_as_written(&toks[i].token)));
        }
        let span = toks[i].span;
        let punct = |t: Token| TokenWithSpan::new(t, span);
        out.push(TokenWithSpan::new(Token::make_keyword("WITH"), span));
        out.push(punct(Token::LParen));
        out.push(marker_word(TABLESAMPLE_MARKER, span));
        out.push(punct(Token::Period));
        out.extend(toks[i + 1..=close].iter().cloned());
        i = close + 1;
        let repeat = next_significant(&toks, i).filter(|&j| bare_word(&toks[j].token).as_deref() == Some("REPEATABLE"));
        if let Some((kw, arg_open, arg_close)) = repeat.and_then(|kw| {
            let o = next_significant(&toks, kw + 1).filter(|&p| matches!(toks[p].token, Token::LParen))?;
            Some((kw, o, closing_paren(&toks, o)?))
        }) {
            out.push(punct(Token::Comma));
            out.push(marker_word(REPEATABLE_MARKER, toks[kw].span));
            out.extend(toks[arg_open..=arg_close].iter().cloned());
            i = arg_close + 1;
        }
        debug_assert!(open < close);
        out.push(punct(Token::RParen));
    }
    Ok(out)
}

/// `TABLESAMPLE name[.name] ( non-empty )` at `i`: the argument list's parentheses.
pub(super) fn tablesample_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, usize)> {
    if bare_word(&toks[i].token).as_deref() != Some("TABLESAMPLE") {
        return None;
    }
    if is_column_label(toks, i) {
        return None;
    }
    let mut k = next_significant(toks, i + 1)?;
    // A reserved word after it starts the next clause, so `tablesample` was a column label:
    // `SELECT 1 tablesample FROM (...)`.
    if bare_word(&toks[k].token).is_some_and(|w| {
        matches!(w.as_str(), "EXCEPT" | "FROM" | "INTERSECT" | "RETURNING" | "UNION" | "WHERE" | "WINDOW")
    }) {
        return None;
    }
    loop {
        if !matches!(toks[k].token, Token::Word(_)) {
            return None;
        }
        k = next_significant(toks, k + 1)?;
        match toks[k].token {
            Token::Period => k = next_significant(toks, k + 1)?,
            Token::LParen => break,
            _ => return None,
        }
    }
    let close = closing_paren(toks, k)?;
    next_significant(toks, k + 1).filter(|&j| j < close)?;
    Some((k, close))
}

/// The `)` of `TABLESAMPLE name ()`: the grammar requires at least one argument.
pub(super) fn empty_tablesample_at(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    if bare_word(&toks[i].token).as_deref() != Some("TABLESAMPLE") || is_column_label(toks, i) {
        return None;
    }
    let name = next_significant(toks, i + 1).filter(|&j| matches!(toks[j].token, Token::Word(_)))?;
    let open = next_significant(toks, name + 1).filter(|&j| matches!(toks[j].token, Token::LParen))?;
    next_significant(toks, open + 1).filter(|&j| matches!(toks[j].token, Token::RParen))
}

/// Whether the word at `i` follows `AS` or `.`, where any keyword is a name.
pub(super) fn is_column_label(toks: &[TokenWithSpan], i: usize) -> bool {
    let previous = toks[..i].iter().rev().find(|t| !matches!(t.token, Token::Whitespace(_)));
    previous.is_some_and(|t| matches!(t.token, Token::Period) || bare_word(&t.token).as_deref() == Some("AS"))
}

pub(super) fn bare_word_as_written(token: &Token) -> &str {
    match token {
        Token::Word(w) => &w.value,
        _ => "TABLESAMPLE",
    }
}

pub(super) fn closing_paren(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the tokens so far can end a `relation_expr opt_alias_clause`, as opposed to a subquery or
/// function call (with or without alias).
pub(super) fn follows_relation(out: &[TokenWithSpan]) -> bool {
    let sig: Vec<&Token> = out.iter().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    let mut end = sig.len();
    // Walk back over `[AS] alias [(columns)]` to the closing parenthesis, if any.
    let is_word = |i: usize| matches!(sig.get(i), Some(Token::Word(_)));
    let word_is = |i: usize, w: &str| matches!(sig.get(i), Some(Token::Word(x)) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    if end > 0 && is_word(end - 1) {
        end -= 1;
        if end > 0 && word_is(end - 1, "AS") {
            end -= 1;
        }
    }
    if end == 0 || !matches!(sig[end - 1], Token::RParen) {
        return true;
    }
    let mut depth = 0usize;
    let mut q = end;
    while q > 0 {
        q -= 1;
        match sig[q] {
            Token::RParen => depth += 1,
            Token::LParen => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    if q == 0 {
        return false;
    }
    // `ONLY (t)`, or a column alias list after `relation [AS] alias`.
    if word_is(q - 1, "ONLY") {
        return true;
    }
    q >= 2
        && is_word(q - 1)
        && (matches!(sig[q - 2], Token::Mul)
            // `ONLY (t) alias (columns)`
            || (matches!(sig[q - 2], Token::RParen) && q >= 5 && word_is(q - 5, "ONLY"))
            || (is_word(q - 2) && !["FROM", "JOIN", "LATERAL"].iter().any(|w| word_is(q - 2, w))))
}

/// Index of the next token at or after `from` that is not whitespace or a comment.
pub(super) fn next_significant(toks: &[TokenWithSpan], from: usize) -> Option<usize> {
    (from..toks.len()).find(|&j| !matches!(toks[j].token, Token::Whitespace(_)))
}

/// Name of the marker identifier that stands for the indirection (subscript or field) of a column in an
/// UPDATE `SET` target (`SET a[2] = ..`, `SET c.f = ..`) or an INSERT column list (`INSERT INTO t
/// (b[1:3], c.x)`). sqlparser 0.63 parses neither form there, so [`mark_subscript_targets`] rewrites
/// them: in a `SET` target the indirection becomes `.<marker>` (a qualified name the binder rejects
/// with 0A000 SQL-14), and in an INSERT column list the whole entry becomes one quoted identifier that
/// `update_delete`/`insert` reject with 0A000. Like the other markers it holds a NUL, which PostgreSQL
/// identifiers cannot contain.
pub const SUBSCRIPT_TARGET_MARKER: &str = "\0pgarbor subscript target";

/// Prefix of the identifier that stands for one indirected INSERT column-list entry (`INSERT INTO t
/// (b[1:3], c.x)`). The identifier is this prefix followed by the entry's source text, which
/// `binder::insert` parses with [`parse_expr_text`] into the column name and its subscripts and fields.
/// It extends [`SUBSCRIPT_TARGET_MARKER`], so a check for that prefix finds both forms.
pub const INSERT_TARGET_MARKER: &str = "\0pgarbor subscript target\0insert: ";

/// Function name that carries a subscripted SET assignment. `SET p[1] = v` is rewritten to
/// `p."<marker>" = "<this>"(p[1], v)` so that the subscripts and the value keep their source positions.
pub const SUBSCRIPT_ASSIGN_MARKER: &str = "\0pgarbor subscript assign";

/// One indirected target found by [`scan_target_list`]: (name token index, first suffix token index,
/// last suffix token index, INSERT column list (the whole entry is replaced)).
pub(super) type IndirectedTarget = (usize, usize, usize, bool);

/// Whether an `INSERT INTO` is anywhere in the statement: it may follow `WITH`, `EXPLAIN` or
/// `PREPARE`, or be inside a CTE.
pub(super) fn has_insert(toks: &[TokenWithSpan]) -> bool {
    let mut words = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).map(|t| bare_word(&t.token));
    let mut previous = None;
    words.any(|word| std::mem::replace(&mut previous, word.clone()).as_deref() == Some("INSERT") && word.as_deref() == Some("INTO"))
}

/// Whether the `ON <word>` whose word is at `conflict` opens INSERT's `ON CONFLICT` clause, not a join
/// condition that starts with a function or column named `conflict`: the clause reads `DO`,
/// `(..) DO` or `(..) WHERE predicate DO`.
pub(super) fn is_conflict_clause(toks: &[TokenWithSpan], conflict: usize) -> bool {
    let word = |i: usize| bare_word(&toks[i].token);
    if word(conflict).as_deref() != Some("CONFLICT") {
        return false;
    }
    let Some(open) = next_significant(toks, conflict + 1) else { return false };
    if !matches!(toks[open].token, Token::LParen) {
        // `ON CONFLICT DO ..` or `ON CONFLICT ON CONSTRAINT name DO ..`.
        return matches!(word(open).as_deref(), Some("DO" | "ON"));
    }
    let mut depth = 0usize;
    let close = (open..toks.len()).find(|&i| {
        match toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    let Some(after) = close.and_then(|c| next_significant(toks, c + 1)) else { return false };
    match word(after).as_deref() {
        Some("DO") => true,
        // A join condition may be followed by WHERE too: the clause's own predicate ends in DO.
        Some("WHERE") => {
            let mut depth = 0usize;
            for i in after + 1..toks.len() {
                match toks[i].token {
                    Token::LParen => depth += 1,
                    Token::RParen if depth == 0 => return false,
                    Token::RParen => depth -= 1,
                    Token::SemiColon => return false,
                    _ if depth > 0 => {}
                    _ => match word(i).as_deref() {
                        Some("DO") => return true,
                        Some("ON") if next_significant(toks, i + 1).is_some_and(|n| word(n).as_deref() == Some("CONFLICT")) => {
                            return false
                        }
                        _ => {}
                    },
                }
            }
            false
        }
        _ => false,
    }
}

/// sqlparser reads the `ON` of `ON CONFLICT` as a column label where it follows the select list of
/// the inserted query (`ON` is no label in PostgreSQL). `LIMIT ALL`, which leaves no trace in the
/// tree, closes such a list; after any other clause the word is not at risk.
pub(super) fn end_select_list_before_on_conflict(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    if !has_insert(&toks) {
        return toks;
    }
    let found: Vec<usize> = (0..toks.len())
        .filter(|&on| {
            bare_word(&toks[on].token).as_deref() == Some("ON")
                && next_significant(&toks, on + 1).is_some_and(|c| is_conflict_clause(&toks, c))
                && follows_select_list(&toks[..on])
        })
        .collect();
    if found.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 4 * found.len());
    let mut at = 0;
    for on in found {
        out.extend_from_slice(&toks[at..on]);
        let span = toks[on].span;
        for word in ["LIMIT", "ALL"] {
            out.push(TokenWithSpan::new(Token::make_keyword(word), span));
            out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
        }
        at = on;
    }
    out.extend_from_slice(&toks[at..]);
    out
}

/// Whether the last clause of the query that `toks` ends in is its select list.
pub(super) fn follows_select_list(toks: &[TokenWithSpan]) -> bool {
    let mut depth = 0usize;
    let mut words = toks.iter().rev().filter(|t| !matches!(t.token, Token::Whitespace(_))).peekable();
    while let Some(t) = words.next() {
        match t.token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => return false,
            Token::LParen => depth -= 1,
            _ if depth > 0 => {}
            _ => match bare_word(&t.token).as_deref() {
                Some("SELECT") => return true,
                // Not the `FROM` of `IS DISTINCT FROM`.
                Some("FROM") if words.peek().is_some_and(|p| bare_word(&p.token).as_deref() == Some("DISTINCT")) => {}
                Some("FROM" | "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH" | "VALUES") => return false,
                _ => {}
            },
        }
    }
    false
}

/// Name of the marker identifier that stands for one expression element of an `INSERT .. ON CONFLICT
/// (elem, ..)` inference list (PG `index_elem` with an expression, `gram.y`). sqlparser 0.63's
/// `ConflictTarget::Columns` takes identifiers only, so [`mark_conflict_expressions`] replaces such an
/// element with one quoted identifier: this prefix followed by the element's source text, which
/// `binder::on_conflict` parses and binds. Like the other markers it holds a NUL.
pub const CONFLICT_EXPR_MARKER: &str = "\0pgarbor conflict expr\0";

/// Marker identifier standing for the missing inference specification of `ON CONFLICT DO UPDATE`
/// (PG `transformOnConflictArbiter`). Its span is the `ON` keyword, so the binder can position the
/// 42601 error there. Like the other markers it holds a NUL.
pub const CONFLICT_NO_TARGET_MARKER: &str = "\0pgarbor conflict no-target\0";

/// Insert a [`CONFLICT_NO_TARGET_MARKER`] inference list into every `ON CONFLICT DO UPDATE` of an INSERT
/// that has none, so that `ON CONFLICT (marker) DO UPDATE` parses and the binder can report the error at
/// the `ON` keyword. `ON CONFLICT DO NOTHING` and other statements are unchanged.
/// A column-level `PRIMARY KEY` or `UNIQUE` followed by `ENFORCED` or `NOT ENFORCED`: PG's
/// `transformConstraintAttrs` allows enforceability only after a CHECK or FOREIGN KEY, so the attribute is
/// misplaced (42601, at the attribute). A table constraint `UNIQUE (cols) NOT ENFORCED` is left alone.
pub(super) fn misplaced_key_enforced(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    for k in 0..sig.len() {
        let key_end = match word(k).as_deref() {
            Some("UNIQUE") => k + 1,
            Some("PRIMARY") if word(k + 1).as_deref() == Some("KEY") => k + 2,
            _ => continue,
        };
        // `t.unique enforced` is a column and its alias.
        if k > 0 && (matches!(toks[sig[k - 1]].token, Token::Period) || word(k - 1).as_deref() == Some("AS")) {
            continue;
        }
        let (what, at) = match word(key_end).as_deref() {
            Some("ENFORCED") => ("ENFORCED", key_end),
            Some("NOT") if word(key_end + 1).as_deref() == Some("ENFORCED") => ("NOT ENFORCED", key_end),
            _ => continue,
        };
        let mut e = PgError::syntax(format!("misplaced {what} clause"), None);
        e.position = src.pos_of_span(toks[sig[at]].span);
        return Err(e);
    }
    Ok(())
}

/// gram.y `relation_expr`: `ONLY '(' qualified_name ')'` names the same relation as `ONLY qualified_name`. ONLY is
/// reserved, so a bare `ONLY (` is always this form, and the parentheses are dropped before sqlparser reads it.
pub(super) fn only_parenthesized_names(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut remove: Vec<usize> = Vec::new();
    for (k, &i) in sig.iter().enumerate() {
        if bare_word(&toks[i].token).as_deref() != Some("ONLY") {
            continue;
        }
        let Some(&open) = sig.get(k + 1) else { continue };
        if !matches!(toks[open].token, Token::LParen) {
            continue;
        }
        let mut n = k + 2;
        let close = loop {
            if !sig.get(n).is_some_and(|&j| ident_text(&toks[j].token).is_some()) {
                break None;
            }
            n += 1;
            match sig.get(n) {
                Some(&j) if matches!(toks[j].token, Token::Period) => n += 1,
                Some(&j) if matches!(toks[j].token, Token::RParen) => break Some(j),
                _ => break None,
            }
        };
        if let Some(close) = close {
            remove.push(open);
            remove.push(close);
        }
    }
    if remove.is_empty() {
        return toks;
    }
    toks.into_iter().enumerate().filter(|(i, _)| !remove.contains(i)).map(|(_, t)| t).collect()
}
