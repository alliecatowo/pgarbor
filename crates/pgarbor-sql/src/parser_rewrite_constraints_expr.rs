//! NOT NULL / ALTER CONSTRAINT markers, access method/tablespace alters, and array/INCLUDE checks.

use super::*;

/// Prefix of the constraint name of a `VALIDATE CONSTRAINT` item that stands for `ALTER CONSTRAINT`
/// (see [`mark_alter_constraint`]).
pub const ALTER_CONSTRAINT_MARKER: &str = "\0pgarbor alter constraint:";

/// Marker identifier standing for a table constraint `NOT NULL column` inside `CHECK (marker + column)`.
pub const TABLE_NOT_NULL_MARKER: &str = "\0pgarbor table not null";

/// A column's `[CONSTRAINT n] NOT NULL NO INHERIT`, which sqlparser lacks, becomes the table constraint
/// `[CONSTRAINT n] NOT NULL column NO INHERIT` behind that column (PG collects both in one list).
pub(super) fn column_not_null_no_inherit(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let head: Vec<String> = (0..6).filter_map(word).collect();
    if head.first().is_none_or(|w| w != "CREATE") || head.iter().all(|w| w != "TABLE") {
        return toks;
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut moved: Vec<TokenWithSpan> = Vec::new();
    let (mut copied, mut depth, mut column) = (0usize, 0i32, 0usize);
    for k in 0..sig.len() {
        let at = sig[k];
        let ends = depth == 1 && matches!(toks[at].token, Token::Comma | Token::RParen);
        if ends && !moved.is_empty() {
            out.extend_from_slice(&toks[copied..at]);
            out.append(&mut moved);
            copied = at;
        }
        // Brackets nest too: the comma of `DEFAULT ARRAY[1, 2]` separates array elements, not table elements.
        match toks[at].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth -= 1,
            _ => {}
        }
        if depth == 1 && matches!(toks[at].token, Token::LParen | Token::Comma) {
            column = k + 1;
        }
        let no_inherit = ["NOT", "NULL", "NO", "INHERIT"].iter().enumerate().all(|(n, w)| word(k + n).as_deref() == Some(*w));
        if depth != 1 || !no_inherit {
            continue;
        }
        let start = if k >= 2 && word(k - 2).as_deref() == Some("CONSTRAINT") { k - 2 } else { k };
        // At the head of an element this is the table constraint itself.
        if start <= column || sig[start] < copied {
            continue;
        }
        let name = toks[sig[column]].clone();
        let space = TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), name.span);
        moved.push(TokenWithSpan::new(Token::Comma, name.span));
        for &i in &sig[start..k + 2] {
            moved.extend([toks[i].clone(), space.clone()]);
        }
        moved.extend([name, space.clone(), toks[sig[k + 2]].clone(), space, toks[sig[k + 3]].clone()]);
        out.extend_from_slice(&toks[copied..sig[start]]);
        copied = sig[k + 3] + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    out
}

/// PG 18 table constraint `[CONSTRAINT n] NOT NULL column [NO INHERIT] [NOT VALID]`, which sqlparser
/// lacks, becomes a CHECK holding a marker. CREATE TABLE ignores `NOT VALID` there.
pub(super) fn mark_table_not_null(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let head: Vec<String> = (0..6).filter_map(word).collect();
    let create = head.first().is_some_and(|w| w == "CREATE") && head.iter().any(|w| w == "TABLE");
    let alter = head.first().is_some_and(|w| w == "ALTER") && head.iter().skip(1).take(2).any(|w| w == "TABLE");
    if !create && !alter {
        return toks;
    }
    let mut depth = 0i32;
    // (first token replaced, the column name, replacement)
    let mut edits: Vec<(usize, usize)> = Vec::new();
    for k in 0..sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        if word(k).as_deref() != Some("NOT") || word(k + 1).as_deref() != Some("NULL") {
            continue;
        }
        if !sig.get(k + 2).is_some_and(|&i| matches!(toks[i].token, Token::Word(_))) {
            continue;
        }
        let start = if k >= 2 && word(k - 2).as_deref() == Some("CONSTRAINT") { k - 2 } else { k };
        let Some(before) = start.checked_sub(1) else { continue };
        let element = if create {
            depth == 1 && matches!(toks[sig[before]].token, Token::LParen | Token::Comma)
        } else {
            depth == 0 && word(before).as_deref() == Some("ADD")
        };
        if element {
            edits.push((sig[k], sig[k + 2]));
        }
    }
    if edits.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 8 * edits.len());
    let mut i = 0;
    let mut edits = edits.into_iter().peekable();
    while i < toks.len() {
        let Some((from, column)) = edits.next_if(|&(from, _)| from == i) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let span = toks[from].span;
        let space = || TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
        for token in [
            Token::make_word("CHECK", None),
            Token::LParen,
            Token::make_word(TABLE_NOT_NULL_MARKER, Some('"')),
            Token::Plus,
        ] {
            out.push(TokenWithSpan::new(token, span));
            out.push(space());
        }
        out.push(toks[column].clone());
        out.push(TokenWithSpan::new(Token::RParen, toks[column].span));
        i = column + 1;
        if !create {
            // gram.y takes the attributes in any order; sqlparser wants NO INHERIT before NOT VALID.
            let rest: Vec<usize> =
                (i..toks.len()).filter(|&j| !matches!(toks[j].token, Token::Whitespace(_))).take(4).collect();
            let words: Vec<String> = rest.iter().filter_map(|&j| bare_word(&toks[j].token)).collect();
            if words == ["NOT", "VALID", "NO", "INHERIT"] {
                let space = out.last().map(|t| TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), t.span));
                for &j in &[rest[2], rest[3], rest[0], rest[1]] {
                    out.extend(space.clone());
                    out.push(toks[j].clone());
                }
                i = rest[3] + 1;
            }
        }
        if create {
            // Drop a trailing NOT VALID, after an optional NO INHERIT.
            let mut rest = (i..toks.len()).filter(|&j| !matches!(toks[j].token, Token::Whitespace(_)));
            let mut next = rest.next();
            let is = |j: Option<usize>, w: &str| j.and_then(|j| bare_word(&toks[j].token)).as_deref() == Some(w);
            if is(next, "NO") {
                rest.next();
                next = rest.next();
            }
            if is(next, "NOT") {
                let valid = rest.next();
                if let (Some(not), Some(valid)) = (next, valid.filter(|_| is(valid, "VALID"))) {
                    out.extend_from_slice(&toks[i..not]);
                    i = valid + 1;
                }
            }
        }
    }
    out
}

/// `ALTER TABLE t ALTER CONSTRAINT name { [NOT] ENFORCED | [NOT] DEFERRABLE | INITIALLY .. }` (gram.y
/// `AlterConstraintStmt`, `ConstraintAttributeSpec`). sqlparser lacks it, so the item becomes
/// `VALIDATE CONSTRAINT "<marker>DIE Q:name"`: one flag each for deferrable, initially deferred, enforced and
/// inherit (`y`, `n`, or `-` when not written) and one for a quoted name. `NOT VALID` is refused here.
pub(super) fn mark_alter_constraint(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0usize;
    for k in 2..sig.len() {
        if word(k).as_deref() != Some("ALTER") || word(k + 1).as_deref() != Some("CONSTRAINT") {
            continue;
        }
        let Some(&name_at) = sig.get(k + 2) else { continue };
        let Token::Word(name) = &toks[name_at].token else { continue };
        let pos = |j: usize| sig.get(j).and_then(|&i| src.char_pos(toks[i].span.start));
        let conflict = |j: usize| {
            PgError::syntax("conflicting constraint properties", pos(j))
        };
        // [deferrable, initially deferred, enforced, inherit]
        let mut flags: [Option<bool>; 4] = [None; 4];
        let mut j = k + 3;
        let mut last = k + 2;
        // `INHERIT` is a form of its own; `NO INHERIT` is one of the attributes.
        if word(j).as_deref() == Some("INHERIT") {
            flags[3] = Some(true);
            last = j;
            j += 1;
            if !matches!(sig.get(j).map(|&i| &toks[i].token), None | Some(Token::Comma | Token::SemiColon)) {
                let written = sig.get(j).map(|&i| toks[i].token.to_string()).unwrap_or_default();
                return Err(PgError::syntax(format!("syntax error at or near \"{written}\""), pos(j)));
            }
        }
        while flags[3] != Some(true) && j < sig.len() {
            let (not, no) = (word(j).as_deref() == Some("NOT"), word(j).as_deref() == Some("NO"));
            let at = j + usize::from(not || no);
            if no && word(at).as_deref() != Some("INHERIT") {
                break;
            }
            if not && word(at).as_deref() == Some("VALID") {
                let err = PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "constraints cannot be altered to be NOT VALID");
                return Err(match pos(j) {
                    Some(p) => err.with_position(p),
                    None => err,
                });
            }
            let (slot, value, end) = match word(at).as_deref() {
                Some("INHERIT") if no => (3, false, at),
                Some("DEFERRABLE") => (0, !not, at),
                Some("ENFORCED") => (2, !not, at),
                Some("INITIALLY") if !not => match word(at + 1).as_deref() {
                    Some("DEFERRED") => (1, true, at + 1),
                    Some("IMMEDIATE") => (1, false, at + 1),
                    _ => break,
                },
                _ => break,
            };
            if flags[slot].is_some_and(|v| v != value) {
                return Err(conflict(j));
            }
            flags[slot] = Some(value);
            if flags[0] == Some(false) && flags[1] == Some(true) {
                return Err(PgError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE", pos(j)));
            }
            last = end;
            j = end + 1;
        }
        if !matches!(sig.get(j).map(|&i| &toks[i].token), None | Some(Token::Comma | Token::SemiColon)) {
            // gram.y parses `NOT`, `INITIALLY`, and `NO` as two-token clauses, so the error lands on the next token.
            let at = j + usize::from(matches!(word(j).as_deref(), Some("NOT" | "INITIALLY" | "NO")));
            let msg = match sig.get(at).map(|&i| toks[i].token.to_string()) {
                Some(written) => format!("syntax error at or near \"{written}\""),
                None => "syntax error at end of input".to_owned(),
            };
            return Err(PgError::syntax(msg, pos(at)));
        }
        let flag = |f: Option<bool>| match f {
            Some(true) => 'y',
            Some(false) => 'n',
            None => '-',
        };
        let marked = format!(
            "{ALTER_CONSTRAINT_MARKER}{}{}{}{}{}:{}",
            flag(flags[0]),
            flag(flags[1]),
            flag(flags[2]),
            flag(flags[3]),
            flag(Some(name.quote_style.is_some())),
            name.value
        );
        out.extend_from_slice(&toks[copied..sig[k]]);
        out.push(TokenWithSpan::new(Token::make_keyword("VALIDATE"), toks[sig[k]].span));
        out.extend_from_slice(&toks[sig[k] + 1..name_at]);
        out.push(TokenWithSpan::new(Token::make_word(&marked, Some('"')), toks[name_at].span));
        copied = sig[last] + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}

/// Prefix of the constraint name of a `VALIDATE CONSTRAINT` item that stands for `SET ACCESS METHOD`
/// (see [`mark_set_access_method`]). The method name follows; nothing follows for `DEFAULT`.
pub const SET_ACCESS_METHOD_MARKER: &str = "\0pgarbor set access method:";

/// The same for `SET TABLESPACE`; the tablespace name follows.
pub const SET_TABLESPACE_MARKER: &str = "\0pgarbor set tablespace:";

/// `ALTER TABLE t SET ACCESS METHOD { name | DEFAULT }` (gram.y `AT_SetAccessMethod`) and `SET TABLESPACE name`.
/// sqlparser lacks them, so the item becomes `VALIDATE CONSTRAINT "<marker>name"`.
pub(super) fn mark_set_access_method(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0usize;
    for k in 2..sig.len() {
        // A method named `set` belongs to the clause before it and starts no clause of its own.
        if sig[k] < copied || word(k).as_deref() != Some("SET") {
            continue;
        }
        let (marker, name_k) = match (word(k + 1).as_deref(), word(k + 2).as_deref()) {
            (Some("ACCESS"), Some("METHOD")) => (SET_ACCESS_METHOD_MARKER, k + 3),
            (Some("TABLESPACE"), _) => (SET_TABLESPACE_MARKER, k + 2),
            _ => continue,
        };
        let Some(&name_at) = sig.get(name_k) else {
            if marker == SET_TABLESPACE_MARKER {
                return Err(unexpected_token(&toks, toks.len() - 1, src));
            }
            continue;
        };
        let name = if marker == SET_ACCESS_METHOD_MARKER && word(name_k).as_deref() == Some("DEFAULT") {
            String::new()
        } else {
            match ident_text(&toks[name_at].token) {
                Some(n) => n,
                None => continue,
            }
        };
        let span = toks[sig[k]].span;
        out.extend_from_slice(&toks[copied..sig[k]]);
        out.push(TokenWithSpan::new(Token::make_keyword("VALIDATE"), span));
        out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
        out.push(TokenWithSpan::new(Token::make_keyword("CONSTRAINT"), span));
        out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
        out.push(TokenWithSpan::new(Token::make_word(&format!("{marker}{name}"), Some('"')), toks[name_at].span));
        copied = name_at + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}

/// PostgreSQL takes no indirection after an `ARRAY[..]` constructor (gram.y `ARRAY array_expr` is a `c_expr`
/// without `opt_indirection`), so `ARRAY[1,2][1]` is a syntax error at the `[`. sqlparser reads the subscript
/// onto any expression, so it is rejected here.
pub(super) fn reject_array_constructor_subscript(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    for i in 0..toks.len() {
        if bare_word(&toks[i].token).as_deref() != Some("ARRAY") {
            continue;
        }
        let Some(open) = next_significant(toks, i + 1) else { continue };
        if !matches!(toks[open].token, Token::LBracket) {
            continue;
        }
        let Some(close) = bracket_close(toks, open) else { continue };
        let Some(next) = next_significant(toks, close + 1) else { continue };
        if matches!(toks[next].token, Token::LBracket) {
            return Err(diag::syntax_error_near("[", src.char_pos(toks[next].span.start)));
        }
    }
    Ok(())
}

/// `CREATE [UNIQUE] INDEX .. INCLUDE (elements)`: gram.y accepts an expression as an included element
/// (`index_elem`), and PG's `DefineIndex` rejects it as 0A000 with no position. sqlparser's `INCLUDE`
/// takes bare identifiers only, so the statement is rejected here when a group element contains a `(`.
/// Only that first `INCLUDE (` group of the index statement is examined.
pub(super) fn reject_include_expressions(toks: &[TokenWithSpan]) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let is_lparen = |k: usize| sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::LParen));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(());
    }
    // `INDEX` is unreserved, so it counts only here: elsewhere it can name the object being created.
    let index_at = if word(1).as_deref() == Some("UNIQUE") { 2 } else { 1 };
    if word(index_at).as_deref() != Some("INDEX") {
        return Ok(());
    }
    // The key group comes before the INCLUDE clause. Skip it (and every other
    // parenthesized group) so calls named include inside expressions do not match.
    let mut k = index_at + 1;
    let mut inc = None;
    let mut seen_keys = false;
    while k < sig.len() {
        if seen_keys && word(k).as_deref() == Some("WHERE") {
            break;
        }
        if seen_keys && word(k).as_deref() == Some("INCLUDE") && is_lparen(k + 1) {
            inc = Some(k);
            break;
        }
        if is_lparen(k) {
            seen_keys = true;
            let next = after_group(toks, &sig, k);
            if next == k { break; }
            k = next;
        } else {
            k += 1;
        }
    }
    let Some(inc) = inc else { return Ok(()) };
    let end = after_group(toks, &sig, inc + 1).saturating_sub(1);
    if (inc + 2..end).any(is_lparen) {
        return Err(expression_in_include());
    }
    Ok(())
}

pub(super) fn expression_in_include() -> PgError {
    PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "expressions are not supported in included columns")
}
