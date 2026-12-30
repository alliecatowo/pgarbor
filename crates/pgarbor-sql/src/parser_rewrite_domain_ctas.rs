//! Privilege markers, JSON keys, CTAS column lists, SELECT INTO, and domain constraint rewrites.

use super::*;

/// Prefix of the marker name part that carries the `TABLESPACE name` clause of a CREATE statement.
pub const TABLESPACE_MARKER: &str = "\0pgarbor tablespace ";

/// Prefix of the marker name part that carries `CREATE TABLE ... USING <user access method>`.
pub const TABLE_AM_MARKER: &str = "\0pgarbor table am ";

/// Name of the marker role that stands for the `MAINTAIN` privilege (PG 17+) in a GRANT/REVOKE privilege
/// list: sqlparser 0.63 has no such action, so [`maintain_privilege_marker`] rewrites it into the action
/// `ROLE "<marker>"`, which `binder::ddl_grant::privilege_bits` maps back to the MAINTAIN acl bit.
pub const MAINTAIN_PRIVILEGE_MARKER: &str = "\0pgarbor maintain";

/// Like [`MAINTAIN_PRIVILEGE_MARKER`], for the parameter privileges `SET` and `ALTER SYSTEM`. PostgreSQL accepts
/// the names for every object kind and then reports 0LP01 for the kinds that lack them.
pub const SET_PRIVILEGE_MARKER: &str = "\0pgarbor set";
pub const ALTER_SYSTEM_PRIVILEGE_MARKER: &str = "\0pgarbor alter system";

/// Rewrite the unquoted `MAINTAIN`, `SET` and `ALTER SYSTEM` privileges of a GRANT/REVOKE privilege list (a word at depth zero before
/// the `ON` keyword, right after the verb, `FOR` or a comma) into `ROLE "<marker>"`.
/// Statements without a top-level `ON` (role membership grants) are unchanged, so a role named `maintain`
/// still works there.
pub(super) fn maintain_privilege_marker(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
                    Some("SET") => Some(SET_PRIVILEGE_MARKER),
                    Some("ALTER") => Some(ALTER_SYSTEM_PRIVILEGE_MARKER),
                    _ => Some(MAINTAIN_PRIVILEGE_MARKER),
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
    for &(i, marker, system) in found.iter().rev() {
        let span = toks[i].span;
        let Some(marker) = marker else {
            // sqlparser only knows `TEMPORARY`; PG accepts `TEMP` as a synonym privilege name.
            out[i] = TokenWithSpan::new(Token::make_keyword("TEMPORARY"), span);
            continue;
        };
        if let Some(j) = system {
            out.remove(j);
        }
        out[i] = TokenWithSpan::new(Token::make_keyword("ROLE"), span);
        out.insert(i + 1, marker_word(marker, span));
    }
    out
}

/// Suffix of the function name `JSON_OBJECT` / `JSON_OBJECTAGG` when the call carried `WITH UNIQUE KEYS`.
/// sqlparser 0.63 cannot parse that clause, so [`mark_json_unique_keys`] removes it and renames the
/// function to a quoted identifier ending in this marker (it holds a NUL, which PostgreSQL identifiers
/// cannot contain); `binder::expr_json` recognizes it.
pub const JSON_UNIQUE_KEYS_MARKER: &str = "\0pgarbor json unique keys";

/// Remove `WITH UNIQUE [KEYS]` / `WITHOUT UNIQUE [KEYS]` from `JSON_OBJECT(..)` and `JSON_OBJECTAGG(..)`
/// calls. `WITH` additionally renames the function with [`JSON_UNIQUE_KEYS_MARKER`]; `WITHOUT` is the
/// default and is simply dropped.
pub(super) fn mark_json_unique_keys(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
                let value = format!("{}{}", w.value.to_ascii_lowercase(), JSON_UNIQUE_KEYS_MARKER);
                let word = Word { value, quote_style: Some('"'), keyword: Keyword::NoKeyword };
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

/// Stands for the empty target list of `SELECT INTO t FROM ..`, which sqlparser 0.63 reads only before FROM.
pub(super) const NO_TARGETS_MARKER: &str = "\0pgarbor no targets\0";

/// Put [`NO_TARGETS_MARKER`] between `SELECT` and an `INTO` that follows it, outside parentheses. The flag says
/// whether there was one; [`drop_no_targets_marker`] then takes it out of the parsed statement.
pub(super) fn select_into_targets(toks: Vec<TokenWithSpan>) -> (Vec<TokenWithSpan>, bool) {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("SELECT" | "WITH" | "EXPLAIN")) {
        return (toks, false);
    }
    let mut depth = 0usize;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(_) if depth == 0 && word(k).as_deref() == Some("SELECT") && word(k + 1).as_deref() == Some("INTO") => {
                let marker = TokenWithSpan::new(Token::make_word(NO_TARGETS_MARKER, Some('"')), toks[i].span);
                let mut out = toks;
                out.insert(i + 1, marker);
                return (out, true);
            }
            _ => {}
        }
    }
    (toks, false)
}

pub(super) fn drop_no_targets_marker(stmt: &mut Statement) {
    let query = match stmt {
        Statement::Query(q) => q,
        Statement::Explain { statement, .. } => return drop_no_targets_marker(statement),
        _ => return,
    };
    let mut body = &mut *query.body;
    while let sqlparser::ast::SetExpr::SetOperation { left, .. } = body {
        body = left;
    }
    if let sqlparser::ast::SetExpr::Select(select) = body {
        let is_marker = |item: &sqlparser::ast::SelectItem| matches!(item, sqlparser::ast::SelectItem::UnnamedExpr(Expr::Identifier(id)) if id.value == NO_TARGETS_MARKER);
        select.projection.retain(|item| !is_marker(item));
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

/// `DROP DOMAIN name [, name ...]` with more than one name is parsed as `DROP TYPE` (sqlparser's `DropDomain`
/// takes one name): the keyword is rewritten here, and the binder recognizes the form from the statement text
/// ([`is_drop_domain_text`]). A single name keeps sqlparser's `DropDomain`.
pub(super) fn drop_domain_list_as_type(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if let [a, b, rest @ ..] = sig.as_slice() {
        let is_drop_domain = bare_word(&toks[*a].token).as_deref() == Some("DROP")
            && bare_word(&toks[*b].token).as_deref() == Some("DOMAIN");
        let has_comma = rest.iter().any(|&i| matches!(toks[i].token, Token::Comma));
        if is_drop_domain && has_comma {
            out[*b] = TokenWithSpan::new(Token::make_keyword("TYPE"), toks[*b].span);
        }
        // `DROP GROUP` is another spelling of `DROP ROLE`, which sqlparser knows.
        if bare_word(&toks[*a].token).as_deref() == Some("DROP") && bare_word(&toks[*b].token).as_deref() == Some("GROUP") {
            out[*b] = TokenWithSpan::new(Token::make_keyword("ROLE"), toks[*b].span);
        }
    }
    out
}

/// `CREATE DOMAIN name [AS] type`: gram.y makes `AS` optional while sqlparser requires it. Inserts `AS` after
/// the (possibly qualified) domain name when it is missing.
pub(super) fn domain_optional_as(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, w: &str| sig.get(k).is_some_and(|&i| bare_word(&toks[i].token).as_deref() == Some(w));
    if !(is(0, "CREATE") && is(1, "DOMAIN")) {
        return toks.to_vec();
    }
    // Skip the name: word (. word)*.
    let mut k = 2;
    if !sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::Word(_))) {
        return toks.to_vec();
    }
    k += 1;
    while sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::Period))
        && sig.get(k + 1).is_some_and(|&i| matches!(toks[i].token, Token::Word(_)))
    {
        k += 2;
    }
    let Some(&next) = sig.get(k) else {
        return toks.to_vec();
    };
    if is(k, "AS") || matches!(toks[next].token, Token::EOF | Token::SemiColon) {
        return toks.to_vec();
    }
    let span = toks[next].span;
    let mut out = Vec::with_capacity(toks.len() + 2);
    out.extend_from_slice(&toks[..next]);
    out.push(TokenWithSpan::new(Token::make_keyword("AS"), span));
    out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
    out.extend_from_slice(&toks[next..]);
    out
}

/// Marker identifier standing for a domain `NOT NULL` constraint inside `CHECK (marker)` (sqlparser's
/// `CREATE DOMAIN` constraint list is table constraints only). Inserted by [`domain_null_constraints`];
/// the binder (`ddl_objects::bind_create_domain`) maps it back. It contains a NUL, so SQL cannot spell it.
pub const DOMAIN_NOT_NULL_MARKER: &str = "\0pgarbor domain not null";

/// Marker identifier standing for a domain `NULL` constraint (see [`DOMAIN_NOT_NULL_MARKER`]).
pub const DOMAIN_NULL_MARKER: &str = "\0pgarbor domain null";

/// Markers for the qualifiers `DefineDomain` refuses.
pub const DOMAIN_NOT_NULL_NO_INHERIT_MARKER: &str = "\0pgarbor domain not null no inherit";
pub const DOMAIN_CHECK_NO_INHERIT_MARKER: &str = "\0pgarbor domain check no inherit";
pub const DOMAIN_UNIQUE_MARKER: &str = "\0pgarbor domain unique";
pub const DOMAIN_PRIMARY_MARKER: &str = "\0pgarbor domain primary key";
pub const DOMAIN_FOREIGN_MARKER: &str = "\0pgarbor domain foreign key";
pub const DOMAIN_EXCLUSION_MARKER: &str = "\0pgarbor domain exclusion";
pub const DOMAIN_DEFERRABILITY_MARKER: &str = "\0pgarbor domain deferrability";
pub const DOMAIN_GENERATED_MARKER: &str = "\0pgarbor domain generated";
pub const DOMAIN_ENFORCEABILITY_MARKER: &str = "\0pgarbor domain enforceability";
pub const DOMAIN_SECOND_DEFAULT_MARKER: &str = "\0pgarbor domain second default";

/// `CREATE DOMAIN` accepts `[CONSTRAINT n] NOT NULL`, `NULL`, and `DEFAULT` after the constraints (gram.y
/// `ColQualList`), while sqlparser parses only `DEFAULT` then table constraints. Rewrites
/// `NOT NULL` / `NULL` into `CHECK (marker)` and moves the `DEFAULT` clause before the first constraint.
pub(super) fn domain_null_constraints(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, w: &str| sig.get(k).is_some_and(|&i| bare_word(&toks[i].token).as_deref() == Some(w));
    if !(is(0, "CREATE") && is(1, "DOMAIN")) {
        return toks.to_vec();
    }
    // Pass 1: replace by CHECK (marker) every depth-0 qualifier that sqlparser cannot read: NOT NULL,
    // NULL, and those that `DefineDomain` refuses.
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    // A word after a period is a field of a qualified name (`public.generated()`), never a qualifier.
    let after_dot = |k: usize| k > 0 && sig.get(k - 1).is_some_and(|&i| toks[i].token == Token::Period);
    let starts_qualifier = |k: usize| !after_dot(k) && match word(k).as_deref() {
        // Not the `DEFAULT` of `GENERATED BY DEFAULT` or of a referential `SET DEFAULT`.
        Some("DEFAULT") => !matches!(word(k.wrapping_sub(1)).as_deref(), Some("BY" | "SET")),
        Some("CONSTRAINT" | "CHECK" | "UNIQUE" | "PRIMARY" | "REFERENCES" | "EXCLUDE") => true,
        Some("DEFERRABLE" | "INITIALLY" | "GENERATED" | "ENFORCED") => true,
        Some("NOT") => matches!(word(k + 1).as_deref(), Some("NULL" | "DEFERRABLE" | "ENFORCED")),
        _ => false,
    };
    // Where the qualifier that starts at `k` and has no fixed length ends (exclusive).
    let next_qualifier = |mut k: usize| {
        let mut depth = 0usize;
        k += 1;
        while k < sig.len() {
            match &toks[sig[k]].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                Token::SemiColon | Token::EOF => break,
                _ if depth == 0 && starts_qualifier(k) => break,
                _ => {}
            }
            k += 1;
        }
        k
    };
    // (first token idx, last token idx, marker, token whose position is reported)
    let mut repl: Vec<(usize, usize, &'static str, usize)> = Vec::new();
    let mut inserts: Vec<(usize, &'static str, usize)> = Vec::new(); // (after token idx, marker, position)
    let mut depth = 0usize;
    // The name and the base type are no qualifiers, whatever unreserved words they are.
    let after_name = |mut k: usize| {
        while sig.get(k + 1).is_some_and(|&i| toks[i].token == Token::Period) {
            k += 2;
        }
        k + 1
    };
    let name_end = after_name(2);
    let mut k = after_name(if word(name_end).as_deref() == Some("AS") { name_end + 1 } else { name_end });
    let mut seen_default = false;
    // The first token of the last CHECK constraint, its CONSTRAINT name included.
    let mut check_start: Option<usize> = None;
    while k < sig.len() {
        let i = sig[k];
        // A named constraint is reported at its CONSTRAINT keyword.
        let at = if word(k.wrapping_sub(2)).as_deref() == Some("CONSTRAINT") { sig[k - 2] } else { i };
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            _ => {
                let prev = Some(&toks[sig[k - 1]].token);
                let prev_word = prev.and_then(bare_word);
                let fixed = |len: usize, marker| (sig[k + len - 1], marker, len);
                let refused = match (word(k).as_deref(), word(k + 1).as_deref()) {
                    _ if after_dot(k) => None,
                    (Some("NOT"), Some("NULL")) if prev_word.as_deref() != Some("IS") => {
                        if word(k + 2).as_deref() == Some("NO") && word(k + 3).as_deref() == Some("INHERIT") {
                            Some(fixed(4, DOMAIN_NOT_NULL_NO_INHERIT_MARKER))
                        } else {
                            Some(fixed(2, DOMAIN_NOT_NULL_MARKER))
                        }
                    }
                    (Some("NOT"), Some("DEFERRABLE")) => Some(fixed(2, DOMAIN_DEFERRABILITY_MARKER)),
                    (Some("NOT"), Some("ENFORCED")) => Some(fixed(2, DOMAIN_ENFORCEABILITY_MARKER)),
                    (Some("DEFERRABLE"), _) => Some(fixed(1, DOMAIN_DEFERRABILITY_MARKER)),
                    (Some("INITIALLY"), Some("DEFERRED" | "IMMEDIATE")) => Some(fixed(2, DOMAIN_DEFERRABILITY_MARKER)),
                    (Some("ENFORCED"), _) => Some(fixed(1, DOMAIN_ENFORCEABILITY_MARKER)),
                    (Some("NO"), Some("INHERIT")) => {
                        if let Some(start) = check_start {
                            inserts.push((sig[k + 1], DOMAIN_CHECK_NO_INHERIT_MARKER, start));
                            repl.push((i, sig[k + 1], "", i));
                            k += 1;
                        }
                        None
                    }
                    (Some(w @ ("UNIQUE" | "PRIMARY" | "REFERENCES" | "EXCLUDE" | "GENERATED")), _) => {
                        let marker = match w {
                            "UNIQUE" => DOMAIN_UNIQUE_MARKER,
                            "PRIMARY" => DOMAIN_PRIMARY_MARKER,
                            "REFERENCES" => DOMAIN_FOREIGN_MARKER,
                            "EXCLUDE" => DOMAIN_EXCLUSION_MARKER,
                            _ => DOMAIN_GENERATED_MARKER,
                        };
                        let end = next_qualifier(k);
                        Some((sig[end - 1], marker, end - k))
                    }
                    (Some("DEFAULT"), _) if seen_default && starts_qualifier(k) => {
                        let end = next_qualifier(k);
                        Some((sig[end - 1], DOMAIN_SECOND_DEFAULT_MARKER, end - k))
                    }
                    (Some("DEFAULT"), _) => {
                        seen_default = true;
                        None
                    }
                    (Some("CHECK"), _) => {
                        check_start = Some(at);
                        None
                    }
                    (Some("NULL"), _) => {
                        const STOP: &[&str] = &[
                            "DEFAULT", "AND", "OR", "NOT", "IS", "DISTINCT", "FROM", "THEN", "ELSE", "WHEN", "IN", "LIKE",
                            "ILIKE", "BETWEEN", "CASE", "AS", "ESCAPE", "SIMILAR",
                        ];
                        let operand_end = match prev {
                            Some(Token::Word(w)) => {
                                w.quote_style.is_some() || !STOP.contains(&w.value.to_ascii_uppercase().as_str())
                            }
                            Some(Token::RParen | Token::RBracket | Token::Number(..) | Token::SingleQuotedString(_)) => true,
                            _ => false,
                        };
                        operand_end.then(|| fixed(1, DOMAIN_NULL_MARKER))
                    }
                    _ => None,
                };
                if let Some((last, marker, len)) = refused {
                    repl.push((i, last, marker, at));
                    k += len - 1;
                }
            }
        }
        k += 1;
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + repl.len() * 3);
    let push_marker = |out: &mut Vec<TokenWithSpan>, marker: &str, at: usize| {
        let span = toks[at].span;
        let word = Word { value: marker.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
        out.push(TokenWithSpan::new(Token::make_keyword("CHECK"), span));
        out.push(TokenWithSpan::new(Token::LParen, span));
        out.push(TokenWithSpan::new(Token::Word(word), span));
        out.push(TokenWithSpan::new(Token::RParen, span));
    };
    let mut i = 0;
    while i < toks.len() {
        if let Some(&(first, last, marker, at)) = repl.iter().find(|r| r.0 == i) {
            if !marker.is_empty() {
                push_marker(&mut out, marker, at);
            }
            for &(after, marker, at) in inserts.iter().filter(|x| x.0 >= first && x.0 <= last) {
                debug_assert_eq!(after, last);
                push_marker(&mut out, marker, at);
            }
            i = last + 1;
        } else {
            out.push(toks[i].clone());
            i += 1;
        }
    }
    // Pass 2: move a DEFAULT clause that follows a constraint before the first constraint.
    let sig2: Vec<usize> = (0..out.len()).filter(|&i| !matches!(out[i].token, Token::Whitespace(_))).collect();
    let mut depth = 0usize;
    let mut first_constraint: Option<usize> = None;
    let mut default_at: Option<usize> = None;
    let mut default_end: Option<usize> = None;
    for &i in sig2.iter().skip(2) {
        match &out[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            Token::EOF | Token::SemiColon => {
                if default_at.is_some() && default_end.is_none() {
                    default_end = Some(i);
                }
            }
            t => match bare_word(t).as_deref() {
                Some("CONSTRAINT") | Some("CHECK") => {
                    if first_constraint.is_none() {
                        first_constraint = Some(i);
                    }
                    if default_at.is_some() && default_end.is_none() {
                        default_end = Some(i);
                    }
                }
                Some("DEFAULT") if default_at.is_none() => default_at = Some(i),
                _ => {}
            },
        }
    }
    let (Some(fc), Some(ds)) = (first_constraint, default_at) else {
        return out;
    };
    if ds < fc {
        return out;
    }
    let de = default_end.unwrap_or(out.len());
    let mut moved: Vec<TokenWithSpan> = Vec::with_capacity(out.len());
    moved.extend_from_slice(&out[..fc]);
    moved.extend_from_slice(&out[ds..de]);
    moved.extend_from_slice(&out[fc..ds]);
    moved.extend_from_slice(&out[de..]);
    moved
}
