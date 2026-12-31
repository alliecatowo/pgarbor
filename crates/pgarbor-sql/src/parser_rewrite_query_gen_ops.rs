//! Quantified operator, generated column, and column-level UNIQUE NULLS [NOT] DISTINCT rewrites.

use super::super::*;

/// Whether `tok` is an operator that sqlparser's `op ANY (array)` parser rejects (`?`, `@>`, `&&`, `*`, ...).
/// It takes only the comparison, regular-expression and LIKE operators.
pub(in crate::parser) fn needs_quantified_marker(tok: &Token) -> bool {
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
pub(in crate::parser) fn quantified_qualified_operator(toks: &[TokenWithSpan], src: &SourceMap, i: usize) -> Option<(String, usize)> {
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
pub(in crate::parser) fn mark_quantified_operator(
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
pub(in crate::parser) fn generated_expr_close(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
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
pub(in crate::parser) fn reject_generated_by_default(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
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
pub(in crate::parser) fn mark_virtual_generated(toks: &[TokenWithSpan]) -> (Vec<TokenWithSpan>, Vec<bool>) {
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
pub(in crate::parser) fn restore_virtual_generated(stmt: &mut Statement, flags: &[bool]) -> Result<()> {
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
pub(in crate::parser) fn mark_column_unique_nulls(toks: &[TokenWithSpan]) -> (Vec<TokenWithSpan>, Vec<Option<bool>>) {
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
pub(in crate::parser) fn restore_column_unique_nulls(stmt: &mut Statement, flags: &[Option<bool>]) -> Result<()> {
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
