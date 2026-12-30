//! Procedure parameter modes, view options, VARIADIC, BETWEEN SYMMETRIC, TRIM, and star rewrites.

use super::*;

/// `CREATE|DROP|ALTER FUNCTION|PROCEDURE name(p OUT type, ..)`: PG `func_arg` also accepts the mode AFTER the
/// parameter name (`param_name arg_class func_type`), while sqlparser only takes it before. Swap the two
/// tokens (spans stay in place) so the parameter reads `OUT p type`.
pub(super) fn param_name_before_mode(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let words: Vec<String> = sig.iter().filter_map(|&i| bare_word(&toks[i].token)).take(4).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    if !matches!(words.as_slice(), ["CREATE" | "DROP" | "ALTER", "FUNCTION" | "PROCEDURE" | "ROUTINE", ..] | ["CREATE", "OR", "REPLACE", "FUNCTION" | "PROCEDURE", ..]) {
        return toks.to_vec();
    }
    let Some(kind_at) = sig.iter().position(|&i| matches!(bare_word(&toks[i].token).as_deref(), Some("FUNCTION" | "PROCEDURE" | "ROUTINE"))) else {
        return toks.to_vec();
    };
    let mut k = kind_at + 1;
    while k < sig.len() && matches!(toks[sig[k]].token, Token::Word(_) | Token::Period) {
        k += 1;
    }
    if k >= sig.len() || !matches!(toks[sig[k]].token, Token::LParen) {
        return toks.to_vec();
    }
    let is_mode = |i: usize| matches!(bare_word(&toks[i].token).as_deref(), Some("IN" | "OUT" | "INOUT" | "VARIADIC"));
    let mut swaps: Vec<(usize, usize)> = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for &i in &sig[k + 1..] {
        let closes_item = match toks[i].token {
            Token::LParen => {
                depth += 1;
                false
            }
            Token::RParen if depth == 0 => true,
            Token::RParen => {
                depth -= 1;
                false
            }
            Token::Comma if depth == 0 => true,
            _ => false,
        };
        if !closes_item {
            item.push(i);
            continue;
        }
        if let [a, b, _, ..] = item.as_slice()
            && matches!(toks[*a].token, Token::Word(_)) && !is_mode(*a) && is_mode(*b) {
                swaps.push((*a, *b));
            }
        item.clear();
        if matches!(toks[i].token, Token::RParen) {
            break;
        }
    }
    if swaps.is_empty() {
        return toks.to_vec();
    }
    let mut out = toks.to_vec();
    for (a, b) in swaps {
        let ta = out[a].token.clone();
        out[a].token = out[b].token.clone();
        out[b].token = ta;
    }
    out
}

/// Insert [`UNNAMED_PARAM_MARKER`] before the type of each unnamed parameter of
/// `CREATE [OR REPLACE] PROCEDURE name(...)`. A parameter is unnamed when the text after its optional
/// mode (IN/OUT/INOUT) and before any `DEFAULT`/`=` is exactly one data type: `integer`,
/// `double precision`, `t`. `x integer` and `x double precision` are named.
pub(super) fn unnamed_procedure_params(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let head: Vec<String> = sig.iter().filter_map(|&i| bare_word(&toks[i].token)).take(4).collect();
    let head_refs: Vec<&str> = head.iter().map(String::as_str).collect();
    if !matches!(head_refs.as_slice(), ["CREATE", "PROCEDURE", ..] | ["CREATE", "OR", "REPLACE", "PROCEDURE", ..]) {
        return toks.to_vec();
    }
    // The name (`word [. word]*`) follows PROCEDURE; the parameter list opens at the next `(`.
    let Some(proc_at) = sig.iter().position(|&i| bare_word(&toks[i].token).as_deref() == Some("PROCEDURE")) else {
        return toks.to_vec();
    };
    let mut k = proc_at + 1;
    while k < sig.len() && matches!(toks[sig[k]].token, Token::Word(_) | Token::Period) {
        k += 1;
    }
    if k >= sig.len() || !matches!(toks[sig[k]].token, Token::LParen) {
        return toks.to_vec();
    }
    // Split the list on top-level commas; each item is a list of significant token indexes.
    let mut marks: Vec<usize> = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for &i in &sig[k + 1..] {
        let closes_list = match toks[i].token {
            Token::LParen => {
                depth += 1;
                false
            }
            Token::RParen if depth == 0 => true,
            Token::RParen => {
                depth -= 1;
                false
            }
            Token::Comma if depth == 0 => true,
            _ => false,
        };
        if !closes_list {
            item.push(i);
            continue;
        }
        if let Some(at) = unnamed_param_at(toks, &item) {
            marks.push(at);
        }
        item.clear();
        if matches!(toks[i].token, Token::RParen) {
            break;
        }
    }
    let mut out = Vec::with_capacity(toks.len() + marks.len());
    for (i, t) in toks.iter().enumerate() {
        if marks.contains(&i) {
            let word = Word { value: UNNAMED_PARAM_MARKER.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
            out.push(TokenWithSpan::new(Token::Word(word), t.span));
        }
        out.push(t.clone());
    }
    out
}

/// Token index where the unnamed marker goes for one parameter (its type), `None` when the parameter
/// is named or has no type. `item` holds significant token indexes of the parameter.
pub(super) fn unnamed_param_at(toks: &[TokenWithSpan], item: &[usize]) -> Option<usize> {
    let mode_len = match item.first().and_then(|&i| bare_word(&toks[i].token)).as_deref() {
        Some("IN" | "OUT" | "INOUT") => 1,
        _ => 0,
    };
    let type_toks: Vec<usize> = item
        .get(mode_len..)?
        .iter()
        .copied()
        .take_while(|&i| !matches!(toks[i].token, Token::Eq) && bare_word(&toks[i].token).as_deref() != Some("DEFAULT"))
        .collect();
    let first = *type_toks.first()?;
    let last = *type_toks.last()?;
    let mut parts: Vec<TokenWithSpan> = type_toks.iter().map(|&i| toks[i].clone()).collect();
    parts.push(TokenWithSpan::new(Token::EOF, Span::new(toks[last].span.end, toks[last].span.end)));
    let dialect = PostgreSqlDialect {};
    let mut p = nesting::parser(&dialect, parts).ok()?;
    let is_type_only = p.parse_data_type().is_ok() && matches!(p.peek_token().token, Token::EOF);
    if is_type_only {
        Some(first)
    } else {
        None
    }
}

/// Insert `= TRUE` after each bare option name in the `WITH (...)` list of `CREATE [OR REPLACE]
/// [TEMP|TEMPORARY] [RECURSIVE] [MATERIALIZED] VIEW` (PG `def_elem` without `= arg`, which means
/// boolean true). sqlparser's PostgreSQL option list requires `name = value`, so the bare form is
/// rewritten here; the binder then reads the same value it reads for `name = true`.
pub(super) fn bare_view_options(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let Some(&first) = sig.first() else {
        return toks.to_vec();
    };
    let word = |k: usize| bare_word(&toks[sig[k]].token);
    if bare_word(&toks[first].token).as_deref() != Some("CREATE") {
        return toks.to_vec();
    }
    let mut view_k = 1;
    while view_k < sig.len() && matches!(word(view_k).as_deref(), Some("OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "RECURSIVE" | "MATERIALIZED")) {
        view_k += 1;
    }
    if view_k >= sig.len() || word(view_k).as_deref() != Some("VIEW") {
        return toks.to_vec();
    }
    // The `WITH (` that follows the view name, before the query (`AS`).
    let with_at = (view_k + 1..sig.len())
        .take_while(|&k| word(k).as_deref() != Some("AS"))
        .find(|&k| word(k).as_deref() == Some("WITH") && sig.get(k + 1).is_some_and(|&j| matches!(toks[j].token, Token::LParen)));
    let Some(with_at) = with_at else {
        return toks.to_vec();
    };
    // Each top-level item of the list that is a single word is a bare option name.
    let mut bare: Vec<usize> = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for &i in &sig[with_at + 2..] {
        let closes_item = depth == 0 && matches!(toks[i].token, Token::Comma | Token::RParen);
        if !closes_item {
            match toks[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            item.push(i);
            continue;
        }
        if let [only] = item.as_slice()
            && matches!(toks[*only].token, Token::Word(_)) {
                bare.push(*only);
            }
        item.clear();
        if matches!(toks[i].token, Token::RParen) {
            break;
        }
    }
    if bare.is_empty() {
        return toks.to_vec();
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * bare.len());
    for (i, t) in toks.iter().enumerate() {
        out.push(t.clone());
        if bare.contains(&i) {
            out.push(TokenWithSpan::new(Token::Eq, t.span));
            out.push(TokenWithSpan::new(Token::make_keyword("TRUE"), t.span));
        }
    }
    out
}

/// Rewrite each `VARIADIC` keyword that starts a call argument (directly after `(` or `,`) into the
/// marker argument [`VARIADIC_MARKER`]. The name of `VARIADIC name => expr` goes into the marker
/// ([`variadic_name`]). Nothing may follow the argument (gram.y `func_application`). Only statements other than `CREATE`/`ALTER`/`DROP` are
/// rewritten: there `VARIADIC` is an argument mode in a function signature, which sqlparser parses.
pub(super) fn mark_variadic_args(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let head: Vec<String> = toks.iter().filter_map(|t| bare_word(&t.token)).take(4).collect();
    let words: Vec<&str> = head.iter().map(String::as_str).collect();
    if is_function_header(&words) || matches!(words.as_slice(), ["ALTER" | "DROP", "FUNCTION" | "PROCEDURE" | "ROUTINE", ..]) {
        return Ok(toks.to_vec());
    }
    let mut out = Vec::with_capacity(toks.len());
    let mut prev: Option<&Token> = None;
    let mut named = None;
    for (i, t) in toks.iter().enumerate() {
        if named == Some(i) {
            continue;
        }
        if matches!(t.token, Token::Whitespace(_)) {
            out.push(t.clone());
            continue;
        }
        let starts_arg = matches!(prev, Some(Token::LParen | Token::Comma));
        if starts_arg && bare_word(&t.token).as_deref() == Some("VARIADIC") {
            if let Some(comma) = argument_end(toks, i + 1).filter(|&end| toks[end].token == Token::Comma) {
                return Err(unexpected_token(toks, comma, src));
            }
            let name = next_significant(toks, i + 1).and_then(|n| match (&toks[n].token, next_significant(toks, n + 1)) {
                (Token::Word(w), Some(arrow)) if toks[arrow].token == Token::RArrow => Some((n, w)),
                _ => None,
            });
            match name {
                // The arrow follows in the text.
                Some((n, w)) => {
                    let quote = if w.quote_style.is_some() { '"' } else { ' ' };
                    out.push(marker_word(&format!("{VARIADIC_MARKER}{quote}{}", w.value), toks[n].span));
                    named = Some(n);
                }
                None => {
                    out.push(marker_word(VARIADIC_MARKER, t.span));
                    out.push(TokenWithSpan::new(Token::RArrow, t.span));
                }
            }
        } else {
            out.push(t.clone());
        }
        prev = Some(&t.token);
    }
    Ok(out)
}

/// The comma, closing parenthesis or `ORDER BY` that ends the argument at `from`.
pub(super) fn argument_end(toks: &[TokenWithSpan], from: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(from) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::Comma if depth == 0 => return Some(i),
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::SemiColon => return None,
            // The sort keys are not arguments. After a dot the word names a column instead.
            _ if depth == 0
                && bare_word(&t.token).as_deref() == Some("ORDER")
                && next_significant(toks, i + 1).is_some_and(|n| bare_word(&toks[n].token).as_deref() == Some("BY")) =>
            {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// The parameter name in a marker of [`mark_variadic_args`], as it was written.
pub(crate) fn variadic_name(marker: &sqlparser::ast::Ident) -> Option<sqlparser::ast::Ident> {
    let name = marker.value.strip_prefix(VARIADIC_MARKER)?;
    let quote_style = name.starts_with('"').then_some('"');
    let value = name.get(1..).filter(|n| !n.is_empty())?;
    Some(sqlparser::ast::Ident { value: value.to_string(), quote_style, span: marker.span })
}

/// Rewrite `BETWEEN SYMMETRIC low AND high` into `BETWEEN "<SYMMETRIC_MARKER>"(low) AND high`. The lower bound
/// (a PG `b_expr`, so it holds no depth-0 `AND`) ends at the first `AND` outside brackets; when none is found
/// the tokens are left as written and fail as a syntax error at `SYMMETRIC`.
pub(super) fn mark_between_symmetric(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len() + 2);
    let mut i = 0;
    while i < toks.len() {
        out.push(toks[i].clone());
        let is_between = bare_word(&toks[i].token).as_deref() == Some("BETWEEN");
        let sym = if is_between { next_significant(toks, i + 1) } else { None };
        let Some(sym) = sym.filter(|&k| bare_word(&toks[k].token).as_deref() == Some("SYMMETRIC")) else {
            i += 1;
            continue;
        };
        let (mut depth, mut case_depth, mut and_at) = (0usize, 0usize, None);
        for (k, t) in toks.iter().enumerate().skip(sym + 1) {
            match &t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                _ if depth == 0 => match bare_word(&t.token).as_deref() {
                    Some("CASE") => case_depth += 1,
                    Some("END") => case_depth = case_depth.saturating_sub(1),
                    Some("AND") if case_depth == 0 => { and_at = Some(k); break; }
                    _ => {}
                },
                _ => {}
            }
        }
        let Some(and_at) = and_at else {
            i += 1;
            continue;
        };
        out.extend(toks[i + 1..sym].iter().cloned());
        out.push(marker_word(SYMMETRIC_MARKER, toks[sym].span));
        out.push(TokenWithSpan::new(Token::LParen, toks[sym].span));
        out.extend(mark_between_symmetric(&toks[sym + 1..and_at]));
        out.push(TokenWithSpan::new(Token::RParen, toks[and_at].span));
        i = and_at;
    }
    out
}

/// Rewrite the `TRIM` argument forms sqlparser 0.63 cannot express into calls of `ltrim`/`rtrim`/`btrim`
/// (gram.y `trim_list: a_expr FROM expr_list | FROM expr_list | expr_list`, where `TRIM LEADING|TRAILING|BOTH
/// trim_list` is a call of that function on the list): `TRIM([where] FROM list)` and `TRIM(where list, with, commas)`.
/// The plain `TRIM(x)`, `TRIM(x FROM y)` and `TRIM(where x FROM y)` forms are left to sqlparser.
pub(super) fn trim_list_forms(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let open = if bare_word(&toks[i].token).as_deref() == Some("TRIM") {
            next_significant(toks, i + 1).filter(|&p| matches!(toks[p].token, Token::LParen))
        } else {
            None
        };
        let Some(open) = open else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let mut first = next_significant(toks, open + 1);
        let where_word = first
            .and_then(|k| bare_word(&toks[k].token))
            .filter(|w| matches!(w.as_str(), "BOTH" | "LEADING" | "TRAILING"));
        if where_word.is_some() {
            first = first.and_then(|k| next_significant(toks, k + 1));
        }
        let from_first = first.is_some_and(|k| bare_word(&toks[k].token).as_deref() == Some("FROM"));
        let mut depth = 0usize;
        let (mut close, mut has_comma, mut has_from) = (None, false, false);
        for (k, t) in toks.iter().enumerate().skip(open + 1) {
            match &t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    if depth == 0 {
                        close = Some(k);
                        break;
                    }
                    depth -= 1;
                }
                Token::Comma if depth == 0 => has_comma = true,
                _ if depth == 0 && k > first.unwrap_or(open) && bare_word(&t.token).as_deref() == Some("FROM") => has_from = true,
                _ => {}
            }
        }
        // One operand: `TRIM([where] x)`, which sqlparser reads, so the call stays the SQL syntax.
        if let (Some(from), true, false) = (first, from_first, has_comma) {
            out.extend_from_slice(&toks[i..from]);
            i = from + 1;
            continue;
        }
        let rewrite = from_first || (where_word.is_some() && has_comma && !has_from);
        let (Some(close), Some(first), true) = (close, first, rewrite) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let name = match where_word.as_deref() {
            Some("LEADING") => "ltrim",
            Some("TRAILING") => "rtrim",
            _ => "btrim",
        };
        let args_from = if from_first { first + 1 } else { first };
        out.push(TokenWithSpan::new(Token::make_word(name, None), toks[i].span));
        out.push(toks[open].clone());
        out.extend(trim_list_forms(&toks[args_from..close]));
        out.push(toks[close].clone());
        i = close + 1;
    }
    out
}

/// Name of the function that stands for `ROWS FROM (f(..), g(..))` in a FROM list. sqlparser 0.63 has
/// no `ROWS FROM`, so [`mark_rows_from`] rewrites `ROWS FROM` into a call of this (NUL-bearing, hence
/// impossible in a PostgreSQL identifier) table function whose arguments are the member functions;
/// the binder (`from::bind_rows_from`) expands it into one function scan with several functions.
pub const ROWS_FROM_MARKER: &str = "\0pgarbor rows from";

/// Name of the wrapper call that carries a `ROWS FROM` member's column definition list
/// (`f(..) AS (a int, b text)`): argument 0 is the member call, every further argument is
/// `column => CAST(NULL AS type)`.
pub const ROWS_FROM_COLDEF_MARKER: &str = "\0pgarbor rows from coldef";

/// Name of the identifier that stands for the `*` of `(expr).*` (PG `indirection_el: '.' '*'` after a
/// parenthesized expression). sqlparser 0.63's PostgreSQL dialect rejects the form, so [`mark_paren_star`]
/// rewrites `).*` into `)."<marker>"`; the select-list binder turns that field access back into a star
/// expansion of the expression.
pub const STAR_MARKER: &str = "\0pgarbor star";

/// Column name `COPY ... FORCE_QUOTE *` is rewritten to (`FORCE_QUOTE ("<marker>")`); the COPY binder turns it
/// back into `force_quote_all`.
pub const FORCE_QUOTE_ALL_MARKER: &str = "\0pgarbor force_quote_all";

/// A quoted marker word token carrying `span`.
pub(super) fn marker_word(name: &str, span: Span) -> TokenWithSpan {
    let word = Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
    TokenWithSpan::new(Token::Word(word), span)
}

/// Rewrite `).*` (a star after a parenthesized expression, `(c).*`, `(f(x)).*`) into `)."<STAR_MARKER>"`.
pub(super) fn mark_paren_star(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        out.push(toks[i].clone());
        if matches!(toks[i].token, Token::RParen) {
            let period = next_significant(toks, i + 1).filter(|&p| matches!(toks[p].token, Token::Period));
            let star = period
                .and_then(|p| next_significant(toks, p + 1))
                .filter(|&m| matches!(toks[m].token, Token::Mul));
            if let (Some(p), Some(m)) = (period, star) {
                out.extend(toks[i + 1..=p].iter().cloned());
                out.push(marker_word(STAR_MARKER, toks[m].span));
                i = m + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `t.* IS DISTINCT FROM u.*`, `t.*::text`, `ARRAY[t.*]`: a whole-row star that is an operand or an array
/// element is the composite value (PG `columnref`, which only expands a star that is a whole target item).
/// sqlparser ends an expression at the `*`, so the reference is parenthesized there.
pub(super) fn parenthesize_operand_star(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_operator = |j: usize| {
        // Every other punctuation that can follow is an operator, one the user made (`<<<`) included.
        !matches!(toks[j].token, Token::Comma | Token::RParen | Token::RBracket | Token::SemiColon | Token::Period | Token::Word(_) | Token::EOF)
            || matches!(
                bare_word(&toks[j].token).as_deref(),
                Some("IS" | "ISNULL" | "NOTNULL" | "IN" | "NOT" | "BETWEEN" | "AND" | "OR" | "WHEN" | "THEN" | "ELSE" | "END" | "OPERATOR")
            )
    };
    let significant: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let token = |k: usize| significant.get(k).map(|&i| &toks[i].token);
    let mut opens = Vec::new();
    let mut closes = Vec::new();
    // Whether each open parenthesis or bracket is a bracket.
    let mut brackets: Vec<bool> = Vec::new();
    for k in 0..significant.len() {
        match token(k) {
            Some(Token::LBracket) => brackets.push(true),
            Some(Token::LParen) => brackets.push(false),
            Some(Token::RBracket | Token::RParen) => drop(brackets.pop()),
            _ => {}
        }
        let star = k >= 2 && matches!(token(k), Some(Token::Mul)) && matches!(token(k - 1), Some(Token::Period));
        let element = brackets.last() == Some(&true);
        if !star || !(element || significant.get(k + 1).is_some_and(|&j| is_operator(j))) {
            continue;
        }
        // Back over the qualifier: `name`, `schema.name`, `db.schema.name`.
        let mut first = k - 2;
        while first >= 2 && matches!(token(first - 1), Some(Token::Period)) {
            first -= 2;
        }
        if matches!(token(first), Some(Token::Word(_))) {
            opens.push(significant[first]);
            closes.push(significant[k]);
        }
    }
    if opens.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * opens.len());
    for (i, t) in toks.iter().enumerate() {
        if opens.binary_search(&i).is_ok() {
            out.push(TokenWithSpan { token: Token::LParen, span: t.span });
        }
        out.push(t.clone());
        if closes.binary_search(&i).is_ok() {
            out.push(TokenWithSpan { token: Token::RParen, span: t.span });
        }
    }
    out
}

/// `ORDER BY c.*` (an ORDER BY item that is a table alias with `.*`) is the whole-row reference `c` in PG
/// (`transformColumnRef` outside a target list), which is also what `ORDER BY c` means. sqlparser rejects
/// the `*`, so the `.*` of such an item is dropped. Only a single-word qualifier directly at an item start of
/// an ORDER BY list (same paren depth as the `ORDER BY`) is rewritten.
pub(super) fn strip_order_by_whole_row_star(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    // Paren depth of every ORDER BY list that is still open.
    let mut regions: Vec<i32> = Vec::new();
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        match &t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                regions.retain(|&d| d <= depth);
            }
            Token::SemiColon => regions.clear(),
            _ => {}
        }
        let word = bare_word(&t.token);
        if let Some(w) = word.as_deref() {
            if w == "ORDER" {
                if let Some(by) = next_significant(toks, i + 1).filter(|&j| bare_word(&toks[j].token).as_deref() == Some("BY")) {
                    out.extend(toks[i..=by].iter().cloned());
                    regions.push(depth);
                    i = by + 1;
                    continue;
                }
            } else if matches!(w, "LIMIT" | "OFFSET" | "FETCH" | "FOR" | "UNION" | "INTERSECT" | "EXCEPT") {
                regions.retain(|&d| d != depth);
            }
        }
        let item_start = regions.last() == Some(&depth)
            && matches!(&t.token, Token::Word(_))
            && out
                .iter()
                .rev()
                .find(|x| !matches!(x.token, Token::Whitespace(_)))
                .map(|x| matches!(x.token, Token::Comma) || bare_word(&x.token).as_deref() == Some("BY"))
                .unwrap_or(false);
        if item_start {
            let period = next_significant(toks, i + 1).filter(|&j| matches!(toks[j].token, Token::Period));
            let star = period.and_then(|j| next_significant(toks, j + 1)).filter(|&j| matches!(toks[j].token, Token::Mul));
            if let Some(m) = star {
                out.push(t.clone());
                i = m + 1;
                continue;
            }
        }
        out.push(t.clone());
        i += 1;
    }
    out
}
