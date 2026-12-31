//! Privilege statement helpers, PG lexical tokens, USING alias, CURRENT OF, and CTE SEARCH/CYCLE.

use super::*;

/// `GRANT` or `REVOKE` of a privilege on types or domains (`ON TYPE name`, `ON DOMAIN name`): the token
/// index of the keyword and `"type"` / `"domain"`. A table named `type` or `domain` (`ON type TO role`,
/// `ON domain.t`) does not match: no name follows the keyword there.
pub(super) fn type_privilege_statement(toks: &[TokenWithSpan]) -> Option<(usize, &'static str)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on = (0..sig.len()).find(|&k| word(k).as_deref() == Some("ON"))?;
    let kind = match word(on + 1).as_deref() {
        Some("TYPE") => "type",
        Some("DOMAIN") => "domain",
        _ => return None,
    };
    let named = sig.get(on + 2).is_some_and(|&i| matches!(toks[i].token, Token::Word(_)))
        && !matches!(word(on + 2).as_deref(), Some("TO" | "FROM"));
    named.then(|| (sig[on + 1], kind))
}

/// A GRANT/REVOKE privilege that carries a column list although it is not a column privilege
/// (`GRANT DELETE (a) ON t ...`): PG `ExecuteGrantStmt` rejects it with 0LP01
/// `invalid privilege type DELETE for column`. Returns the privilege's PG spelling.
pub(super) fn non_column_privilege_with_columns(toks: &[TokenWithSpan]) -> Option<&'static str> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if !matches!(sig.first().and_then(|&i| bare_word(&toks[i].token)).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let mut depth = 0usize;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 => match bare_word(t).as_deref() {
                Some("ON") => return None,
                Some(w @ ("DELETE" | "TRUNCATE" | "TRIGGER" | "USAGE" | "EXECUTE" | "CONNECT" | "TEMP" | "TEMPORARY" | "MAINTAIN")) => {
                    let opens = sig.get(k + 1).is_some_and(|&j| matches!(toks[j].token, Token::LParen));
                    if opens {
                        return Some(match w {
                            "DELETE" => "DELETE",
                            "TRUNCATE" => "TRUNCATE",
                            "TRIGGER" => "TRIGGER",
                            "USAGE" => "USAGE",
                            "EXECUTE" => "EXECUTE",
                            "CONNECT" => "CONNECT",
                            "MAINTAIN" => "MAINTAIN",
                            _ => "TEMPORARY",
                        });
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    None
}

/// `GRANT` or `REVOKE` on a language (`ON LANGUAGE name`). Returns the first privilege of the list that
/// languages cannot hold (only `USAGE` and `ALL` exist for them), as PG `ExecGrant_Language` words it,
/// or `None` when the statement is not a language grant or all privileges are valid.
pub(super) fn language_privilege_statement(toks: &[TokenWithSpan]) -> Option<std::result::Result<(), pgarbor_common::PgError>> {
    let words: Vec<String> = toks
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .map(|t| match &t.token {
            Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
            Token::Word(_) => String::from("(quoted)"),
            Token::Comma => String::from(","),
            _ => String::new(),
        })
        .collect();
    if !matches!(words.first().map(String::as_str), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on_at = words.iter().position(|w| w == "ON")?;
    if words.get(on_at + 1).map(String::as_str) != Some("LANGUAGE") || words.get(on_at + 2).is_none_or(|w| w.is_empty()) {
        return None;
    }
    let mut start = 1;
    if words.get(1).map(String::as_str) == Some("GRANT") && words.get(2).map(String::as_str) == Some("OPTION") {
        start = 4; // REVOKE GRANT OPTION FOR
    }
    for w in &words[start.min(on_at)..on_at] {
        if w.is_empty() || matches!(w.as_str(), "," | "USAGE" | "ALL" | "PRIVILEGES" | "FOR") {
            continue;
        }
        let name = if w == "TEMP" { "TEMPORARY" } else { w.as_str() };
        return Some(Err(pgarbor_common::PgError::new(pgarbor_common::SqlState(*b"0LP01"), format!("invalid privilege type {name} for language"))));
    }
    Some(Ok(()))
}

/// `GRANT` or `REVOKE ... ON {FOREIGN DATA WRAPPER | FOREIGN SERVER | TABLESPACE} name [, ...]`: the statement
/// with the object kind spelled `SCHEMA`, and the kind.
pub(super) fn schema_like_privilege_statement(toks: &[TokenWithSpan]) -> Option<(Vec<TokenWithSpan>, &'static str)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on = (0..sig.len()).find(|&k| word(k).as_deref() == Some("ON"))?;
    let (rest, kind) = match (word(on + 1).as_deref(), word(on + 2).as_deref(), word(on + 3).as_deref()) {
        (Some("FOREIGN"), Some("DATA"), Some("WRAPPER")) => (2, "foreign-data wrapper"),
        (Some("FOREIGN"), Some("SERVER"), _) => (1, "foreign server"),
        // `GRANT .. ON tablespace TO r` names a table: the word is not reserved.
        (Some("TABLESPACE"), next, _) if !matches!(next, Some("TO" | "FROM")) => {
            sig.get(on + 2).filter(|&&i| matches!(toks[i].token, Token::Word(_)))?;
            (0, "tablespace")
        }
        _ => return None,
    };
    let mut out = toks.to_vec();
    out[sig[on + 1]].token = Token::make_keyword("SCHEMA");
    for k in 0..rest {
        out[sig[on + 2 + k]].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
    }
    Some((out, kind))
}

/// sqlparser has no `ON LANGUAGE`: parse it as `ON SCHEMA`. The binder reads the original keyword back from
/// the statement text ([`grant_routine_text`]).
/// `GRANT` or `REVOKE ... ON LARGE OBJECT oid [, ...]`: the statement with `LARGE OBJECT` spelled `SCHEMA`
/// and each OID (PG `NumericOnly`, so possibly signed) quoted as a name, or `None` for other statements.
pub(super) fn large_object_privilege_statement(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on = (0..sig.len()).find(|&k| word(k).as_deref() == Some("ON"))?;
    // The signed text of the number that starts at `k`, and where its digits are. A `+` says nothing.
    let number = |k: usize| {
        let (sign, at) = match toks[*sig.get(k)?].token {
            Token::Plus => ("", k + 1),
            Token::Minus => ("-", k + 1),
            _ => ("", k),
        };
        match &toks[*sig.get(at)?].token {
            Token::Number(digits, _) => Some((format!("{sign}{digits}"), at)),
            _ => None,
        }
    };
    if word(on + 1).as_deref() != Some("LARGE") || word(on + 2).as_deref() != Some("OBJECT") || number(on + 3).is_none() {
        return None;
    }
    let mut out = toks.to_vec();
    out[sig[on + 1]].token = Token::make_keyword("SCHEMA");
    out[sig[on + 2]].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
    let mut k = on + 3;
    while let Some((text, at)) = number(k) {
        if at > k {
            out[sig[k]].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
        }
        out[sig[at]].token = Token::make_word(&text, Some('"'));
        if !sig.get(at + 1).is_some_and(|&i| matches!(toks[i].token, Token::Comma)) {
            break;
        }
        k = at + 2;
    }
    Some(out)
}

pub(super) fn keyword_as_schema(mut toks: Vec<TokenWithSpan>, at: usize) -> Vec<TokenWithSpan> {
    if let Some(t) = toks.get_mut(at) {
        t.token = Token::make_keyword("SCHEMA");
    }
    toks
}

pub(super) fn language_grant_as_schema(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let keyword = toks.iter_mut().find(|t| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("LANGUAGE")));
    if let Some(t) = keyword {
        t.token = Token::make_keyword("SCHEMA");
    }
    toks
}

/// Is `word` the tail of a PostgreSQL octal or binary integer literal after its `0`: `o`/`b` (either case),
/// then digits of that radix with single underscores between digits (scan.l `octinteger`, `bininteger`:
/// `0[oO](_?{octdigit})+`). sqlparser reads `0o273` as the number `0` followed by the word `o273`.
pub(super) fn is_radix_tail(word: &str) -> bool {
    let mut chars = word.chars();
    let radix = match chars.next() {
        Some('b' | 'B') => 2,
        Some('o' | 'O') => 8,
        // sqlparser tokenizes only a lowercase `0x` prefix itself; `0XFFFF` arrives as `0` + `XFFFF`.
        Some('X') => 16,
        _ => return false,
    };
    let (mut seen_digit, mut prev_underscore) = (false, false);
    for c in chars {
        if c == '_' {
            if prev_underscore {
                return false;
            }
            prev_underscore = true;
        } else if c.is_digit(radix) {
            seen_digit = true;
            prev_underscore = false;
        } else {
            return false;
        }
    }
    seen_digit && !prev_underscore
}

/// PostgreSQL lexical forms that sqlparser tokenizes differently, normalized before parsing:
/// * `0b101` / `0o17` (binary and octal integers, scan.l) arrive as `0` + a word; they become one
///   `Number` token whose text keeps the prefix (the binder converts it, `literal::number_to_const`);
/// * adjacent string constants separated by whitespace that contains a newline (`'foo'\n'bar'`) are one
///   constant (scan.l `quotecontinue`); a block comment or no newline between them is not continuation;
/// * the postfix operators `ISNULL` and `NOTNULL` after an operand become `IS NULL` / `IS NOT NULL`.
pub(super) fn pg_lexical_tokens(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    use sqlparser::tokenizer::Whitespace;
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        match &toks[i].token {
            Token::Number(n, _) if n.as_str() == "0" => {
                if let Some(next) = toks.get(i + 1)
                    && let Token::Word(w) = &next.token
                        && w.quote_style.is_none() && next.span.start == toks[i].span.end && is_radix_tail(&w.value) {
                            let span = Span::new(toks[i].span.start, next.span.end);
                            out.push(TokenWithSpan::new(Token::Number(format!("0{}", w.value), false), span));
                            i += 2;
                            continue;
                        }
            }
            Token::SingleQuotedString(first)
            | Token::NationalStringLiteral(first)
            | Token::EscapedStringLiteral(first)
            | Token::UnicodeStringLiteral(first)
            | Token::HexStringLiteral(first)
            | Token::SingleQuotedByteStringLiteral(first) => {
                let mut value = first.clone();
                let mut last = i;
                let mut k = i + 1;
                loop {
                    let mut newline = false;
                    let mut ok = true;
                    let mut j = k;
                    while let Some(Token::Whitespace(ws)) = toks.get(j).map(|t| &t.token) {
                        match ws {
                            Whitespace::Space | Whitespace::Tab => {}
                            Whitespace::Newline | Whitespace::SingleLineComment { .. } => newline = true,
                            Whitespace::MultiLineComment(_) => ok = false,
                        }
                        j += 1;
                    }
                    match toks.get(j).map(|t| &t.token) {
                        Some(Token::SingleQuotedString(more)) if ok && newline => {
                            value.push_str(more);
                            last = j;
                            k = j + 1;
                        }
                        _ => break,
                    }
                }
                if last > i {
                    let span = Span::new(toks[i].span.start, toks[last].span.end);
                    let token = match &toks[i].token {
                        Token::NationalStringLiteral(_) => Token::NationalStringLiteral(value),
                        Token::EscapedStringLiteral(_) => Token::EscapedStringLiteral(value),
                        Token::UnicodeStringLiteral(_) => Token::UnicodeStringLiteral(value),
                        Token::HexStringLiteral(_) => Token::HexStringLiteral(value),
                        Token::SingleQuotedByteStringLiteral(_) => Token::SingleQuotedByteStringLiteral(value),
                        _ => Token::SingleQuotedString(value),
                    };
                    out.push(TokenWithSpan::new(token, span));
                    i = last + 1;
                    continue;
                }
            }
            Token::Word(w) if w.quote_style.is_none() => {
                let negated = w.value.eq_ignore_ascii_case("notnull");
                if (negated || w.value.eq_ignore_ascii_case("isnull"))
                    && follows_operand(&out)
                    && !next_significant(&toks, i + 1).is_some_and(|k| matches!(toks[k].token, Token::LParen))
                {
                    let span = toks[i].span;
                    let mut words = vec!["IS"];
                    if negated {
                        words.push("NOT");
                    }
                    words.push("NULL");
                    for (n, word) in words.into_iter().enumerate() {
                        if n > 0 {
                            out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
                        }
                        out.push(TokenWithSpan::new(Token::make_word(word, None), span));
                    }
                    i += 1;
                    continue;
                }
            }
            _ => {}
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// Qualifier of the extra `USING` list entry that carries a join alias (no user identifier can hold
/// a NUL-free control character written this way by accident).
pub(crate) const USING_ALIAS_MARKER: &str = "\u{1}using_alias";

/// `JOIN ... USING (cols) AS alias` (PG 14 `join_using_alias`), which sqlparser cannot carry. Only a
/// plain column-name list matches, so `MERGE ... USING (SELECT ..) AS s` is untouched.
pub(super) fn mark_using_alias(mut toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut i = 0;
    while i < toks.len() {
        i += 1;
        if bare_word(&toks[i - 1].token).as_deref() != Some("USING") {
            continue;
        }
        let Some(open) = next_significant(&toks, i) else { continue };
        if !matches!(toks[open].token, Token::LParen) {
            continue;
        }
        let mut k = open + 1;
        let mut names = 0;
        let close = loop {
            let Some(w) = next_significant(&toks, k) else { break None };
            if !matches!(toks[w].token, Token::Word(_)) {
                break None;
            }
            if names == 0 && matches!(bare_word(&toks[w].token).as_deref(), Some("SELECT" | "VALUES" | "WITH" | "TABLE")) {
                break None;
            }
            names += 1;
            let Some(sep) = next_significant(&toks, w + 1) else { break None };
            match toks[sep].token {
                Token::Comma => k = sep + 1,
                Token::RParen => break Some(sep),
                _ => break None,
            }
        };
        let Some(close) = close else { continue };
        let Some(as_at) = next_significant(&toks, close + 1) else { continue };
        if bare_word(&toks[as_at].token).as_deref() != Some("AS") {
            continue;
        }
        let Some(alias) = next_significant(&toks, as_at + 1) else { continue };
        let Token::Word(word) = &toks[alias].token else { continue };
        // The alias is a `ColId`. The marker entry below would take any keyword, so look at it now.
        if word.quote_style.is_none()
            && crate::strict_check::NON_COLID_KEYWORDS.contains(&word.value.to_ascii_lowercase().as_str())
        {
            return Err(crate::strict_check::at_token(&toks[alias], src));
        }
        // `(a, b) AS x` becomes `(a, b, "<marker>".x)`; the binder takes the entry back out.
        let (as_span, close_span) = (toks[as_at].span, toks[close].span);
        let mut name = toks[alias].clone();
        if let Token::Word(word) = &mut name.token {
            word.keyword = Keyword::NoKeyword;
        }
        let entry = [
            TokenWithSpan::new(Token::Comma, close_span),
            TokenWithSpan::new(Token::make_word(USING_ALIAS_MARKER, Some('"')), close_span),
            TokenWithSpan::new(Token::Period, as_span),
            name,
            TokenWithSpan::new(Token::RParen, close_span),
        ];
        toks.splice(close..=alias, entry);
    }
    Ok(toks)
}

/// Rewrite the `WHERE CURRENT OF cursor` of an UPDATE or DELETE (gram.y `where_or_current_clause`)
/// into `WHERE "<placeholder>"(cursor)` backed by [`crate::table_layout::SyntaxMarker::CurrentOf`].
pub(super) fn mark_where_current_of(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let mut out = Vec::with_capacity(toks.len() + 2);
    // Per open parenthesis, once its statement has started: that statement takes the clause.
    let mut positioned = vec![None];
    let mut previous: Option<usize> = None;
    let mut i = 0;
    while i < toks.len() {
        match &toks[i].token {
            Token::Whitespace(_) => {
                out.push(toks[i].clone());
                i += 1;
                continue;
            }
            Token::LParen => positioned.push(None),
            Token::RParen if positioned.len() > 1 => {
                positioned.pop();
            }
            Token::SemiColon => positioned = vec![None],
            _ => {}
        }
        // Most of these keywords are unreserved and name columns, tables and CTEs too. One starts a
        // statement only here: first, around a parenthesis (a CTE's body or what follows the WITH
        // list), or after the words of EXPLAIN, PREPARE, CREATE RULE and BEGIN ATOMIC.
        let starts = previous.is_none_or(|p| {
            matches!(toks[p].token, Token::SemiColon | Token::LParen | Token::RParen)
                || ["EXPLAIN", "ANALYZE", "ANALYSE", "VERBOSE", "AS", "ATOMIC", "ALSO", "INSTEAD"].iter().any(|w| word(p, w))
        });
        if let Some(top @ None) = positioned.last_mut().filter(|_| starts) {
            if word(i, "UPDATE") || word(i, "DELETE") {
                *top = Some(true);
            } else if ["SELECT", "INSERT", "MERGE", "DO"].iter().any(|w| word(i, w)) {
                *top = Some(false);
            }
        }
        previous = Some(i);
        out.push(toks[i].clone());
        i += 1;
        if !word(i - 1, "WHERE") || positioned.last() != Some(&Some(true)) {
            continue;
        }
        let Some(current) = next_significant(toks, i) else { continue };
        let Some(of) = next_significant(toks, current + 1) else { continue };
        let Some(name) = next_significant(toks, of + 1) else { continue };
        if !word(current, "CURRENT") || !word(of, "OF") {
            continue;
        }
        if !matches!(toks[name].token, Token::Word(_)) {
            return Err(unexpected_token(toks, name, src));
        }
        if let Some(after) = next_significant(toks, name + 1)
            && !matches!(toks[after].token, Token::SemiColon | Token::RParen | Token::EOF) && !word(after, "RETURNING") {
                return Err(unexpected_token(toks, after, src));
            }
        syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
            span: toks[current].span,
            marker: crate::table_layout::SyntaxMarker::CurrentOf,
        });
        out.push(synth(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), toks[current].span));
        out.push(marker_word(crate::table_layout::CURRENT_OF_PLACEHOLDER, toks[current].span));
        out.push(synth(Token::LParen, toks[of].span));
        out.push(toks[name].clone());
        out.push(synth(Token::RParen, toks[name].span));
        previous = Some(name);
        i = name + 1;
    }
    Ok(out)
}

/// 42601 at a token, or at the end of the text.
pub(crate) fn unexpected_token(toks: &[TokenWithSpan], at: usize, src: &SourceMap) -> PgError {
    if matches!(toks[at].token, Token::EOF) {
        return PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, "syntax error at end of input");
    }
    let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
    match src.char_pos(toks[at].span.start) {
        Some(pos) => err.with_position(pos),
        None => err,
    }
}

/// Remove the `SEARCH` / `CYCLE` marker separators `\x1e` and `\x1f` from a field, reversibly.
pub(super) fn escape_marker_field(field: &str) -> String {
    field.replace('\x1b', "\x1b0").replace('\x1e', "\x1b1").replace('\x1f', "\x1b2")
}

/// The inverse of [`escape_marker_field`].
pub(crate) fn unescape_marker_field(field: &str) -> String {
    field.replace("\x1b1", "\x1e").replace("\x1b2", "\x1f").replace("\x1b0", "\x1b")
}

/// `WITH [RECURSIVE] q AS (...) SEARCH {BREADTH|DEPTH} FIRST BY cols SET col` and `... CYCLE cols SET col
/// [TO v DEFAULT d] USING path` (gram.y `opt_search_clause`, `opt_cycle_clause`). sqlparser has neither, so
/// the clauses become an extra item `, "name" AS (SELECT 1)`, the name holding their parts: separated by `\x1f`, a
/// `search` record is (`S`, position, `B`|`D`, column, columns..) and a `cycle` record is (`C`, position,
/// mark, path, `TO` text, `DEFAULT` text, its position, columns..), records separated by `\x1e`. Names and texts are escaped
/// ([`escape_marker_field`]), since quoted names and literals may hold either separator. Anything else is left
/// for the parser to reject.
pub(super) fn mark_cte_search_cycle(
    toks: Vec<TokenWithSpan>,
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let tok = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let is = |k: usize, w: &str| word(k).as_deref() == Some(w);
    let name = |k: usize| tok(k).and_then(ident_text).map(|n| escape_marker_field(&n));
    let pos = |k: usize| sig.get(k).and_then(|&i| src.char_pos(toks[i].span.start)).unwrap_or(0);
    // `a, b, c SET`: the names and the index of `SET`.
    let names_then_set = |mut k: usize| -> Option<(Vec<String>, usize)> {
        let mut names = Vec::new();
        loop {
            names.push(name(k)?);
            if matches!(tok(k + 1), Some(Token::Comma)) {
                k += 2;
            } else {
                return is(k + 1, "SET").then_some((names, k + 1));
            }
        }
    };
    let text = |from: usize, to: usize| -> String {
        let written: String = sig[from..to].iter().map(|&i| match &toks[i].token { Token::EscapedStringLiteral(_) | Token::SingleQuotedString(_) => match (src.byte_offset(toks[i].span.start), src.byte_offset(toks[i].span.end)) { (Some(s), Some(e)) => format!("{} ", src.slice(s, e)), _ => format!("{} ", toks[i].token) }, t => format!("{t} ") }).collect();
        escape_marker_field(&written)
    };
    let search = |k: usize| -> Option<(String, usize)> {
        let order = match word(k + 1).as_deref() {
            Some("BREADTH") => "B",
            Some("DEPTH") => "D",
            _ => return None,
        };
        if !is(k, "SEARCH") || !is(k + 2, "FIRST") || !is(k + 3, "BY") {
            return None;
        }
        let (cols, set) = names_then_set(k + 4)?;
        let record = format!("S\x1f{}\x1f{order}\x1f{}\x1f{}", pos(k), name(set + 1)?, cols.join("\x1f"));
        Some((record, set + 2))
    };
    let cycle = |k: usize| -> Option<(String, usize)> {
        if !is(k, "CYCLE") {
            return None;
        }
        let (cols, set) = names_then_set(k + 1)?;
        let mark = name(set + 1)?;
        let mut at = set + 2;
        let (mut to, mut default) = ("TRUE".to_string(), "FALSE".to_string());
        let mut default_at = 0;
        if is(at, "TO") {
            let split = (at + 1..sig.len()).find(|&j| is(j, "DEFAULT"))?;
            let using = (split + 1..sig.len()).find(|&j| is(j, "USING"))?;
            default_at = pos(split + 1);
            to = text(at + 1, split);
            default = text(split + 1, using);
            at = using;
        }
        if !is(at, "USING") {
            return None;
        }
        let record = format!("C\x1f{}\x1f{mark}\x1f{}\x1f{to}\x1f{default}\x1f{default_at}\x1f{}", pos(k), name(at + 1)?, cols.join("\x1f"));
        Some((record, at + 2))
    };
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0usize;
    for k in 1..sig.len() {
        if sig[k] < copied || !matches!(tok(k - 1), Some(Token::RParen)) {
            continue;
        }
        let mut records = Vec::new();
        let mut end = k;
        if let Some((record, next)) = search(end) {
            records.push(record);
            end = next;
        }
        if let Some((record, next)) = cycle(end) {
            records.push(record);
            end = next;
        }
        if records.is_empty() {
            continue;
        }
        let span = toks[sig[k]].span;
        let payload = records.join("\x1e");
        syntax_markers.push(crate::table_layout::SyntaxMarkerEntry {
            span,
            marker: crate::table_layout::SyntaxMarker::CteSearchCycle(payload),
        });
        out.extend_from_slice(&toks[copied..sig[k]]);
        out.push(TokenWithSpan::new(Token::Comma, span));
        out.push(marker_word(crate::table_layout::CTE_SEARCH_CYCLE_PLACEHOLDER, span));
        out.push(TokenWithSpan::new(Token::make_keyword("AS"), span));
        out.push(TokenWithSpan::new(Token::LParen, span));
        out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), span));
        out.push(TokenWithSpan::new(Token::Number("1".into(), false), span));
        out.push(TokenWithSpan::new(Token::RParen, span));
        copied = sig[end - 1] + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    out
}
