//! Privilege markers, JSON keys, CTAS column lists, SELECT INTO, and domain constraint rewrites.

use super::*;

/// Rewrite the unquoted `MAINTAIN`, `SET` and `ALTER SYSTEM` privileges of a GRANT/REVOKE privilege list (a word at depth zero before
/// the `ON` keyword, right after the verb, `FOR` or a comma) into `ROLE "<placeholder>"` backed by a typed
/// [`crate::table_layout::SyntaxMarker`].
/// Statements without a top-level `ON` (role membership grants) are unchanged, so a role named `maintain`
/// still works there.
pub(super) fn maintain_privilege_marker(
    toks: &[TokenWithSpan],
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if !matches!(sig.first().and_then(|&i| bare_word(&toks[i].token)).as_deref(), Some("GRANT" | "REVOKE")) {
        return toks.to_vec();
    }
    let mut depth = 0usize;
    let mut on_at = None;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 && bare_word(t).as_deref() == Some("ON") => {
                on_at = Some(k);
                break;
            }
            _ => {}
        }
    }
    let Some(on_at) = on_at else { return toks.to_vec() };
    let mut out = toks.to_vec();
    let mut depth = 0usize;
    let mut found = Vec::new();
    for (k, &i) in sig.iter().enumerate().take(on_at) {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 && k > 0 && matches!(bare_word(t).as_deref(), Some("MAINTAIN" | "TEMP" | "SET" | "ALTER")) => {
                let prev = &toks[sig[k - 1]].token;
                let prev_ok = matches!(prev, Token::Comma) || matches!(bare_word(prev).as_deref(), Some("GRANT" | "REVOKE" | "FOR"));
                let ends = |k: usize| sig.get(k).is_some_and(|&j| matches!(toks[j].token, Token::Comma) || bare_word(&toks[j].token).as_deref() == Some("ON"));
                let word = bare_word(t);
                let marker = match word.as_deref() {
                    Some("TEMP") => None,
                    Some("SET") => Some((
                        crate::table_layout::SET_PRIVILEGE_PLACEHOLDER,
                        crate::table_layout::SyntaxMarker::SetPrivilege,
                    )),
                    Some("ALTER") => Some((
                        crate::table_layout::ALTER_SYSTEM_PRIVILEGE_PLACEHOLDER,
                        crate::table_layout::SyntaxMarker::AlterSystemPrivilege,
                    )),
                    _ => Some((
                        crate::table_layout::MAINTAIN_PRIVILEGE_PLACEHOLDER,
                        crate::table_layout::SyntaxMarker::MaintainPrivilege,
                    )),
                };
                // `SYSTEM`, the second word of its privilege.
                let system = sig.get(k + 1).filter(|&&j| bare_word(&toks[j].token).as_deref() == Some("SYSTEM")).copied();
                let next_ok = if word.as_deref() == Some("ALTER") { system.is_some() && ends(k + 2) } else { ends(k + 1) };
                if prev_ok && next_ok {
                    found.push((i, marker, system.filter(|_| word.as_deref() == Some("ALTER"))));
                }
            }
            _ => {}
        }
    }
    // Replace from the back so earlier indexes stay valid.
    for (i, marker, system) in found.into_iter().rev() {
        let span = toks[i].span;
        let Some((placeholder, kind)) = marker else {
            // sqlparser only knows `TEMPORARY`; PG accepts `TEMP` as a synonym privilege name.
            out[i] = TokenWithSpan::new(Token::make_keyword("TEMPORARY"), span);
            continue;
        };
        if let Some(j) = system {
            out.remove(j);
        }
        syntax_markers.push(crate::table_layout::SyntaxMarkerEntry { span, marker: kind });
        out[i] = TokenWithSpan::new(Token::make_keyword("ROLE"), span);
        out.insert(i + 1, marker_word(placeholder, span));
    }
    out
}

/// Remove `WITH UNIQUE [KEYS]` / `WITHOUT UNIQUE [KEYS]` from `JSON_OBJECT(..)` and `JSON_OBJECTAGG(..)`
/// calls. `WITH` additionally marks the function token with
/// [`crate::table_layout::SyntaxMarker::JsonOutputFormat`]; `WITHOUT` is the default and is simply dropped.
pub(super) fn mark_json_unique_keys(
    toks: &[TokenWithSpan],
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !(0..sig.len()).any(|k| word(k).as_deref() == Some("UNIQUE")) {
        return toks.to_vec();
    }
    let mut dropped = vec![false; toks.len()];
    let mut renamed: Vec<usize> = Vec::new();
    // One entry per open parenthesis: the index of the JSON constructor name before it, if any.
    let mut stack: Vec<Option<usize>> = Vec::new();
    for k in 0..sig.len() {
        match &toks[sig[k]].token {
            Token::LParen => {
                let name = match k.checked_sub(1).and_then(&word).as_deref() {
                    Some("JSON_OBJECT" | "JSON_OBJECTAGG") => Some(sig[k - 1]),
                    _ => None,
                };
                stack.push(name);
            }
            Token::RParen => {
                stack.pop();
            }
            _ => {
                let Some(Some(name)) = stack.last().copied() else { continue };
                let with = match word(k).as_deref() {
                    Some("WITH") => true,
                    Some("WITHOUT") => false,
                    _ => continue,
                };
                if word(k + 1).as_deref() != Some("UNIQUE") {
                    continue;
                }
                let mut last = k + 1;
                if word(k + 2).as_deref() == Some("KEYS") {
                    last = k + 2;
                }
                for &i in &sig[k..=last] {
                    dropped[i] = true;
                }
                if with {
                    renamed.push(name);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        if dropped[i] {
            continue;
        }
        match (&t.token, renamed.contains(&i)) {
            (Token::Word(w), true) => {
                syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
                    span: t.span,
                    marker: crate::table_layout::SyntaxMarker::JsonOutputFormat {
                        name: w.value.to_ascii_lowercase(),
                        unique: true,
                        note: None,
                    },
                });
                let word = Word {
                    value: crate::table_layout::JSON_UNIQUE_KEYS_PLACEHOLDER.to_string(),
                    quote_style: Some('"'),
                    keyword: Keyword::NoKeyword,
                };
                out.push(TokenWithSpan::new(Token::Word(word), t.span));
            }
            _ => out.push(t.clone()),
        }
    }
    out
}

/// `CREATE [GLOBAL|LOCAL] [TEMP|TEMPORARY|UNLOGGED] TABLE name (col, col) ... AS query`: PostgreSQL names
/// the query's output columns with a bare-name list (gram.y `create_as_target`, `opt_column_list`). sqlparser
/// 0.63 reads only typed column definitions, so the list is cut out of the tokens here (see
/// [`parse_ast_tokens`]) and its names are attached by [`attach_ctas_column_names`].
/// Returns the token indices of the `(` and of the `)` (both inclusive, into `toks`) and the names.
pub(super) fn ctas_column_name_list(toks: &[TokenWithSpan]) -> Option<(usize, usize, Vec<sqlparser::ast::Ident>)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let tok = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| tok(k).and_then(bare_word);
    // `EXPLAIN [options]` in front of the CREATE is skipped: the list belongs to the explained statement.
    let start = if word(0).as_deref() == Some("EXPLAIN") { (1..sig.len()).find(|&j| word(j).as_deref() == Some("CREATE"))? } else { 0 };
    if word(start).as_deref() != Some("CREATE") {
        return None;
    }
    let mut k = start + 1;
    while matches!(word(k).as_deref(), Some("GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
        k += 1;
    }
    if word(k).as_deref() != Some("TABLE") {
        return None;
    }
    k += 1;
    if word(k).as_deref() == Some("IF") && word(k + 1).as_deref() == Some("NOT") && word(k + 2).as_deref() == Some("EXISTS") {
        k += 3;
    }
    // `qualified_name`. Whatever follows it is not part of the name: in `CREATE TABLE t AS SELECT f(a) AS b`
    // the parenthesis belongs to the query.
    if !matches!(tok(k), Some(Token::Word(_))) {
        return None;
    }
    k += 1;
    while matches!(tok(k), Some(Token::Period)) && matches!(tok(k + 1), Some(Token::Word(_))) {
        k += 2;
    }
    if !matches!(tok(k), Some(Token::LParen)) {
        return None;
    }
    let from = sig[k];
    k += 1;
    let mut names = Vec::new();
    loop {
        let Some(Token::Word(w)) = tok(k) else {
            return None;
        };
        names.push(w.clone().into_ident(toks[sig[k]].span));
        k += 1;
        match tok(k) {
            Some(Token::Comma) => k += 1,
            Some(Token::RParen) => break,
            _ => return None,
        }
    }
    let to = sig[k];
    k += 1;
    if (k..sig.len()).any(|j| bare_word(&toks[sig[j]].token).as_deref() == Some("AS")) {
        Some((from, to, names))
    } else {
        None
    }
}

/// gram.y `CREATE TABLE qualified_name '(' OptTableElementList ')' ..`: a parenthesized list that is not a bare
/// name list is the table-element form, and that form takes no `AS`. Returns the index in `toks` of the first
/// `AS` after the closing parenthesis (outside parentheses), when the list is not a CTAS name list.
pub(super) fn ctas_as_after_element_list(toks: &[TokenWithSpan]) -> Option<usize> {
    if ctas_column_name_list(toks).is_some() {
        return None;
    }
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let tok = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| tok(k).and_then(bare_word);
    let start = if word(0).as_deref() == Some("EXPLAIN") {
        (1..sig.len()).find(|&j| word(j).as_deref() == Some("CREATE"))?
    } else {
        0
    };
    if word(start).as_deref() != Some("CREATE") {
        return None;
    }
    let mut k = start + 1;
    while matches!(word(k).as_deref(), Some("GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
        k += 1;
    }
    if word(k).as_deref() != Some("TABLE") {
        return None;
    }
    k += 1;
    if word(k).as_deref() == Some("IF") && word(k + 1).as_deref() == Some("NOT") && word(k + 2).as_deref() == Some("EXISTS") {
        k += 3;
    }
    if !matches!(tok(k), Some(Token::Word(_))) {
        return None;
    }
    k += 1;
    while matches!(tok(k), Some(Token::Period)) && matches!(tok(k + 1), Some(Token::Word(_))) {
        k += 2;
    }
    if !matches!(tok(k), Some(Token::LParen)) {
        return None;
    }
    // The element list ends at the parenthesis that closes the first `(`.
    let mut depth = 0usize;
    let mut close = k;
    loop {
        match tok(close)? {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        close += 1;
    }
    let mut depth = 0usize;
    for m in close + 1..sig.len() {
        match tok(m)? {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && word(m).as_deref() == Some("AS") => {
                return sig.get(m).copied();
            }
            _ => {}
        }
    }
    None
}

/// Put a temporary placeholder item between `SELECT` and an `INTO` that follows it, outside parentheses.
/// Returns the placeholder's span when the projection was empty; [`drop_no_targets_marker`] verifies and clears it.
pub(super) fn select_into_targets(toks: Vec<TokenWithSpan>) -> (Vec<TokenWithSpan>, Option<sqlparser::tokenizer::Span>) {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("SELECT" | "WITH" | "EXPLAIN")) {
        return (toks, None);
    }
    let mut depth = 0usize;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(_) if depth == 0 && matches!(word(k).as_deref(), Some("UNION" | "INTERSECT" | "EXCEPT")) => {
                break;
            }
            Token::Word(_) if depth == 0 && word(k).as_deref() == Some("SELECT") && word(k + 1).as_deref() == Some("INTO") => {
                let span = toks[i].span;
                let placeholder = TokenWithSpan::new(Token::make_word("x", None), span);
                let mut out = toks;
                out.insert(i + 1, placeholder);
                return (out, Some(span));
            }
            _ => {}
        }
    }
    (toks, None)
}

pub(super) fn drop_no_targets_marker(stmt: &mut Statement, span: sqlparser::tokenizer::Span) {
    let query = match stmt {
        Statement::Query(q) => q,
        Statement::Insert(ins) => match ins.source.as_mut() {
            Some(q) => q,
            None => return,
        },
        Statement::Explain { statement, .. } => return drop_no_targets_marker(statement, span),
        _ => return,
    };
    let mut body = &mut *query.body;
    while let sqlparser::ast::SetExpr::SetOperation { left, .. } = body {
        body = left;
    }
    if let sqlparser::ast::SetExpr::Select(select) = body
        && matches!(
            select.projection.as_slice(),
            [sqlparser::ast::SelectItem::UnnamedExpr(sqlparser::ast::Expr::Identifier(id))]
                if id.value == "x" && id.span == span
        )
    {
        select.projection.clear();
    }
}

/// Attach the names of a CTAS column list (see [`ctas_column_name_list`]) as untyped column definitions. This
/// is the `CreateTable.columns` form that `bind_create_table_as` reads as the output column names.
pub(super) fn attach_ctas_column_names(stmt: &mut Statement, names: Vec<sqlparser::ast::Ident>) {
    if let Statement::Explain { statement, .. } = stmt {
        return attach_ctas_column_names(statement, names);
    }
    if let Statement::CreateTable(ct) = stmt {
        ct.columns = names
            .into_iter()
            .map(|name| sqlparser::ast::ColumnDef {
                name,
                data_type: sqlparser::ast::DataType::Unspecified,
                options: Vec::new(),
            })
            .collect();
    }
}

#[path = "parser_rewrite_domain_constraints.rs"]
mod domain_constraints;
pub(super) use self::domain_constraints::{
    domain_null_constraints, domain_optional_as, drop_domain_list_as_type,
};

#[cfg(test)]
mod select_into_tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;
    use sqlparser::tokenizer::Tokenizer;

    fn tokenize(sql: &str) -> Vec<TokenWithSpan> {
        Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenize")
    }

    #[test]
    fn select_into_targets_skips_set_op_right_branch() {
        let sql = "SELECT a FROM s UNION SELECT INTO t FROM s";
        let (toks, span) = select_into_targets(tokenize(sql));
        assert!(span.is_none(), "must not inject placeholder into UNION right branch");
        assert_eq!(toks.len(), tokenize(sql).len());
    }

    #[test]
    fn drop_no_targets_marker_handles_insert_source_and_checks_span() {
        let (toks, span) = select_into_targets(tokenize("WITH c AS (SELECT 1) INSERT INTO t SELECT INTO u FROM c"));
        let span = span.expect("placeholder span");
        let mut p = Parser::new(&PostgreSqlDialect {}).with_tokens_with_locations(toks);
        let mut stmt = p.parse_statement().expect("parse rewritten insert");
        let wrong_span = sqlparser::tokenizer::Span::new(
            sqlparser::tokenizer::Location::new(99, 99),
            sqlparser::tokenizer::Location::new(99, 100),
        );
        drop_no_targets_marker(&mut stmt, wrong_span);
        if let Statement::Insert(i) = &stmt {
            let src = i.source.as_ref().expect("source");
            if let sqlparser::ast::SetExpr::Select(sel) = &*src.body {
                assert_eq!(sel.projection.len(), 1, "mismatched span must not clear projection");
            }
        }
        drop_no_targets_marker(&mut stmt, span);
        if let Statement::Insert(i) = &stmt {
            let src = i.source.as_ref().expect("source");
            if let sqlparser::ast::SetExpr::Select(sel) = &*src.body {
                assert!(sel.projection.is_empty(), "matching span must clear placeholder");
            }
        }
    }
}
