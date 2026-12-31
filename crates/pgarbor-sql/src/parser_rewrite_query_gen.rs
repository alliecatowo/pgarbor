//! MERGE/TABLE/VALUES rewrites, empty SELECT list, quantified operators, and generated/UNIQUE restoration.

use super::*;

/// `MERGE INTO name *` (gram.y `relation_expr`): the explicit star asks for descendants, which is already the
/// default, and sqlparser does not read it. `ONLY name *` keeps the star, so it stays a syntax error.
pub(super) fn strip_merge_target_star(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let word = |toks: &[TokenWithSpan], k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let mut i = 0;
    while i < toks.len() {
        let into = if word(&toks, i, "MERGE") { next_significant(&toks, i + 1) } else { None };
        i += 1;
        let Some(into) = into.filter(|&k| word(&toks, k, "INTO")) else { continue };
        let Some(mut k) = next_significant(&toks, into + 1) else { continue };
        if word(&toks, k, "ONLY") {
            continue;
        }
        while let Some(next) = next_significant(&toks, k + 1) {
            match toks[next].token {
                Token::Period => match next_significant(&toks, next + 1) {
                    Some(part) => k = part,
                    None => break,
                },
                Token::Mul => {
                    toks.remove(next);
                    break;
                }
                _ => break,
            }
        }
    }
    toks
}

/// `MERGE ... USING a JOIN b ON x ON y`: the source is any `table_ref` (gram.y `MergeStmt`), but sqlparser reads one
/// table only there. Parentheses around the join, up to the `ON` of the MERGE itself, give it that.
pub(super) fn parenthesize_merge_join(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut i = 0;
    while i < toks.len() {
        // `merge` is also a column name: only `MERGE INTO` starts the statement.
        let merge = bare_word(&toks[i].token).as_deref() == Some("MERGE")
            && next_significant(&toks, i + 1).is_some_and(|k| bare_word(&toks[k].token).as_deref() == Some("INTO"));
        i += 1;
        if !merge {
            continue;
        }
        let (mut depth, mut using, mut on, mut joined) = (0i32, None, None, false);
        for (k, t) in toks.iter().enumerate().skip(i) {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::SemiColon if depth == 0 => break,
                _ if depth == 0 => match bare_word(&t.token).as_deref() {
                    Some("USING") if using.is_none() => using = Some(k),
                    // `SELECT merge INTO t FROM ...`: the statement's own USING comes before any FROM.
                    Some("FROM") if using.is_none() => break,
                    Some("JOIN") if using.is_some() => joined = true,
                    Some("ON") if using.is_some() => on = Some(k),
                    // The first WHEN after the condition; one in the condition is inside a CASE.
                    Some("WHEN") if on.is_some() => break,
                    _ => {}
                },
                _ => {}
            }
            if depth < 0 {
                break;
            }
        }
        if let (Some(using), Some(on), true) = (using, on, joined) {
            let span = toks[using].span;
            toks.insert(on, TokenWithSpan { token: Token::RParen, span });
            toks.insert(using + 1, TokenWithSpan { token: Token::LParen, span });
        }
    }
    toks
}

/// `TRUNCATE ... { RESTART | CONTINUE }` requires `IDENTITY` (gram.y `opt_restart_seqs`): PostgreSQL reads
/// the first word and fails at whatever follows it, where sqlparser stops at the word itself.
pub(super) fn reject_truncate_identity_tail(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let Some(first) = next_significant(toks, 0) else { return Ok(()) };
    if bare_word(&toks[first].token).as_deref() != Some("TRUNCATE") {
        return Ok(());
    }
    let mut prev = first;
    while let Some(i) = next_significant(toks, prev + 1) {
        // Directly after these, the word is a table name.
        let names_table = matches!(toks[prev].token, Token::Comma | Token::Period)
            || matches!(bare_word(&toks[prev].token).as_deref(), Some("TRUNCATE" | "TABLE" | "ONLY"));
        if !names_table && matches!(bare_word(&toks[i].token).as_deref(), Some("RESTART" | "CONTINUE")) {
            return match next_significant(toks, i + 1) {
                Some(n) if bare_word(&toks[n].token).as_deref() == Some("IDENTITY") => Ok(()),
                Some(n) => Err(syntax_error::token_problem(&toks[n], src)),
                None => Err(diag::syntax_error_eof(src.end_pos())),
            };
        }
        prev = i;
    }
    Ok(())
}

/// PostgreSQL `TABLE name [clauses]` (gram.y simple_select) is `SELECT * FROM name [clauses]`. sqlparser
/// reads TABLE only inside a query body, and its table form consumes three tokens (so `ORDER BY` after
/// the name is lost), so a leading TABLE is rewritten to `SELECT * FROM` before parsing.
pub(super) fn table_statement_as_select(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let j = next_significant(toks, 0)?;
    if bare_word(&toks[j].token).as_deref() != Some("TABLE") {
        return None;
    }
    let span = toks[j].span;
    let mut out = Vec::with_capacity(toks.len() + 2);
    out.extend_from_slice(&toks[..j]);
    out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), span));
    out.push(TokenWithSpan::new(Token::Mul, span));
    out.push(TokenWithSpan::new(Token::make_keyword("FROM"), span));
    out.extend_from_slice(&toks[j + 1..]);
    Some(out)
}

/// `( VALUES ...` in expression position (after `ANY`, `ALL`, `SOME` or an operator, see
/// [`opens_expression`]): sqlparser 0.63 reads the parenthesized right operand as a
/// sub-query only when `SELECT` or `WITH` follows the `(` (`peek_sub_query`). A bare `VALUES` list is then parsed
/// as one expression, and the operand fails at the comma after its first row. Each such list is rewritten to
/// `( SELECT * FROM ( VALUES ... ) )`, the `select_with_parens` form PostgreSQL's gram.y reads.
pub(super) fn values_quantified_operand(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len() + 8);
    // One entry per open parenthesis: `true` when a `SELECT * FROM (` wrapper was inserted after it.
    let mut open: Vec<bool> = Vec::new();
    // Bare word (upper case) of the previous significant token.
    let mut prev: Option<String> = None;
    // True when the previous significant token leaves the parenthesis in expression position
    // (`SELECT (VALUES ..)`, `1 + (VALUES ..)`, `IN (VALUES ..)`) rather than in a FROM/JOIN/AS query slot.
    let mut prev_opens_expression = false;
    // The clause state of each parenthesis level, the outermost one first. A comma is an expression
    // separator in a target list (`SELECT 1, (VALUES ..)`) or inside a parenthesis that holds expressions,
    // but a list in FROM (`FROM a, (VALUES ..) v`) is a query slot.
    let mut levels: Vec<Level> = vec![Level::default()];
    for (i, t) in toks.iter().enumerate() {
        match t.token {
            Token::LParen => {
                let quantified = matches!(prev.as_deref(), Some("ANY" | "ALL" | "SOME"));
                let in_expression = quantified || prev_opens_expression;
                levels.push(Level { expression: in_expression, target: false });
                let wrap = in_expression
                    && next_significant(toks, i + 1).is_some_and(|j| {
                        // VALUES is also a column name, `(values)`: a list opens with its first row.
                        bare_word(&toks[j].token).as_deref() == Some("VALUES")
                            && next_significant(toks, j + 1).is_some_and(|k| matches!(toks[k].token, Token::LParen))
                    });
                out.push(t.clone());
                if wrap {
                    out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), t.span));
                    out.push(TokenWithSpan::new(Token::Mul, t.span));
                    out.push(TokenWithSpan::new(Token::make_keyword("FROM"), t.span));
                    out.push(TokenWithSpan::new(Token::LParen, t.span));
                }
                open.push(wrap);
            }
            Token::RParen => {
                if open.pop() == Some(true) {
                    out.push(TokenWithSpan::new(Token::RParen, t.span));
                }
                out.push(t.clone());
                if levels.len() > 1 {
                    levels.pop();
                }
            }
            _ => out.push(t.clone()),
        }
        if matches!(t.token, Token::Whitespace(_)) {
            continue;
        }
        let Some(level) = levels.last_mut() else { continue };
        if let Some(word) = bare_word(&t.token) {
            match word.as_str() {
                "SELECT" => level.target = true,
                "FROM" | "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH" | "UNION"
                | "INTERSECT" | "EXCEPT" | "INTO" | "VALUES" | "RETURNING" => level.target = false,
                _ => {}
            }
        }
        prev_opens_expression = match t.token {
            // The parenthesis just opened holds expressions or a query, as decided above.
            Token::LParen => level.expression,
            Token::Comma => level.target || level.expression,
            _ => opens_expression(&t.token),
        };
        prev = bare_word(&t.token);
    }
    out
}

/// What [`values_quantified_operand`] knows about one parenthesis level.
#[derive(Default)]
pub(super) struct Level {
    /// The parenthesis was opened where an expression is expected, so its contents are expressions.
    expression: bool,
    /// A target list is being written at this level (after `SELECT`, before `FROM` and the like).
    target: bool,
}


/// `SELECT` may have no target list (gram.y `opt_target_list`), but sqlparser 0.63 accepts that only
/// before FROM. Give the other ones a placeholder FROM backed by
/// [`crate::table_layout::SyntaxMarker::NoFrom`].
pub(super) fn mark_empty_select_list(
    toks: Vec<TokenWithSpan>,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let word = |i: Option<usize>| i.and_then(|i| bare_word(&toks[i].token));
    let mut out = Vec::with_capacity(toks.len());
    // Whether a SELECT or RETURNING was seen at each level of parentheses: `AS SELECT` after one is a column label.
    let mut selects = vec![false];
    let mut first = None;
    let (mut previous, mut marked) = (None, None);
    for (i, t) in toks.iter().enumerate() {
        out.push(t.clone());
        if matches!(t.token, Token::Whitespace(_)) {
            continue;
        }
        if first.is_none() {
            first = word(Some(i));
        }
        match t.token {
            Token::LParen => selects.push(false),
            Token::RParen if selects.len() > 1 => {
                selects.pop();
            }
            Token::SemiColon => {
                selects = vec![false];
                first = None;
            }
            _ => {}
        }
        let starts = word(Some(i)).as_deref() == Some("SELECT")
            && !previous.is_some_and(|p: usize| matches!(toks[p].token, Token::Period | Token::Comma))
            && match word(previous).as_deref() {
                Some("AS") => selects.last() == Some(&false),
                // `CREATE POLICY ... FOR SELECT`, `CREATE RULE ... AS ON SELECT`.
                Some("FOR" | "ON") => first.as_deref() != Some("CREATE"),
                Some("GRANT" | "REVOKE") => false,
                _ => true,
            };
        if starts {
            if let Some(top) = selects.last_mut() {
                *top = true;
            }
            marked = Some(i);
        } else if word(Some(i)).as_deref() == Some("RETURNING") {
            if let Some(top) = selects.last_mut() {
                *top = true;
            }
        } else if word(Some(i)).as_deref() == Some("ALL") && previous.is_some() && previous == marked {
            marked = Some(i);
        }
        previous = Some(i);
        if marked == Some(i) && ends_select_list(&toks, i + 1) {
            syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                span: t.span,
                marker: crate::table_layout::SyntaxMarker::NoFrom,
            });
            out.push(TokenWithSpan::new(Token::make_keyword("FROM"), t.span));
            out.push(marker_word(crate::table_layout::NO_FROM_PLACEHOLDER, t.span));
        }
    }
    out
}

/// Whether the target list of a SELECT ends at token `at`, for a reason other than FROM.
pub(super) fn ends_select_list(toks: &[TokenWithSpan], at: usize) -> bool {
    let Some(next) = next_significant(toks, at) else { return true };
    match &toks[next].token {
        Token::EOF | Token::SemiColon | Token::RParen => true,
        token => matches!(
            bare_word(token).as_deref(),
            Some(
                "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "UNION" | "INTERSECT" | "EXCEPT" | "ORDER" | "LIMIT" | "OFFSET"
                    | "FETCH" | "FOR" | "RETURNING"
            )
        ),
    }
}

/// `((SELECT ..) UNION ..)` in expression position is a sub-query (gram.y `select_with_parens`), but
/// sqlparser 0.63 sees no `SELECT` or `WITH` after the first `(` and reads an expression. A placeholder
/// WITH list backed by [`crate::table_layout::SyntaxMarker::ParenthesizedQuery`] sends it to the
/// query parser without changing the query's shape.
pub(super) fn mark_parenthesized_set_operand(
    toks: &[TokenWithSpan],
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut prev_opens_expression = false;
    for (i, t) in toks.iter().enumerate() {
        out.push(t.clone());
        if t.token == Token::LParen && prev_opens_expression && is_compound_query_operand(toks, i) {
            syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                span: t.span,
                marker: crate::table_layout::SyntaxMarker::ParenthesizedQuery,
            });
            out.push(TokenWithSpan::new(Token::make_keyword("WITH"), t.span));
            out.push(marker_word(crate::table_layout::PARENTHESIZED_QUERY_PLACEHOLDER, t.span));
            out.push(TokenWithSpan::new(Token::make_keyword("AS"), t.span));
            out.push(TokenWithSpan::new(Token::LParen, t.span));
            out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), t.span));
            out.push(TokenWithSpan::new(Token::Number("1".into(), false), t.span));
            out.push(TokenWithSpan::new(Token::RParen, t.span));
        }
        if !matches!(t.token, Token::Whitespace(_)) {
            prev_opens_expression = opens_expression(&t.token);
        }
    }
    out
}

/// Whether the parenthesis at `open` holds a query whose first operand is itself parenthesized and is
/// followed by a set operator or a query tail.
pub(super) fn is_compound_query_operand(toks: &[TokenWithSpan], open: usize) -> bool {
    let mut first = next_significant(toks, open + 1);
    if !first.is_some_and(|j| toks[j].token == Token::LParen) {
        return false;
    }
    while let Some(j) = first.filter(|&j| toks[j].token == Token::LParen) {
        first = next_significant(toks, j + 1);
    }
    if !first.is_some_and(|j| matches!(bare_word(&toks[j].token).as_deref(), Some("SELECT" | "VALUES"))) {
        return false;
    }
    let mut depth = 0usize;
    for t in &toks[open + 1..] {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ if depth == 0
                && matches!(
                    bare_word(&t.token).as_deref(),
                    Some("UNION" | "INTERSECT" | "EXCEPT" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH")
                ) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Whether a `(` after `tok` starts an expression operand: after an operator, or after
/// one of the keywords that introduce an expression. Identifiers and other words (`FROM`, `JOIN`, `AS`,
/// table names) do not: sqlparser parses those query slots itself.
pub(super) fn opens_expression(tok: &Token) -> bool {
    match tok {
        Token::Word(w) if w.quote_style.is_none() => matches!(
            w.value.to_ascii_uppercase().as_str(),
            "SELECT" | "WHERE" | "AND" | "OR" | "NOT" | "ON" | "WHEN" | "THEN" | "ELSE" | "IN" | "EXISTS" | "HAVING"
                | "RETURNING" | "BY" | "SET" | "IS"
        ),
        // `,`, `(`, `)` and `;` can also precede a query slot (`FROM a, (VALUES ..)`, `((VALUES ..) x)`,
        // `INSERT INTO t (a) (VALUES ..)`), so they say nothing about the parenthesis that follows.
        Token::Word(_) | Token::EOF | Token::Comma | Token::LParen | Token::RParen | Token::SemiColon => false,
        _ => true,
    }
}

#[path = "parser_rewrite_query_gen_ops.rs"]
mod ops;
pub(super) use self::ops::*;
