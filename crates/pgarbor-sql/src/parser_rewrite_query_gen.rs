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

/// Whether `tok` is an operator that sqlparser's `op ANY (array)` parser rejects (`?`, `@>`, `&&`, `*`, ...).
/// It takes only the comparison, regular-expression and LIKE operators.
pub(super) fn needs_quantified_marker(tok: &Token) -> bool {
    if matches!(tok, Token::Word(_) | Token::Whitespace(_)) {
        return false;
    }
    let op = tok.to_string();
    !op.is_empty()
        && op.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c))
        && !matches!(
            op.as_str(),
            "=" | "<>" | "!=" | "<" | ">" | "<=" | ">=" | "~" | "~*" | "!~" | "!~*" | "~~" | "~~*" | "!~~" | "!~~*"
        )
}

/// Read the operator syntax in `OPERATOR([schema.]op)`, including a quoted schema identifier.
/// Returns the name used by the binder and the index of the closing parenthesis.
pub(super) fn quantified_qualified_operator(toks: &[TokenWithSpan], src: &SourceMap, i: usize) -> Option<(String, usize)> {
    let open = next_significant(toks, i + 1)?;
    if !matches!(toks[open].token, Token::LParen) {
        return None;
    }
    let first = next_significant(toks, open + 1)?;
    let next = next_significant(toks, first + 1)?;
    let (schema, op, close) = if matches!(toks[next].token, Token::Period) {
        let schema = ident_text(&toks[first].token)?;
        let op = next_significant(toks, next + 1)?;
        (Some(schema), op, next_significant(toks, op + 1)?)
    } else {
        (None, first, next)
    };
    if !matches!(toks[close].token, Token::RParen) || !operator_symbol(&toks[op], src) {
        return None;
    }
    let name = toks[op].token.to_string();
    Some((schema.map_or_else(|| name.clone(), |schema| format!("{schema}.{name}")), close))
}

/// sqlparser 0.63's quantified expression parser accepts regex operators but rejects most other operators.
/// Use a regex token to reach that parser and carry the original operator and its location to
/// the binder in a marked tuple, so that stored definitions keep it too.
pub(super) fn mark_quantified_operator(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut open = Vec::new();
    let mut marked_parens: Vec<(usize, Span, String, bool)> = Vec::new();
    let mut skip_through = None;
    for (i, t) in toks.iter().enumerate() {
        if skip_through.is_some_and(|end| i <= end) {
            continue;
        }
        let qualified = bare_word(&t.token).as_deref() == Some("OPERATOR");
        let candidate = if qualified {
            quantified_qualified_operator(toks, src, i)
        } else {
            needs_quantified_marker(&t.token).then(|| (t.token.to_string(), i))
        };
        if let Some((name, end)) = candidate
            && let Some(paren) = next_significant(toks, end + 1)
                .filter(|&j| matches!(bare_word(&toks[j].token).as_deref(), Some("ANY" | "ALL" | "SOME")))
                .and_then(|j| next_significant(toks, j + 1))
                .filter(|&j| matches!(toks[j].token, Token::LParen))
            {
                let mut rhs = next_significant(toks, paren + 1);
                while let Some(j) = rhs.filter(|&j| matches!(toks[j].token, Token::LParen)) {
                    rhs = next_significant(toks, j + 1);
                }
                if let Some(j) = rhs.filter(|&j| !matches!(toks[j].token, Token::RParen | Token::EOF)) {
                    // A sub-query takes parentheses of its own to be an element of the tuple.
                    let query = matches!(bare_word(&toks[j].token).as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE"));
                    marked_parens.push((paren, t.span, name, query));
                    skip_through = Some(end);
                    out.push(TokenWithSpan::new(Token::Tilde, t.span));
                    continue;
                }
            }
        match t.token {
            Token::LParen => {
                let marker = marked_parens.iter().position(|(p, ..)| *p == i).map(|idx| marked_parens.remove(idx));
                open.push(marker.as_ref().map_or(0, |(.., query)| 1 + usize::from(*query)));
                if let Some((_, span, name, query)) = marker {
                    syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                        span,
                        marker: crate::table_layout::SyntaxMarker::QuantifiedOperator(name),
                    });
                    out.push(t.clone());
                    out.push(TokenWithSpan::new(Token::LParen, t.span));
                    out.push(marker_word(crate::table_layout::QUANTIFIED_OPERATOR_PLACEHOLDER, span));
                    out.push(TokenWithSpan::new(Token::Comma, t.span));
                    if query {
                        out.push(TokenWithSpan::new(Token::LParen, t.span));
                    }
                    continue;
                }
            }
            Token::RParen => {
                for _ in 0..open.pop().unwrap_or(0) {
                    out.push(TokenWithSpan::new(Token::RParen, t.span));
                }
            }
            _ => {}
        }
        out.push(t.clone());
    }
    out
}

/// For `GENERATED ALWAYS AS (` starting at token `i`, the index of the `)` closing that parenthesis.
pub(super) fn generated_expr_close(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    let always = next_significant(toks, i + 1)?;
    if bare_word(&toks[always].token).as_deref() != Some("ALWAYS") {
        return None;
    }
    let as_kw = next_significant(toks, always + 1)?;
    if bare_word(&toks[as_kw].token).as_deref() != Some("AS") {
        return None;
    }
    let open = next_significant(toks, as_kw + 1)?;
    if !matches!(toks[open].token, Token::LParen) {
        return None;
    }
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// PG's grammar reads `GENERATED BY DEFAULT AS (expr)` and then refuses it: only identity columns
/// may be BY DEFAULT.
pub(super) fn reject_generated_by_default(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let is = |i: usize, word: &str| bare_word(&toks[i].token).as_deref() == Some(word);
    for i in 0..toks.len() {
        if !is(i, "GENERATED") {
            continue;
        }
        let Some(by) = next_significant(toks, i + 1).filter(|&k| is(k, "BY")) else { continue };
        let Some(default) = next_significant(toks, by + 1).filter(|&k| is(k, "DEFAULT")) else { continue };
        let Some(as_kw) = next_significant(toks, default + 1).filter(|&k| is(k, "AS")) else { continue };
        let open = next_significant(toks, as_kw + 1);
        if open.is_some_and(|k| matches!(toks[k].token, Token::LParen)) {
            let error = PgError::new(
                pgarbor_common::SqlState::SYNTAX_ERROR,
                "for a generated column, GENERATED ALWAYS must be specified",
            );
            return Err(diag::with_position(error, src.char_pos(toks[by].span.start)));
        }
    }
    Ok(())
}

/// sqlparser 0.63 reads `GENERATED ALWAYS AS (expr)` under the PostgreSQL dialect only when `STORED`
/// follows the expression, so the default kind (PG 18: VIRTUAL) and an explicit `VIRTUAL` fail at
/// the next token. Each such clause is rewritten to end with a `STORED` token (replacing `VIRTUAL`
/// when present) and its kind is recorded, in source order, as `true` for VIRTUAL.
/// [`restore_virtual_generated`] then undoes the rewrite on the AST.
pub(super) fn mark_virtual_generated(toks: &[TokenWithSpan]) -> (Vec<TokenWithSpan>, Vec<bool>) {
    let mut out = Vec::with_capacity(toks.len() + 4);
    let mut flags = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let close = match bare_word(&toks[i].token).as_deref() {
            Some("GENERATED") => generated_expr_close(toks, i),
            _ => None,
        };
        let Some(close) = close else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        out.extend_from_slice(&toks[i..=close]);
        match next_significant(toks, close + 1) {
            Some(k) if bare_word(&toks[k].token).as_deref() == Some("STORED") => {
                out.extend_from_slice(&toks[close + 1..=k]);
                flags.push(false);
                i = k + 1;
            }
            Some(k) if bare_word(&toks[k].token).as_deref() == Some("VIRTUAL") => {
                out.extend_from_slice(&toks[close + 1..k]);
                out.push(TokenWithSpan::new(Token::make_keyword("STORED"), toks[k].span));
                flags.push(true);
                i = k + 1;
            }
            _ => {
                out.push(TokenWithSpan::new(Token::make_keyword("STORED"), toks[close].span));
                flags.push(true);
                i = close + 1;
            }
        }
    }
    (out, flags)
}

/// Undo [`mark_virtual_generated`] on the parsed statement: every generated-expression option of
/// the statement's column definitions (CREATE TABLE columns and ALTER TABLE ADD COLUMN), in source
/// order, must match one recorded flag; flagged ones become `GENERATED ALWAYS AS (..) VIRTUAL`.
pub(super) fn restore_virtual_generated(stmt: &mut Statement, flags: &[bool]) -> Result<()> {
    let mut defs: Vec<&mut sqlparser::ast::ColumnDef> = Vec::new();
    match stmt {
        Statement::CreateTable(ct) => defs.extend(ct.columns.iter_mut()),
        Statement::AlterTable(at) => {
            for op in at.operations.iter_mut() {
                if let AlterTableOperation::AddColumn { column_def, .. } = op {
                    defs.push(column_def);
                }
            }
        }
        _ => {}
    }
    let mut gens: Vec<&mut ColumnOption> = Vec::new();
    for def in defs {
        for opt in def.options.iter_mut() {
            if matches!(opt.option, ColumnOption::Generated { generation_expr: Some(_), .. }) {
                gens.push(&mut opt.option);
            }
        }
    }
    if gens.len() != flags.len() {
        return Err(PgError::internal("generated column clauses do not match the statement"));
    }
    for (opt, is_virtual) in gens.into_iter().zip(flags.iter().copied()) {
        if !is_virtual {
            continue;
        }
        if let ColumnOption::Generated { generated_as, generation_expr_mode, .. } = opt {
            *generated_as = GeneratedAs::Always;
            *generation_expr_mode = Some(GeneratedExpressionMode::Virtual);
        }
    }
    Ok(())
}

/// Column-level `UNIQUE NULLS [NOT] DISTINCT` (PG gram.y `ColConstraintElem`). sqlparser 0.63 accepts the
/// clause only on table constraints, so the three tokens after a column-level `UNIQUE` are removed and
/// one flag per column-level `UNIQUE` is returned (`Some(true)` = `NOT DISTINCT`, `Some(false)` =
/// `DISTINCT`, `None` = not written); [`restore_column_unique_nulls`] puts them back on the AST.
/// A `UNIQUE` followed by `(`, `INDEX`, `CONCURRENTLY` or `USING` is not column-level.
pub(super) fn mark_column_unique_nulls(toks: &[TokenWithSpan]) -> (Vec<TokenWithSpan>, Vec<Option<bool>>) {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut flags = Vec::new();
    let mut drop = vec![false; toks.len()];
    for k in 0..sig.len() {
        if word(k).as_deref() != Some("UNIQUE") {
            continue;
        }
        let mut j = k + 1;
        let mut written = None;
        if word(j).as_deref() == Some("NULLS") {
            if word(j + 1).as_deref() == Some("NOT") && word(j + 2).as_deref() == Some("DISTINCT") {
                written = Some(true);
                j += 3;
            } else if word(j + 1).as_deref() == Some("DISTINCT") {
                written = Some(false);
                j += 2;
            } else {
                continue;
            }
        }
        let table_level = sig.get(j).is_some_and(|&i| matches!(toks[i].token, Token::LParen))
            || matches!(word(j).as_deref(), Some("INDEX" | "CONCURRENTLY" | "USING"));
        if table_level {
            continue;
        }
        flags.push(written);
        if written.is_some() {
            for &i in &sig[k + 1..j] {
                drop[i] = true;
            }
        }
    }
    if flags.iter().all(Option::is_none) {
        return (toks.to_vec(), Vec::new());
    }
    let kept = toks.iter().enumerate().filter(|(i, _)| !drop[*i]).map(|(_, t)| t.clone()).collect();
    (kept, flags)
}

/// Re-attach the flags of [`mark_column_unique_nulls`] to the column-level `UNIQUE` options, in order.
pub(super) fn restore_column_unique_nulls(stmt: &mut Statement, flags: &[Option<bool>]) -> Result<()> {
    if flags.is_empty() {
        return Ok(());
    }
    let mut defs: Vec<&mut sqlparser::ast::ColumnDef> = Vec::new();
    match stmt {
        Statement::CreateTable(ct) => defs.extend(ct.columns.iter_mut()),
        Statement::AlterTable(at) => {
            for op in at.operations.iter_mut() {
                if let AlterTableOperation::AddColumn { column_def, .. } = op {
                    defs.push(column_def);
                }
            }
        }
        _ => {}
    }
    let mut uniques = Vec::new();
    for def in defs {
        for opt in def.options.iter_mut() {
            if let ColumnOption::Unique(u) = &mut opt.option {
                uniques.push(u);
            }
        }
    }
    if uniques.len() != flags.len() {
        return Err(PgError::internal("UNIQUE column constraints do not match the statement"));
    }
    for (u, flag) in uniques.into_iter().zip(flags.iter().copied()) {
        match flag {
            Some(true) => u.nulls_distinct = sqlparser::ast::NullsDistinctOption::NotDistinct,
            Some(false) => u.nulls_distinct = sqlparser::ast::NullsDistinctOption::Distinct,
            None => {}
        }
    }
    Ok(())
}
