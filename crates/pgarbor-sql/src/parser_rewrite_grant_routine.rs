//! Routine/domain/foreign predicates, GRANT signature rewrites, and table/index storage clauses.

use super::*;

/// Does this statement text start with `ALTER PROCEDURE` (the first two unquoted words)? Used by the
/// binder, which sees `ALTER FUNCTION` in the AST for both forms (see [`alter_procedure_as_function`]).
pub fn is_alter_procedure_text(text: &str) -> bool {
    verb_object_text(text, "ALTER", "PROCEDURE")
}

/// Does this statement text start with `ALTER ROUTINE` (the first two unquoted words)? The binder then
/// resolves any routine kind (PG `OBJECT_ROUTINE`), see [`alter_procedure_as_function`].
pub fn is_alter_routine_text(text: &str) -> bool {
    verb_object_text(text, "ALTER", "ROUTINE")
}

/// Does this statement text start with `DROP ROUTINE` (the first two unquoted words)? The binder then
/// resolves any routine kind (PG `OBJECT_ROUTINE`), see [`drop_routine_as_function`].
pub fn is_drop_routine_text(text: &str) -> bool {
    verb_object_text(text, "DROP", "ROUTINE")
}

/// Does this statement text start with `DROP DOMAIN` (the first two unquoted words)? The binder then reads a
/// `DROP TYPE` AST (from [`drop_domain_list_as_type`]) as a domain drop.
pub fn is_drop_domain_text(text: &str) -> bool {
    verb_object_text(text, "DROP", "DOMAIN")
}

/// Is `text` an `<verb> FOREIGN TABLE` statement? The parser takes the FOREIGN out.
pub fn is_foreign_table_text(text: &str, verb: &str) -> bool {
    let dialect = PostgreSqlDialect {};
    Tokenizer::new(&dialect, text)
        .tokenize_with_location()
        .is_ok_and(|toks| crate::foreign_table::without_foreign(&toks, verb).is_some())
}

/// ALTER FOREIGN TABLE without an OPTIONS action, which `parser_extra` reads itself.
pub(super) fn is_foreign_table_alter(toks: &[TokenWithSpan]) -> bool {
    !parser_extra::alters_table_options(toks)
}

/// Do the first two unquoted words of `text` read `<verb> <object>`?
pub(super) fn verb_object_text(text: &str, verb: &str, object: &str) -> bool {
    let dialect = PostgreSqlDialect {};
    let Ok(toks) = Tokenizer::new(&dialect, text).tokenize() else {
        return false;
    };
    let words: Vec<String> = toks
        .iter()
        .filter_map(|t| match t {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        })
        .take(2)
        .collect();
    matches!(words.as_slice(), [a, b] if a == verb && b == object)
}

/// `ROUTINE`, `ROUTINES` and `PROCEDURES` object-kind keywords of GRANT/REVOKE, as (token index, keyword).
/// sqlparser 0.63 has none of them: `ON ROUTINE name` (any routine kind), `ALL ROUTINES IN SCHEMA s` (functions
/// and procedures) and `ALL PROCEDURES IN SCHEMA s`. `ROUTINE` counts only right after `ON` and before a name, so `ON routine TO r` and
/// `ON routine.t` still name a table (PG keeps ROUTINE unreserved).
pub(super) fn routine_object_keywords(toks: &[TokenWithSpan]) -> Vec<(usize, &'static str)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut out = Vec::new();
    if !matches!(sig.first().and_then(|&i| bare_word(&toks[i].token)).as_deref(), Some("GRANT" | "REVOKE")) {
        return out;
    }
    for (k, &i) in sig.iter().enumerate() {
        let prev = k.checked_sub(1).and_then(|p| bare_word(&toks[sig[p]].token));
        let next = sig.get(k + 1).map(|&j| &toks[j].token);
        let next_word = next.and_then(bare_word);
        match bare_word(&toks[i].token).as_deref() {
            Some("ROUTINE")
                if prev.as_deref() == Some("ON")
                    && matches!(next, Some(Token::Word(_)))
                    && !matches!(next_word.as_deref(), Some("TO" | "FROM")) =>
            {
                out.push((i, "ROUTINE"));
            }
            Some("ROUTINES") if prev.as_deref() == Some("ALL") && next_word.as_deref() == Some("IN") => {
                out.push((i, "ROUTINES"));
            }
            Some("PROCEDURES") if prev.as_deref() == Some("ALL") && next_word.as_deref() == Some("IN") => {
                out.push((i, "PROCEDURES"));
            }
            _ => {}
        }
    }
    out
}

/// Rewrite the keywords of [`routine_object_keywords`] into the sqlparser forms: `ROUTINE` becomes
/// `FUNCTION`, the others become `FUNCTIONS`. The binder reads the original keyword back from the
/// statement text ([`grant_routine_text`], `dispatch::GRANT_ROUTINE_KEY`).
pub(super) fn routine_grant_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    for (i, keyword) in routine_object_keywords(toks) {
        let replacement = if keyword == "ROUTINE" { "FUNCTION" } else { "FUNCTIONS" };
        out[i] = TokenWithSpan::new(Token::make_keyword(replacement), toks[i].span);
    }
    out
}

/// Stands for the empty signature `f()` of a GRANT or REVOKE, which sqlparser's list of argument types
/// cannot tell from a name written without one.
pub const NO_ARGUMENTS_TYPE: &str = "pgarbor no arguments";

/// `GRANT | REVOKE ... ON FUNCTION | PROCEDURE | ROUTINE f([argmode] [argname] type, ...)`: only the
/// types of the input arguments identify a routine (gram.y `function_with_argtypes`), and sqlparser
/// reads nothing but types, so modes, names and OUT arguments are removed.
pub(super) fn grant_signature_types(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return Ok(toks.to_vec());
    }
    let Some(on) = (1..sig.len()).find(|&k| {
        word(k).as_deref() == Some("ON") && matches!(word(k + 1).as_deref(), Some("FUNCTION" | "PROCEDURE" | "ROUTINE"))
    }) else {
        return Ok(toks.to_vec());
    };
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0;
    let mut k = on + 2;
    while k < sig.len() && !matches!(word(k).as_deref(), Some("TO" | "FROM")) {
        if toks[sig[k]].token != Token::LParen {
            k += 1;
            continue;
        }
        let Some(close) = closing_paren(toks, sig[k]) else { break };
        let next = sig.partition_point(|&i| i <= close);
        let list = &toks[sig[k] + 1..close];
        // An empty entry in a list (`f(, int)`) is a syntax error: leave the text as written.
        if has_empty_entry(list) {
            k = next;
            continue;
        }
        let kept = match signature_types(list, sig[k] + 1) {
            Ok(kept) => kept,
            Err(at) => {
                let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
                return Err(match src.char_pos(toks[at].span.start) {
                    Some(pos) => err.with_position(pos),
                    None => err,
                });
            }
        };
        out.extend_from_slice(&toks[copied..=sig[k]]);
        for (n, arg) in kept.iter().enumerate() {
            if n > 0 {
                out.push(TokenWithSpan::new(Token::Comma, toks[close].span));
            }
            out.extend_from_slice(arg);
        }
        if kept.is_empty() {
            out.push(TokenWithSpan::new(Token::make_word(NO_ARGUMENTS_TYPE, Some('"')), toks[close].span));
        }
        copied = close;
        k = next;
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}

/// True when a comma-delimited argument list has an empty entry and more than one entry. `f()` has
/// one entry with no tokens and is allowed; `f(, int)` and `f(int,)` are not.
pub(super) fn has_empty_entry(list: &[TokenWithSpan]) -> bool {
    let mut depth = 0usize;
    let mut entries = 1usize;
    let mut empty = true;
    let mut any_empty = false;
    for t in list {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                any_empty |= empty;
                entries += 1;
                empty = true;
                continue;
            }
            _ => {}
        }
        if !matches!(t.token, Token::Whitespace(_)) {
            empty = false;
        }
    }
    any_empty |= empty;
    entries > 1 && any_empty
}

/// The input argument types of a routine signature list, in order. `base` is the index of the list's
/// first token; Err holds the index of the token where PostgreSQL reports the syntax error. An all-blank
/// list is `f()`, which has no types.
pub(super) fn signature_types(list: &[TokenWithSpan], base: usize) -> std::result::Result<Vec<&[TokenWithSpan]>, usize> {
    if list.iter().all(|t| matches!(t.token, Token::Whitespace(_))) {
        return Ok(Vec::new());
    }
    let mut kept = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for i in 0..=list.len() {
        let end = i == list.len();
        if !end {
            match list[i].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                _ => {}
            }
            if !(depth == 0 && list[i].token == Token::Comma) {
                continue;
            }
        }
        match signature_arg(&list[start..i]) {
            SignatureArg::Out => {}
            SignatureArg::Input(arg) => kept.push(arg),
            SignatureArg::Malformed(offset) => return Err(base + start + offset),
        }
        start = i + 1;
    }
    Ok(kept)
}

/// One entry of a routine signature: an OUT argument, an input argument's type, or a malformed entry
/// (the offset of the token where PostgreSQL reports the error).
pub(super) enum SignatureArg<'a> {
    Out,
    Input(&'a [TokenWithSpan]),
    Malformed(usize),
}

/// The type tokens of one argument of a routine signature; a malformed entry has a mode or name with no type.
pub(super) fn signature_arg(mut arg: &[TokenWithSpan]) -> SignatureArg<'_> {
    let total = arg.len();
    fn skip_space(mut t: &[TokenWithSpan]) -> &[TokenWithSpan] {
        while t.first().is_some_and(|t| matches!(t.token, Token::Whitespace(_))) {
            t = &t[1..];
        }
        t
    }
    fn is_type(t: &[TokenWithSpan]) -> bool {
        let dialect = PostgreSqlDialect {};
        let mut parser = Parser::new(&dialect).with_tokens_with_locations(t.to_vec());
        parser.parse_data_type().is_ok() && parser.peek_token().token == Token::EOF
    }
    let mut out = false;
    let mut named = false;
    loop {
        arg = skip_space(arg);
        // A mode or name with no type ends at the separator after it, which is where PostgreSQL stops.
        let Some(first) = arg.first() else { return SignatureArg::Malformed(total) };
        match bare_word(&first.token).as_deref() {
            Some("OUT") => out = true,
            Some("IN" | "INOUT" | "VARIADIC") => {}
            // A second word that is not part of the type makes the first the argument's name, which must be an identifier.
            _ if !named && !is_type(arg) && !skip_space(&arg[1..]).is_empty() => {
                if !matches!(first.token, Token::Word(_)) {
                    return SignatureArg::Malformed(total - arg.len());
                }
                named = true;
            }
            _ => break,
        }
        arg = &arg[1..];
    }
    if out { SignatureArg::Out } else { SignatureArg::Input(arg) }
}

/// Joins schema and name in the one identifier sqlparser allows after `CREATE DOMAIN ... COLLATE`.
pub const COLLATION_QUALIFIER: char = '\u{1}';

/// `CREATE DOMAIN d AS t COLLATE schema.name`: sqlparser takes a bare identifier there, so the two
/// parts become one quoted identifier that the binder splits at [`COLLATION_QUALIFIER`].
pub(super) fn qualified_domain_collation(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") || word(1).as_deref() != Some("DOMAIN") {
        return toks.to_vec();
    }
    let part = |k: usize| match &toks[sig[k]].token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_lowercase()),
        Token::Word(w) => Some(w.value.clone()),
        _ => None,
    };
    let mut depth = 0usize;
    for k in 2..sig.len().saturating_sub(3) {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        // The domain's own COLLATE, not one inside a CHECK or DEFAULT expression.
        if depth != 0 || word(k).as_deref() != Some("COLLATE") || toks[sig[k + 2]].token != Token::Period {
            continue;
        }
        let (Some(schema), Some(name)) = (part(k + 1), part(k + 3)) else { continue };
        let joined = format!("{schema}{COLLATION_QUALIFIER}{name}");
        let span = Span::new(toks[sig[k + 1]].span.start, toks[sig[k + 3]].span.end);
        let mut out = toks[..sig[k + 1]].to_vec();
        out.push(TokenWithSpan::new(Token::make_word(&joined, Some('"')), span));
        out.extend_from_slice(&toks[sig[k + 3] + 1..]);
        return out;
    }
    toks.to_vec()
}

/// The routine object keyword of a GRANT/REVOKE statement text: `"routine"` for `ON ROUTINE`,
/// `"all routines"` or `"all procedures"` for `ALL ROUTINES | PROCEDURES IN SCHEMA`, `None` for every other statement.
pub fn grant_routine_text(text: &str) -> Option<&'static str> {
    let dialect = PostgreSqlDialect {};
    let toks = Tokenizer::new(&dialect, text).tokenize_with_location().ok()?;
    if language_privilege_statement(&toks).is_some() {
        return Some("language");
    }
    if let Some((_, kind)) = type_privilege_statement(&toks) {
        return Some(kind);
    }
    if large_object_privilege_statement(&toks).is_some() {
        return Some("large object");
    }
    if let Some((_, kind)) = schema_like_privilege_statement(&toks) {
        return Some(kind);
    }
    routine_object_keywords(&toks).first().map(|(_, keyword)| match *keyword {
        "ROUTINE" => "routine",
        "ROUTINES" => "all routines",
        _ => "all procedures",
    })
}

/// `GRANT | REVOKE [GRANT OPTION FOR] ALL [PRIVILEGES] (a, b) ON ..`: sqlparser knows no column list after ALL, so
/// it becomes the four privileges a column has, each with the list. PostgreSQL treats both alike (`ExecGrant_Attribute`).
pub(super) fn all_column_privileges(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let token = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| token(k).and_then(bare_word);
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return toks.to_vec();
    }
    let all = if word(1).as_deref() == Some("GRANT") && word(3).as_deref() == Some("FOR") { 4 } else { 1 };
    let open = if word(all + 1).as_deref() == Some("PRIVILEGES") { all + 2 } else { all + 1 };
    if word(all).as_deref() != Some("ALL") || token(open) != Some(&Token::LParen) {
        return toks.to_vec();
    }
    let Some(close) = (open..sig.len()).find(|&k| token(k) == Some(&Token::RParen)) else { return toks.to_vec() };
    let mut out = toks[..sig[all]].to_vec();
    let span = toks[sig[all]].span;
    for (n, privilege) in ["SELECT", "INSERT", "UPDATE", "REFERENCES"].into_iter().enumerate() {
        if n > 0 {
            out.push(TokenWithSpan::new(Token::Comma, span));
        }
        out.push(TokenWithSpan::new(Token::make_keyword(privilege), span));
        out.extend_from_slice(&toks[sig[open]..=sig[close]]);
    }
    out.extend_from_slice(&toks[sig[close] + 1..]);
    out
}

/// `GRANT|REVOKE .. ON FUNCTION|PROCEDURE|ROUTINE f(..), g(..) ..`: the token ranges of the routines after the
/// first, each with the comma before it. sqlparser knows only one.
pub(super) fn further_routines(toks: &[TokenWithSpan]) -> std::result::Result<Vec<std::ops::Range<usize>>, usize> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut found = Vec::new();
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return Ok(found);
    }
    let Some(on) = (1..sig.len()).find(|&k| word(k).as_deref() == Some("ON")) else { return Ok(found) };
    // `ON routine.t` and `ON function, u` name tables: the keyword is an object kind only before a name.
    let name_follows = sig.get(on + 2).is_some_and(|&i| matches!(toks[i].token, Token::Word(_)));
    if !name_follows || !matches!(word(on + 1).as_deref(), Some("FUNCTION" | "PROCEDURE" | "ROUTINE")) {
        return Ok(found);
    }
    let mut depth = 0usize;
    // The comma that opens the routine being scanned, and the `sig` position just after it.
    let mut open: Option<(usize, usize)> = None;
    for k in on + 2..sig.len() {
        let i = sig[k];
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                if let Some((from, start)) = open.replace((i, k + 1)) {
                    found.push(routine_range(toks, from, &sig[start..=k])?);
                }
            }
            t if depth == 0 && matches!(bare_word(t).as_deref(), Some("TO" | "FROM")) => {
                if let Some((from, start)) = open {
                    found.push(routine_range(toks, from, &sig[start..=k])?);
                }
                return Ok(found);
            }
            _ => {}
        }
    }
    Ok(Vec::new())
}

/// One later routine of a GRANT/REVOKE list, from the comma before it (`from`) to the token that ends it
/// (`seg`'s last entry: the next comma, TO or FROM). Its name must be `ColId ( . ColId )*` with an optional
/// argument list, as PostgreSQL's `function_with_argtypes` takes it. `Err` is the first token that is not.
pub(super) fn routine_range(toks: &[TokenWithSpan], from: usize, seg: &[usize]) -> std::result::Result<std::ops::Range<usize>, usize> {
    let end = seg.len() - 1;
    let tok = |p: usize| &toks[seg[p]].token;
    let mut p = 0;
    loop {
        if p >= end || !matches!(tok(p), Token::Word(_)) {
            return Err(seg[p]);
        }
        p += 1;
        if p < end && matches!(tok(p), Token::Period) {
            p += 1;
        } else {
            break;
        }
    }
    if p < end && matches!(tok(p), Token::LParen) {
        let mut depth = 0usize;
        let close = (p..end).find(|&q| {
            match tok(q) {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        });
        match close {
            Some(q) => p = q + 1,
            None => return Err(seg[end]),
        }
    }
    if p < end {
        return Err(seg[p]);
    }
    Ok(from..seg[end])
}

/// The routines after the first that a GRANT/REVOKE statement names, each as a GRANT of its own for the
/// binder to look up.
pub fn grant_further_routines(text: &str) -> Vec<String> {
    let Ok(toks) = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize_with_location() else { return Vec::new() };
    let entry = |range: std::ops::Range<usize>| toks[range].iter().skip(1).map(|t| t.token.to_string()).collect::<String>();
    further_routines(&toks).unwrap_or_default().into_iter().map(|range| format!("GRANT EXECUTE ON FUNCTION {} TO PUBLIC", entry(range))).collect()
}
